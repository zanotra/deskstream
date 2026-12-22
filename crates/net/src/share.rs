//! The shared clipboard, the same on host and client: each copy on one machine goes to the other
//! on a transfer stream of its own, so a large item never holds up input on the control stream,
//! and at a lower priority than video and control, so it never delays a frame.

mod deliver;
mod fetch;
mod files;

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use deskstream_proto::share::{
    ClipboardItem, MAX_CLIPBOARD_BYTES, MAX_FILES, Sharing, TransferCode, TransferOpening,
};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{info, warn};

use crate::framing;
use crate::transport::TRANSFER_PRIORITY;

pub use deliver::{FilesOutcome, Progress, ReceivedFiles};
pub use fetch::RemoteFiles;

/// How long a copy that arrives as sharing starts waits for this side's clipboard to open. The
/// other side starts sending once it hears sharing is on, which can be before this side opened.
const OPEN_WAIT: Duration = Duration::from_secs(5);

/// A machine's clipboard, as a platform offers it to sessions.
pub trait Clipboard: Send + Sync + 'static {
    /// Starts watching the clipboard. Every copy made from now on goes to `changes`, except
    /// items written through the returned handle. Called on a blocking thread. The error is a
    /// lower-case reason for the log.
    fn open(&self, changes: ClipboardChanges) -> Result<Box<dyn LocalClipboard>, String>;

    /// Marks a file received from the other machine as browsers mark downloads, so the system
    /// warns before opening it.
    fn mark_received(&self, path: &Path) -> io::Result<()>;

    /// Bytes free for new files on the volume holding `folder`.
    fn free_space(&self, folder: &Path) -> io::Result<u64>;
}

/// The clipboard while a session shares it. Dropping it stops watching; the drop runs on a
/// blocking thread.
pub trait LocalClipboard: Send + Sync {
    /// What the clipboard holds now, or None when it holds nothing to share. Called on a
    /// blocking thread.
    fn read(&self) -> Option<Copied>;

    /// Puts an item from the other machine on the clipboard, with the files of the copy, which
    /// come as `files` rather than in the item. Called on a blocking thread.
    fn write(
        &self,
        item: &ClipboardItem,
        files: Option<Arc<dyn RemoteFiles>>,
    ) -> Result<(), String>;

    /// Puts files and folders on this machine on the clipboard, as a copy of them in its file
    /// manager would. Called on a blocking thread.
    fn write_files(&self, paths: &[PathBuf]) -> Result<(), String>;
}

/// A copy someone made on this machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Copied {
    /// A copy without files.
    Item(ClipboardItem),
    /// Files and folders, where they are on this machine, with the copy's plain text. Only
    /// their list goes at once; a paste on the other machine reads each file it needs.
    Files {
        paths: Vec<PathBuf>,
        text: Option<String>,
    },
    /// Every representation it had was larger than a copy may be, so it stays here.
    TooLarge,
}

/// Where a platform reports copies. Cheap to clone and callable from any thread; only the
/// newest copy waiting is sent.
#[derive(Clone, Debug)]
pub struct ClipboardChanges {
    tx: watch::Sender<Option<Arc<Copied>>>,
}

impl ClipboardChanges {
    /// A sink for tests and for platforms that wrap another. Its receiver sees every copy.
    pub fn new() -> (Self, watch::Receiver<Option<Arc<Copied>>>) {
        let (tx, rx) = watch::channel(None);
        (Self { tx }, rx)
    }

    /// The user copied something. An empty item is ignored.
    pub fn copied(&self, copied: Copied) {
        if !matches!(&copied, Copied::Item(item) if item.is_empty()) {
            self.tx.send_replace(Some(Arc::new(copied)));
        }
    }
}

/// What a session shares and has shared, for the user interface and the log.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ShareStatus {
    /// What this side allows.
    pub mine: Sharing,
    /// What the other side allows.
    pub theirs: Sharing,
    /// This machine's clipboard could not be opened, so nothing is shared whatever both allow.
    pub unavailable: bool,
    /// Items sent and received whole.
    pub sent: u32,
    pub received: u32,
    /// Copies too large to share, even as plain text.
    pub too_large: u32,
    /// Files this side is sending.
    pub sending: Option<Progress>,
    /// Files this side is receiving.
    pub receiving: Option<Progress>,
    /// Times sending files ended, and how it last did.
    pub files_sent: u32,
    pub last_sent: Option<FilesOutcome>,
    /// Deliveries this side received whole.
    pub files_received: u32,
}

impl ShareStatus {
    /// What the session shares now.
    pub fn shared(&self) -> Sharing {
        if self.unavailable {
            return Sharing::NONE;
        }
        self.mine.with(self.theirs)
    }
}

/// What this side lets the session share, as the control stream tells the other side: each
/// change from what it last said, the hello saying the first.
pub(crate) struct Announcements {
    sharing: watch::Receiver<Sharing>,
    announced: Sharing,
}

impl Announcements {
    pub fn new(sharing: watch::Receiver<Sharing>, announced: Sharing) -> Self {
        Self { sharing, announced }
    }

    /// The next change to say. Pending forever once the setting can no longer change.
    pub async fn next(&mut self) -> Sharing {
        loop {
            if self.sharing.changed().await.is_err() {
                return std::future::pending().await;
            }
            let now = *self.sharing.borrow_and_update();
            if now != self.announced {
                self.announced = now;
                return now;
            }
            // The setting notifies only when it changes, so it stopped and started again before
            // this could say so. The other side still hears the stop, which ends what it was
            // sending, and the next call says the setting as it is by then.
            if now.clipboard {
                self.sharing.mark_changed();
                self.announced = Sharing::NONE;
                return Sharing::NONE;
            }
        }
    }
}

/// One side of a session's sharing.
pub(crate) struct ShareLink {
    pub connection: quinn::Connection,
    pub clipboard: Option<Arc<dyn Clipboard>>,
    pub mine: watch::Receiver<Sharing>,
    pub theirs: watch::Receiver<Sharing>,
    /// Sends what the clipboard holds whenever sharing starts. The client does, so what was
    /// copied on the PC before connecting pastes on the Mac; the host only sends later copies,
    /// or the two would swap clipboards.
    pub sends_current: bool,
    pub status: watch::Sender<ShareStatus>,
    /// Where this side keeps files the other side sends, or None to take none.
    pub received: Option<ReceivedFiles>,
    pub commands: mpsc::UnboundedReceiver<FilesCommand>,
}

/// What a person asks of files in a session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FilesCommand {
    /// Send these files and folders to the other side to keep.
    Send(Vec<PathBuf>),
    /// Stop sending or receiving files.
    Cancel,
}

/// What both directions need: this side's clipboard, and what was last shared.
struct State {
    local: watch::Sender<Local>,
    seen: Mutex<Seen>,
    /// Held while one copy from the other side is read, decoded and written, so a peer that
    /// opens transfers faster than they finish holds one copy's memory at a time, not one per
    /// stream. A sender cancels its older copy, so a newer one waits only for that reset.
    receiving: tokio::sync::Mutex<()>,
    /// The files of the copy this side sent last, by its number: with those of deliveries under
    /// way, the only ones the other side may read.
    offered: Mutex<Option<(u64, Arc<files::Sources>)>>,
    /// The files of deliveries this side is sending, by number.
    delivering_out: Mutex<HashMap<u64, Arc<files::Sources>>>,
    /// Numbers copies and deliveries this side sends.
    sent_seq: AtomicU64,
    /// Held while a delivery from the other side is kept.
    delivering: tokio::sync::Mutex<()>,
    /// Changes each time the person cancels files on the way.
    cancels: watch::Sender<u64>,
    received: Option<ReceivedFiles>,
    clipboard: Option<Arc<dyn Clipboard>>,
    asking: Arc<fetch::Asking>,
    serving: files::Serving,
}

#[derive(Clone)]
enum Local {
    /// Not shared now.
    Closed,
    Open(Arc<dyn LocalClipboard>),
    /// This machine has no clipboard, or it could not be opened; tried again when either side
    /// changes what it allows.
    Unavailable,
}

#[derive(Default)]
struct Seen {
    /// The digest of the item last delivered either way. A copy with the same digest is already
    /// on both machines: it is the other's item coming back, through a clipboard manager or the
    /// platform's own echo, and is not sent again.
    last: Option<[u8; 32]>,
    /// Counts each item recorded as `last`.
    recorded: u64,
    /// The newest item applied from the other side; an older one finishing later is dropped.
    applied: Option<u64>,
}

impl Seen {
    fn record(&mut self, hash: [u8; 32]) {
        self.last = Some(hash);
        self.recorded += 1;
    }
}

impl State {
    fn seen(&self) -> MutexGuard<'_, Seen> {
        // Plain data: usable after a panic elsewhere.
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn set(&self, next: Local) {
        if !matches!(next, Local::Open(_)) {
            self.offer(None);
        }
        if let Local::Open(local) = self.local.send_replace(next) {
            release(local);
        }
    }

    fn offer(&self, files: Option<(u64, Arc<files::Sources>)>) {
        self.offer_unless(files, || false);
    }

    /// Offers `files` unless `cancelled`, asked under the offer's lock: sharing stopping cancels
    /// the copy before it clears the offer, so an offer cannot land after that clear.
    fn offer_unless(
        &self,
        files: Option<(u64, Arc<files::Sources>)>,
        cancelled: impl FnOnce() -> bool,
    ) -> bool {
        let mut offered = self
            .offered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if cancelled() {
            return false;
        }
        *offered = files;
        true
    }

    /// Where the file at `index` of copy or delivery `seq` is, if this side offered it.
    fn offered(&self, seq: u64, index: u32) -> Option<files::Source> {
        let sources = {
            let offered = self
                .offered
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match offered.as_ref() {
                Some((offered_seq, sources)) if *offered_seq == seq => Some(Arc::clone(sources)),
                _ => None,
            }
        };
        let sources = sources.or_else(|| {
            let delivering = self
                .delivering_out
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            delivering.get(&seq).cloned()
        })?;
        sources.get(usize::try_from(index).ok()?)?.clone()
    }

    fn next_seq(&self) -> u64 {
        self.sent_seq.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// Offers a delivery's files until the returned guard drops.
    fn offer_delivery(&self, seq: u64, sources: Arc<files::Sources>) -> DeliveryOffer<'_> {
        self.delivering_out
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(seq, sources);
        DeliveryOffer(self, seq)
    }
}

struct DeliveryOffer<'a>(&'a State, u64);

impl Drop for DeliveryOffer<'_> {
    fn drop(&mut self) {
        self.0
            .delivering_out
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.1);
    }
}

/// Drops a clipboard handle, which stops its watcher and may wait on the watcher's thread.
fn release(local: Arc<dyn LocalClipboard>) {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => drop(runtime.spawn_blocking(move || drop(local))),
        Err(_) => drop(local),
    }
}

fn digest(bytes: &[u8]) -> [u8; 32] {
    Sha256::digest(bytes).into()
}

/// Runs a session's sharing until the session ends, when the task is aborted or the connection
/// closes.
pub(crate) async fn run(link: ShareLink) {
    let ShareLink {
        connection,
        clipboard,
        mut mine,
        mut theirs,
        sends_current,
        status,
        received,
        mut commands,
    } = link;
    let state = Arc::new(State {
        local: watch::Sender::new(if clipboard.is_some() {
            Local::Closed
        } else {
            Local::Unavailable
        }),
        seen: Mutex::default(),
        receiving: tokio::sync::Mutex::new(()),
        offered: Mutex::default(),
        delivering_out: Mutex::default(),
        sent_seq: AtomicU64::new(0),
        delivering: tokio::sync::Mutex::new(()),
        cancels: watch::Sender::new(0),
        received,
        clipboard: clipboard.clone(),
        asking: Arc::default(),
        serving: files::Serving::default(),
    });
    let _closer = Closer(Arc::clone(&state));
    let receiving = tokio::spawn(receive(
        connection.clone(),
        Arc::clone(&state),
        Allowed {
            mine: mine.clone(),
            theirs: theirs.clone(),
        },
        status.clone(),
    ));
    let _receiving = AbortOnDrop(receiving);
    let mut changes: Option<watch::Receiver<Option<Arc<Copied>>>> = None;
    let mut in_flight = InFlight::default();
    // The digest of the copy last shared before sharing stopped, kept until a newer one is.
    // Compared only with what the clipboard holds when sharing starts again, so an unchanged
    // clipboard does not overwrite the other machine's newer copy, while a copy made after that
    // goes even if it is the same.
    let mut paused: Option<[u8; 32]> = None;
    // Whether each side's setting, and the person's commands, can still change.
    let (mut mine_open, mut theirs_open, mut commands_open) = (true, true, true);
    loop {
        let (wanted, theirs_now) = (*mine.borrow_and_update(), *theirs.borrow_and_update());
        let local = state.local.borrow().clone();
        status.send_modify(|status| {
            status.mine = wanted;
            status.theirs = theirs_now;
            status.unavailable = matches!(local, Local::Unavailable);
        });
        let share = wanted.with(theirs_now).clipboard;
        match (share, local, &clipboard) {
            (true, Local::Closed, Some(clipboard)) => {
                match open_clipboard(Arc::clone(clipboard)).await {
                    Ok((local, rx)) => {
                        // Either side may have stopped sharing while it opened.
                        if !mine.borrow().with(*theirs.borrow()).clipboard {
                            release(local);
                            continue;
                        }
                        state.set(Local::Open(Arc::clone(&local)));
                        changes = Some(rx);
                        info!("sharing the clipboard");
                        if sends_current {
                            let current = tokio::task::spawn_blocking(move || local.read()).await;
                            // Or while it was read.
                            let still = mine.borrow().with(*theirs.borrow()).clipboard;
                            if let (Ok(Some(current)), true) = (current, still) {
                                let link = (&connection, &state, &status);
                                in_flight.copied(link, &current, paused);
                            }
                        }
                    }
                    Err(reason) => {
                        warn!(%reason, "could not open the clipboard; it is not shared");
                        state.set(Local::Unavailable);
                        continue;
                    }
                }
            }
            (false, Local::Open(_), _) => {
                changes = None;
                in_flight.cancel();
                if let Some(last) = state.seen().last.take() {
                    paused = Some(last);
                }
                state.set(Local::Closed);
                info!("stopped sharing the clipboard");
            }
            _ => {}
        }
        let changed = tokio::select! {
            changed = mine.changed(), if mine_open => {
                mine_open = changed.is_ok();
                changed.is_ok()
            }
            changed = theirs.changed(), if theirs_open => {
                theirs_open = changed.is_ok();
                changed.is_ok()
            }
            item = next_copy(&mut changes), if changes.is_some() => {
                match item {
                    Some(copied) => in_flight.copied((&connection, &state, &status), &copied, None),
                    // The platform stopped watching; reopened when sharing next starts.
                    None => {
                        warn!("the clipboard stopped reporting copies");
                        changes = None;
                        state.set(Local::Unavailable);
                    }
                }
                false
            }
            command = commands.recv(), if commands_open => {
                match command {
                    Some(FilesCommand::Send(paths)) => {
                        send_files(&connection, &state, paths, (&mine, &theirs), &status);
                    }
                    Some(FilesCommand::Cancel) => {
                        state.cancels.send_modify(|cancels| *cancels += 1);
                    }
                    None => commands_open = false,
                }
                false
            }
            _ = connection.closed() => break,
        };
        // A change on either side retries a clipboard that could not be opened.
        if changed && clipboard.is_some() {
            state.local.send_if_modified(|local| {
                let retry = matches!(local, Local::Unavailable);
                if retry {
                    *local = Local::Closed;
                }
                retry
            });
        }
    }
}

/// Starts sending files, or says why not.
fn send_files(
    connection: &quinn::Connection,
    state: &Arc<State>,
    paths: Vec<PathBuf>,
    (mine, theirs): (&watch::Receiver<Sharing>, &watch::Receiver<Sharing>),
    status: &watch::Sender<ShareStatus>,
) {
    let refused = if !mine.borrow().with(*theirs.borrow()).clipboard {
        Some(FilesOutcome::NotShared)
    } else if paths.is_empty() {
        Some(FilesOutcome::NoFiles)
    } else if status.borrow().sending.is_some() {
        Some(FilesOutcome::Busy)
    } else {
        None
    };
    if let Some(outcome) = refused {
        info!(?outcome, "files were not sent");
        status.send_modify(|status| {
            status.files_sent += 1;
            status.last_sent = Some(outcome);
        });
        return;
    }
    // Busy from now, before the list is made.
    status.send_modify(|status| status.sending = Some(Progress::default()));
    let allowed = Allowed {
        mine: mine.clone(),
        theirs: theirs.clone(),
    };
    // Subscribed now, so a cancel right after this is heard.
    let cancels = state.cancels.subscribe();
    tokio::spawn(deliver::send(
        connection.clone(),
        Arc::clone(state),
        paths,
        allowed,
        status.clone(),
        cancels,
    ));
}

/// Closes the clipboard however the session's sharing ends, aborted included.
struct Closer(Arc<State>);

impl Drop for Closer {
    fn drop(&mut self) {
        self.0.set(Local::Closed);
    }
}

/// The next copy the platform reported, or None when it stopped watching.
async fn next_copy(
    changes: &mut Option<watch::Receiver<Option<Arc<Copied>>>>,
) -> Option<Arc<Copied>> {
    let changes = changes.as_mut()?;
    loop {
        changes.changed().await.ok()?;
        if let Some(item) = changes.borrow_and_update().clone() {
            return Some(item);
        }
    }
}

type Opened = (
    Arc<dyn LocalClipboard>,
    watch::Receiver<Option<Arc<Copied>>>,
);

async fn open_clipboard(clipboard: Arc<dyn Clipboard>) -> Result<Opened, String> {
    let (changes, rx) = ClipboardChanges::new();
    let opened = tokio::task::spawn_blocking(move || clipboard.open(changes))
        .await
        .map_err(|_| "opening it crashed".to_owned())??;
    Ok((Arc::from(opened), rx))
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The copy being sent, at most one: a newer copy cancels it.
#[derive(Default)]
struct InFlight {
    /// Dropping it cancels the transfer.
    cancel: Option<oneshot::Sender<()>>,
}

type Link<'a> = (
    &'a quinn::Connection,
    &'a Arc<State>,
    &'a watch::Sender<ShareStatus>,
);

impl InFlight {
    /// Shares a copy, cancelling the one before it: starts sending an item, unless it is what
    /// both machines already hold or its digest is `unless`, or counts one too large.
    fn copied(
        &mut self,
        (connection, state, status): Link<'_>,
        copied: &Copied,
        unless: Option<[u8; 32]>,
    ) {
        let copied = match copied {
            Copied::Item(_) | Copied::Files { .. } => copied.clone(),
            Copied::TooLarge => {
                // What the other machine holds is no longer the newest copy either way.
                self.cancel();
                warn!("a copy too large to share stays on this machine");
                status.send_modify(|status| status.too_large += 1);
                return;
            }
        };
        let seq = state.next_seq();
        let (cancel, cancelled) = oneshot::channel();
        self.cancel = Some(cancel);
        tokio::spawn(send(
            connection.clone(),
            Arc::clone(state),
            status.clone(),
            (seq, unless),
            copied,
            cancelled,
        ));
    }

    fn cancel(&mut self) {
        self.cancel = None;
    }
}

/// The item's encoding to send, or None when it is too large even as plain text.
fn encode(item: &ClipboardItem) -> Option<Vec<u8>> {
    let fits = |item: &ClipboardItem| {
        // The encoding is longer than its contents, so this skips encoding what cannot fit.
        let contents = [
            item.text.as_ref().map_or(0, String::len),
            item.html.as_ref().map_or(0, String::len),
            item.rtf.as_ref().map_or(0, Vec::len),
            item.png.as_ref().map_or(0, Vec::len),
            item.files
                .iter()
                .flatten()
                .map(|entry| entry.path.len())
                .sum(),
        ];
        if contents.iter().sum::<usize>() > MAX_CLIPBOARD_BYTES {
            return None;
        }
        postcard::to_stdvec(item)
            .ok()
            .filter(|bytes| bytes.len() <= MAX_CLIPBOARD_BYTES)
    };
    fits(item).or_else(|| {
        let plain = item.plain();
        if plain.is_empty() || plain == *item {
            None
        } else {
            fits(&plain)
        }
    })
}

async fn send(
    connection: quinn::Connection,
    state: Arc<State>,
    status: watch::Sender<ShareStatus>,
    (seq, unless): (u64, Option<[u8; 32]>),
    copied: Copied,
    mut cancelled: oneshot::Receiver<()>,
) {
    // A sender dropped by a newer copy, or by sharing stopping, cancels; so does one dropped
    // before this task first ran.
    let cancelled_now = |cancelled: &mut oneshot::Receiver<()>| {
        !matches!(
            cancelled.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        )
    };
    if cancelled_now(&mut cancelled) {
        info!(seq, "a copy was not sent: a newer one replaced it");
        return;
    }
    // Listing folders, and encoding and hashing tens of megabytes, takes a while.
    let prepared = tokio::task::spawn_blocking(move || {
        let (item, sources) = match copied {
            Copied::Item(item) => (item, None),
            Copied::Files { paths, text } => match files::list(&paths) {
                Some(listing) if !listing.entries.is_empty() => {
                    let item = ClipboardItem {
                        text,
                        files: Some(listing.entries),
                        ..ClipboardItem::default()
                    };
                    (item, Some(Arc::new(listing.sources)))
                }
                listed => {
                    if listed.is_none() {
                        warn!("a copy lists too many files to share; only their names go");
                    }
                    let item = ClipboardItem {
                        text,
                        ..ClipboardItem::default()
                    };
                    (item, None)
                }
            },
            Copied::TooLarge => return None,
        };
        let kinds = item.kinds();
        let encoded = encode(&item).map(|bytes| {
            let hash = digest(&bytes);
            (bytes, hash)
        });
        Some((kinds, encoded, sources))
    })
    .await;
    let Ok(Some((kinds, encoded, sources))) = prepared else {
        return;
    };
    let Some((bytes, hash)) = encoded else {
        warn!(%kinds, "a copy too large to share stays on this machine");
        status.send_modify(|status| status.too_large += 1);
        return;
    };
    // What is sent is what the other side writes and digests, so its echo matches this. A list
    // of files says nothing of what they hold, so a copy of files always goes.
    if sources.is_none() && (state.seen().last == Some(hash) || unless == Some(hash)) {
        info!(seq, %kinds, "not sent: the other machine already has this copy");
        return;
    }
    let len = bytes.len();
    let recorded = state.seen().recorded;
    let sending = async {
        // Before the other side can hear of the files, and replacing any copy before.
        let files = sources.map(|sources| (seq, sources));
        if !state.offer_unless(files, || cancelled_now(&mut cancelled)) {
            return None;
        }
        let (mut stream, _) = connection.open_bi().await.ok()?;
        // Only fails on a stream already closed, which the writes below report.
        let _ = stream.set_priority(TRANSFER_PRIORITY);
        let opening = TransferOpening::Clipboard {
            seq,
            len: len as u32,
        };
        let written = async {
            framing::send(&mut stream, &opening).await.ok()?;
            stream.write_all(&bytes).await.ok()?;
            stream.finish().ok()?;
            // None once the receiver has it all, or the code it stopped the stream with.
            stream.stopped().await.ok()
        };
        tokio::select! {
            biased;
            _ = &mut cancelled => {
                let _ = stream.reset(quinn::VarInt::from_u32(TransferCode::Cancelled as u32));
                None
            }
            outcome = written => outcome,
        }
    };
    match sending.await {
        Some(None) => {
            // Only once delivered: a copy cancelled or refused on the way may be sent again. This
            // side hears of delivery only some time after the other took the copy; a copy from
            // there received meanwhile is newer on both machines, so it stays the one recorded.
            let mut seen = state.seen();
            if seen.recorded == recorded {
                seen.record(hash);
            }
            drop(seen);
            info!(seq, %kinds, bytes = len, "clipboard sent");
            status.send_modify(|status| status.sent += 1);
        }
        Some(Some(code)) => info!(seq, %kinds, %code, "the other machine refused a copy"),
        None => info!(seq, %kinds, "a copy was not sent: newer, unshared or disconnected"),
    }
}

/// What each side allows, as the receiving end checks it.
#[derive(Clone)]
struct Allowed {
    mine: watch::Receiver<Sharing>,
    theirs: watch::Receiver<Sharing>,
}

impl Allowed {
    /// Whether both sides share, as of now for [`Self::revoked`].
    fn both_from_now(&mut self) -> bool {
        let mine = *self.mine.borrow_and_update();
        mine.with(*self.theirs.borrow_and_update()).clipboard
    }

    /// Resolves at the first change to either side's sharing since [`Self::both_from_now`]
    /// found both sharing, or when the session ends. A watch keeps only the latest value, so a
    /// side that stopped and started again reads as sharing; any change counts, since while both
    /// share the only change is a stop.
    async fn revoked(&mut self) {
        tokio::select! {
            _ = self.mine.changed() => {}
            _ = self.theirs.changed() => {}
        }
    }

    /// Whether [`Self::revoked`] would resolve now.
    fn is_revoked(&self) -> bool {
        let changed = |sharing: &watch::Receiver<Sharing>| sharing.has_changed().unwrap_or(true);
        changed(&self.mine) || changed(&self.theirs)
    }
}

/// Takes the other side's transfer streams for as long as the connection lasts.
async fn receive(
    connection: quinn::Connection,
    state: Arc<State>,
    allowed: Allowed,
    status: watch::Sender<ShareStatus>,
) {
    while let Ok((send, recv)) = connection.accept_bi().await {
        tokio::spawn(receive_one(
            connection.clone(),
            send,
            recv,
            Arc::clone(&state),
            allowed.clone(),
            status.clone(),
        ));
    }
}

/// This side's clipboard, waiting for it to open when this side shares, or None when it does
/// not or cannot.
async fn local_clipboard(
    state: &State,
    mine: &watch::Receiver<Sharing>,
) -> Option<Arc<dyn LocalClipboard>> {
    if !mine.borrow().clipboard {
        return None;
    }
    let mut local = state.local.subscribe();
    let settled = |local: &Local| !matches!(local, Local::Closed);
    let opened = tokio::time::timeout(OPEN_WAIT, local.wait_for(settled)).await;
    match &*opened.ok()?.ok()? {
        Local::Open(local) => Some(Arc::clone(local)),
        Local::Closed | Local::Unavailable => None,
    }
}

async fn receive_one(
    connection: quinn::Connection,
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    state: Arc<State>,
    allowed: Allowed,
    status: watch::Sender<ShareStatus>,
) {
    let opening = match framing::recv_brief::<TransferOpening>(&mut recv).await {
        Ok(Some(opening)) => opening,
        Ok(None) => return,
        Err(error) => {
            info!(%error, "a transfer stream ended before saying what it carries");
            return;
        }
    };
    match opening {
        TransferOpening::Clipboard { seq, len } => {
            // Nothing goes back, and the stream only counts as closed once both halves are.
            let _ = send.finish();
            let copy = (seq, len as usize);
            receive_item(connection, recv, copy, state, allowed, status).await;
        }
        TransferOpening::Delivery { seq, len } => {
            let delivery = (seq, len as usize);
            deliver::receive(connection, send, recv, delivery, state, allowed, status).await;
        }
        TransferOpening::File { seq, index, offset } => {
            let mut allowed = allowed;
            let source = state
                .offered(seq, index)
                .filter(|_| allowed.both_from_now());
            files::serve(send, recv, source, offset, allowed, &state.serving).await;
        }
    }
}

async fn receive_item(
    connection: quinn::Connection,
    mut recv: quinn::RecvStream,
    (seq, len): (u64, usize),
    state: Arc<State>,
    mut allowed: Allowed,
    status: watch::Sender<ShareStatus>,
) {
    let refuse = |recv: &mut quinn::RecvStream| {
        let _ = recv.stop(quinn::VarInt::from_u32(TransferCode::Refused as u32));
    };
    if len > MAX_CLIPBOARD_BYTES {
        warn!(bytes = len, "refused a copy larger than the limit");
        refuse(&mut recv);
        return;
    }
    if local_clipboard(&state, &allowed.mine).await.is_none() {
        info!(
            seq,
            "refused a copy: this side does not share or its clipboard did not open"
        );
        refuse(&mut recv);
        return;
    }
    let _turn = state.receiving.lock().await;
    // Only this turn moves `applied`, so the check holds until the write.
    if let Some(applied) = state.seen().applied.filter(|&applied| seq <= applied) {
        info!(seq, applied, "refused a copy older than the one applied");
        refuse(&mut recv);
        return;
    }
    let bytes = match framing::read_to_end_batched(&mut recv, len, len.min(256 << 10)).await {
        Ok(bytes) if bytes.len() == len => bytes,
        Ok(_) => {
            info!(seq, "a copy ended short");
            return;
        }
        Err(error) => {
            info!(seq, %error, "a copy was not received whole");
            return;
        }
    };
    let decoded = tokio::task::spawn_blocking(move || {
        let item = postcard::from_bytes::<ClipboardItem>(&bytes).ok()?;
        // A list a paste could follow out of the folder it pastes into is not taken at all.
        let files_fit = item.files.as_ref().is_none_or(|files| {
            files.len() <= MAX_FILES && files.iter().all(|entry| entry.names().is_some())
        });
        files_fit.then(|| (digest(&bytes), item))
    })
    .await;
    let Ok(Some((hash, mut item))) = decoded else {
        warn!(
            bytes = len,
            "the other machine sent a copy that does not decode"
        );
        return;
    };
    // Either side may have stopped sharing while the copy arrived.
    let Local::Open(local) = state.local.borrow().clone() else {
        info!(
            seq,
            "dropped a copy: this side stopped sharing while it arrived"
        );
        return;
    };
    if !allowed.both_from_now() {
        info!(seq, "dropped a copy: sharing stopped while it arrived");
        return;
    }
    {
        let mut seen = state.seen();
        seen.applied = Some(seq);
        seen.record(hash);
    }
    let kinds = item.kinds();
    let files = item.files.take().map(|entries| {
        let files = fetch::Listed::new(connection, Arc::clone(&state.asking), seq, entries);
        Arc::new(fetch::PastedFiles::new(files, allowed)) as Arc<dyn RemoteFiles>
    });
    match tokio::task::spawn_blocking(move || local.write(&item, files)).await {
        Ok(Ok(())) => {
            info!(seq, %kinds, bytes = len, "clipboard received");
            status.send_modify(|status| status.received += 1);
        }
        Ok(Err(reason)) => warn!(seq, %kinds, %reason, "could not put a copy on the clipboard"),
        Err(_) => warn!(seq, %kinds, "putting a copy on the clipboard crashed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_too_large_whole_goes_as_plain_text() {
        let text = "a".repeat(1000);
        let rich = ClipboardItem {
            text: Some(text.clone()),
            png: Some(vec![0; MAX_CLIPBOARD_BYTES]),
            html: None,
            rtf: None,
            files: None,
        };
        let sent: ClipboardItem = postcard::from_bytes(&encode(&rich).unwrap()).unwrap();
        assert_eq!(sent.text, Some(text));
        assert!(sent.png.is_none());

        let no_text = ClipboardItem {
            rtf: Some(vec![0; MAX_CLIPBOARD_BYTES]),
            ..ClipboardItem::default()
        };
        assert!(encode(&no_text).is_none());
        let huge_text = ClipboardItem {
            text: Some("a".repeat(MAX_CLIPBOARD_BYTES)),
            ..ClipboardItem::default()
        };
        assert!(encode(&huge_text).is_none());
    }

    #[tokio::test]
    async fn a_copy_for_a_clipboard_that_cannot_open_is_refused_at_once() {
        let state = State {
            local: watch::Sender::new(Local::Unavailable),
            seen: Mutex::default(),
            receiving: tokio::sync::Mutex::new(()),
            offered: Mutex::default(),
            delivering_out: Mutex::default(),
            sent_seq: AtomicU64::new(0),
            delivering: tokio::sync::Mutex::new(()),
            cancels: watch::Sender::new(0),
            received: None,
            clipboard: None,
            asking: Arc::default(),
            serving: files::Serving::default(),
        };
        let (_mine, allowed) = watch::channel(Sharing { clipboard: true });
        let start = std::time::Instant::now();
        assert!(local_clipboard(&state, &allowed).await.is_none());
        assert!(start.elapsed() < OPEN_WAIT / 10);
    }

    #[test]
    fn empty_copies_are_ignored() {
        let (changes, rx) = ClipboardChanges::new();
        changes.copied(Copied::Item(ClipboardItem::default()));
        assert!(rx.borrow().is_none());
    }
}
