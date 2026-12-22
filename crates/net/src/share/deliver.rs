//! Deliveries: files one side asks the other to fetch now and keep, rather than when a paste asks.
//! The side keeping them fetches each file as a paste would, into a part file it links into place
//! only once whole, so its folder never shows half a file. A part left by a lost connection is
//! continued when the same file comes again; a cancel deletes it.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use deskstream_proto::share::{
    DeliveryRefusal, DeliveryReply, FileEntry, MAX_CLIPBOARD_BYTES, MAX_FILES, SMALL_FILE,
    TransferCode, TransferOpening,
};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tracing::{info, warn};

use super::fetch::{Download, Listed, ReadAhead};
use super::files::code;
use super::{Allowed, ShareStatus, State, TRANSFER_PRIORITY, files, local_clipboard};
use crate::error::NetError;
use crate::framing;
use crate::names::file_name;
use crate::tls::peer_fingerprint;

/// Where this side keeps files the other side delivers, and how much it takes at once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceivedFiles {
    pub folder: PathBuf,
    /// The most bytes one delivery may add up to.
    pub largest: u64,
}

/// A delivery under way.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Progress {
    pub files: u32,
    pub bytes: u64,
    /// Bytes the side keeping them has written.
    pub done: u64,
}

impl Progress {
    /// How far the files got, in whole percent.
    pub fn percent(&self) -> u64 {
        match self.bytes {
            0 => 0,
            bytes => self.done.saturating_mul(100) / bytes,
        }
    }
}

/// How sending files ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilesOutcome {
    /// The other side keeps all that could be read, and has them on its clipboard when
    /// `pasteable`.
    Delivered {
        files: u32,
        pasteable: bool,
        /// Files and folders this side could not read, which did not go.
        left_out: u32,
    },
    Refused(DeliveryRefusal),
    /// Either side cancelled.
    Cancelled,
    /// The session ended, or a file could not be read or written.
    Failed,
    /// Sharing is off, or stopped while the files went.
    NotShared,
    /// Files are already on the way, and only one delivery goes at a time.
    Busy,
    /// Nothing to send.
    NoFiles,
    /// None of the files could be read.
    Unreadable,
}

/// Free space a delivery leaves on the volume it is kept on.
const HEADROOM: u64 = 1 << 30;
/// How often the side keeping a delivery says how far it got.
const PROGRESS_EVERY: Duration = Duration::from_millis(200);
/// The folder in the received-files folder that holds unfinished files.
const PARTIAL: &str = ".deskstream-partial";
/// Unfinished files no delivery continued for this long are deleted.
const STALE: Duration = Duration::from_secs(7 * 24 * 3600);

/// Sends the files and folders at `paths` to the other side to keep, until it has them, either
/// side cancels, or sharing stops.
pub(super) async fn send(
    connection: quinn::Connection,
    state: Arc<State>,
    paths: Vec<PathBuf>,
    mut allowed: Allowed,
    status: watch::Sender<ShareStatus>,
    mut cancels: watch::Receiver<u64>,
) {
    let outcome = sending(
        &connection,
        &state,
        paths,
        &mut allowed,
        &status,
        &mut cancels,
    )
    .await;
    info!(?outcome, "sending files ended");
    status.send_modify(|status| {
        status.sending = None;
        status.files_sent += 1;
        status.last_sent = Some(outcome);
    });
}

async fn sending(
    connection: &quinn::Connection,
    state: &Arc<State>,
    paths: Vec<PathBuf>,
    allowed: &mut Allowed,
    status: &watch::Sender<ShareStatus>,
    cancels: &mut watch::Receiver<u64>,
) -> FilesOutcome {
    let listed = tokio::task::spawn_blocking(move || files::list(&paths)).await;
    let (entries, sources, left_out) = match listed {
        Ok(Some(listing)) if !listing.entries.is_empty() => {
            (listing.entries, listing.sources, listing.left_out)
        }
        Ok(Some(listing)) if listing.left_out > 0 => {
            info!(
                left_out = listing.left_out,
                "none of the files could be read"
            );
            return FilesOutcome::Unreadable;
        }
        Ok(Some(_)) => return FilesOutcome::NoFiles,
        Ok(None) => {
            warn!("too many files to send at once");
            return FilesOutcome::Refused(DeliveryRefusal::TooLarge);
        }
        Err(_) => return FilesOutcome::Failed,
    };
    let Ok(list) = postcard::to_stdvec(&entries) else {
        return FilesOutcome::Failed;
    };
    if list.len() > MAX_CLIPBOARD_BYTES {
        warn!(files = entries.len(), "a list of files too long to send");
        return FilesOutcome::Refused(DeliveryRefusal::TooLarge);
    }
    let files = entries.iter().filter(|entry| !entry.folder).count() as u32;
    let bytes = entries.iter().map(|entry| entry.size).sum();
    // Listing cannot be stopped, so a cancel while it ran is heard here.
    if cancels.has_changed().unwrap_or(true) {
        return FilesOutcome::Cancelled;
    }
    let seq = state.next_seq();
    let _offer = state.offer_delivery(seq, Arc::new(sources));
    if !allowed.both_from_now() {
        return FilesOutcome::NotShared;
    }
    status.send_modify(|status| {
        status.sending = Some(Progress {
            files,
            bytes,
            done: 0,
        });
    });
    // Opening and sending the list can wait on the other side, so a cancel or sharing stopping
    // ends them too.
    let (mut send, mut recv) = tokio::select! {
        biased;
        () = allowed.revoked() => return FilesOutcome::NotShared,
        _ = cancels.changed() => return FilesOutcome::Cancelled,
        opened = connection.open_bi() => match opened {
            Ok(opened) => opened,
            Err(_) => return FilesOutcome::Failed,
        },
    };
    let _ = send.set_priority(TRANSFER_PRIORITY);
    let opening = TransferOpening::Delivery {
        seq,
        len: list.len() as u32,
    };
    let writing = async {
        framing::send(&mut send, &opening).await.ok()?;
        send.write_all(&list).await.ok()
    };
    let written = tokio::select! {
        biased;
        () = allowed.revoked() => Err((FilesOutcome::NotShared, TransferCode::Refused)),
        _ = cancels.changed() => Err((FilesOutcome::Cancelled, TransferCode::Cancelled)),
        written = writing => written.ok_or((FilesOutcome::Failed, TransferCode::Cancelled)),
    };
    if let Err((outcome, stop)) = written {
        // Dropped, the stream would finish, and the other side would read a list cut short.
        let _ = send.reset(code(stop));
        return outcome;
    }
    if send.finish().is_err() {
        return FilesOutcome::Failed;
    }
    info!(seq, files, bytes, "sending files");
    loop {
        tokio::select! {
            biased;
            () = allowed.revoked() => {
                // Not a cancel, so the other side keeps what came to continue it later.
                let _ = recv.stop(code(TransferCode::Refused));
                return FilesOutcome::NotShared;
            }
            _ = cancels.changed() => {
                let _ = recv.stop(code(TransferCode::Cancelled));
                return FilesOutcome::Cancelled;
            }
            reply = framing::recv::<DeliveryReply>(&mut recv) => match reply {
                Ok(Some(DeliveryReply::Progress { done })) => status.send_modify(|status| {
                    if let Some(progress) = &mut status.sending {
                        progress.done = done.min(progress.bytes);
                    }
                }),
                Ok(Some(DeliveryReply::Delivered { pasteable })) => {
                    return FilesOutcome::Delivered {
                        files,
                        pasteable,
                        left_out,
                    };
                }
                // Hearing that sharing stopped, the other side can answer before this task looks.
                Ok(Some(DeliveryReply::Refused(_))) if allowed.is_revoked() => {
                    return FilesOutcome::NotShared;
                }
                Ok(Some(DeliveryReply::Refused(why))) => return FilesOutcome::Refused(why),
                Ok(None) => return FilesOutcome::Failed,
                Err(NetError::Read(quinn::ReadError::Reset(reset)))
                    if reset == code(TransferCode::Cancelled) =>
                {
                    return FilesOutcome::Cancelled;
                }
                Err(error) => {
                    info!(%error, "files were not delivered");
                    return FilesOutcome::Failed;
                }
            },
        }
    }
}

/// Keeps a delivery the other side sent, `len` bytes of list on `recv`, answering on `send`.
pub(super) async fn receive(
    connection: quinn::Connection,
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    (seq, len): (u64, usize),
    state: Arc<State>,
    mut allowed: Allowed,
    status: watch::Sender<ShareStatus>,
) {
    let _ = send.set_priority(TRANSFER_PRIORITY);
    let mut cancels = state.cancels.subscribe();
    // One at a time. The sender starts the next only once this one answered, which can be just
    // before this task lets go of its turn.
    let _turn = state.delivering.lock().await;
    let accepted = accept(&mut recv, len, &state, &mut allowed).await;
    let (entries, received, clipboard) = match accepted {
        Ok(accepted) => accepted,
        Err(why) => {
            refuse(&mut send, why).await;
            return;
        }
    };
    let files = entries.iter().filter(|entry| !entry.folder).count() as u32;
    let bytes = entries.iter().map(|entry| entry.size).sum();
    info!(seq, files, bytes, "receiving files");
    status.send_modify(|status| {
        status.receiving = Some(Progress {
            files,
            bytes,
            done: 0,
        });
    });
    let (progress, mut progressed) = watch::channel(0u64);
    let peer = peer_fingerprint(&connection).map(|fingerprint| fingerprint.0);
    let listed = Listed::new(connection, Arc::clone(&state.asking), seq, entries);
    let disk = Disk {
        platform: clipboard,
        unfinished: Arc::default(),
    };
    // Boxed so that it can be dropped once the delivery ended, which stops what it asked for.
    let mut fetching = Box::pin(fetch_all(listed, peer, &received.folder, &disk, &progress));
    let stopped = send.stopped();
    tokio::pin!(stopped);
    // The first bytes are said at once, so the sender sees the files start arriving.
    let mut said: Option<Instant> = None;
    let ended = loop {
        tokio::select! {
            biased;
            () = allowed.revoked() => break Ended::Stopped,
            _ = cancels.changed() => break Ended::CancelledHere,
            stopped = &mut stopped => match stopped {
                Ok(Some(stop)) if stop == code(TransferCode::Cancelled) => {
                    break Ended::CancelledThere;
                }
                // Sharing stopped there, or the connection went: what came is kept for the
                // next delivery.
                _ => break Ended::Stopped,
            },
            fetched = &mut fetching => break Ended::Fetched(fetched),
            Ok(()) = progressed.changed() => {
                let done = *progressed.borrow_and_update();
                status.send_modify(|status| {
                    if let Some(progress) = &mut status.receiving {
                        progress.done = done.min(progress.bytes);
                    }
                });
                if said.is_none_or(|said| said.elapsed() >= PROGRESS_EVERY) {
                    said = Some(Instant::now());
                    // A failed write means the sender stopped the stream, which `stopped` says.
                    let _ = framing::send(&mut send, &DeliveryReply::Progress { done }).await;
                }
            }
        }
    };
    drop(fetching);
    // Waits for a step still running on disk, so nothing appears in the folder after this.
    let unfinished = disk.unfinished.lock().await.take();
    status.send_modify(|status| status.receiving = None);
    let top = match ended {
        Ended::Fetched(Ok(top)) => top,
        Ended::Fetched(Err(why)) => {
            refuse(&mut send, why).await;
            return;
        }
        Ended::Stopped => {
            info!(
                seq,
                "stopped receiving files: sharing stopped or the session ended"
            );
            refuse(&mut send, DeliveryRefusal::NotTaken).await;
            return;
        }
        Ended::CancelledHere | Ended::CancelledThere => {
            info!(seq, "receiving files was cancelled");
            // What a cancel leaves is not continued.
            if let Some(part) = unfinished
                && let Err(error) = tokio::fs::remove_file(part).await
                && error.kind() != io::ErrorKind::NotFound
            {
                warn!(%error, "could not delete a cancelled file");
            }
            let _ = send.reset(code(TransferCode::Cancelled));
            return;
        }
    };
    info!(seq, files, bytes, "files received");
    status.send_modify(|status| status.files_received += 1);
    // Delivered files go on this side's clipboard, so a paste puts them where they are wanted,
    // before the other side hears, so it says they are ready only once they are.
    let pasteable = match local_clipboard(&state, &allowed.mine).await {
        Some(local) => match tokio::task::spawn_blocking(move || local.write_files(&top)).await {
            Ok(Ok(())) => true,
            Ok(Err(reason)) => {
                warn!(seq, %reason, "could not put received files on the clipboard");
                false
            }
            Err(_) => {
                warn!(seq, "putting received files on the clipboard crashed");
                false
            }
        },
        None => {
            warn!(
                seq,
                "received files are not on the clipboard: it is not open"
            );
            false
        }
    };
    let _ = framing::send(&mut send, &DeliveryReply::Delivered { pasteable }).await;
    let _ = send.finish();
}

enum Ended {
    Fetched(Result<Vec<PathBuf>, DeliveryRefusal>),
    /// Either side stopped sharing, or the session ended.
    Stopped,
    CancelledHere,
    CancelledThere,
}

async fn refuse(send: &mut quinn::SendStream, why: DeliveryRefusal) {
    let _ = framing::send(send, &DeliveryReply::Refused(why)).await;
    let _ = send.finish();
}

type Accepted = (Vec<FileEntry>, ReceivedFiles, Arc<dyn super::Clipboard>);

/// The delivery's list, if this side takes it.
async fn accept(
    recv: &mut quinn::RecvStream,
    len: usize,
    state: &State,
    allowed: &mut Allowed,
) -> Result<Accepted, DeliveryRefusal> {
    let (Some(received), Some(clipboard)) = (state.received.clone(), state.clipboard.clone())
    else {
        info!("refused files: this side keeps none sent to it");
        return Err(DeliveryRefusal::NotTaken);
    };
    if !allowed.both_from_now() || local_clipboard(state, &allowed.mine).await.is_none() {
        info!("refused files: this side does not share");
        return Err(DeliveryRefusal::NotTaken);
    }
    if len > MAX_CLIPBOARD_BYTES {
        warn!(
            bytes = len,
            "refused a list of files longer than a copy may be"
        );
        return Err(DeliveryRefusal::TooLarge);
    }
    let entries = match recv.read_to_end(len).await {
        Ok(bytes) if bytes.len() == len => postcard::from_bytes::<Vec<FileEntry>>(&bytes).ok(),
        _ => None,
    };
    // A list a delivery could follow out of the folder it is kept in is not taken at all. Checked
    // whole before any file is asked for, so a file asked for ahead has a folder to go in.
    let Some(entries) = entries.filter(|entries| {
        entries.len() <= MAX_FILES
            && entries.iter().all(|entry| entry.names().is_some())
            && folders_come_first(entries)
    }) else {
        warn!(
            bytes = len,
            "the other machine sent a list of files that does not decode or keep its order"
        );
        return Err(DeliveryRefusal::Failed);
    };
    let bytes = entries
        .iter()
        .try_fold(0u64, |sum, entry| sum.checked_add(entry.size));
    let Some(bytes) = bytes.filter(|&bytes| bytes <= received.largest) else {
        info!(
            largest = received.largest,
            "refused files larger than this side takes"
        );
        return Err(DeliveryRefusal::TooLarge);
    };
    let folder = received.folder.clone();
    let platform = Arc::clone(&clipboard);
    let free = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&folder)?;
        platform.free_space(&folder)
    })
    .await;
    match free {
        Ok(Ok(free)) if free >= bytes.saturating_add(HEADROOM) => {
            Ok((entries, received, clipboard))
        }
        Ok(Ok(free)) => {
            info!(bytes, free, "refused files: not enough free space");
            Err(DeliveryRefusal::NoSpace)
        }
        Ok(Err(error)) => {
            warn!(%error, "could not make the received-files folder or read its free space");
            Err(DeliveryRefusal::Failed)
        }
        Err(_) => Err(DeliveryRefusal::Failed),
    }
}

/// Whether each file and folder comes after the folder that holds it.
fn folders_come_first(entries: &[FileEntry]) -> bool {
    let mut folders = HashSet::new();
    entries.iter().all(|entry| {
        let held = match entry.path.rsplit_once('/') {
            Some((parent, _)) => folders.contains(parent),
            None => true,
        };
        if entry.folder {
            folders.insert(entry.path.as_str());
        }
        held
    })
}

/// Logs why a delivery failed, for `map_err`.
fn failed(what: &'static str) -> impl FnOnce(io::Error) -> DeliveryRefusal {
    move |error| {
        warn!(%error, "{what}");
        DeliveryRefusal::Failed
    }
}

/// Where a delivery's files are written, one step at a time and in list order.
struct Disk {
    platform: Arc<dyn super::Clipboard>,
    /// The part of the file being written. Held by each step until it is done, so locking it
    /// waits for one that outlived the delivery that started it.
    unfinished: Arc<tokio::sync::Mutex<Option<PathBuf>>>,
}

impl Disk {
    /// Runs one step on a blocking thread, all of a small file's work together.
    async fn step<T: Send + 'static>(
        &self,
        step: impl FnOnce(&dyn super::Clipboard, &mut Option<PathBuf>) -> Result<T, DeliveryRefusal>
        + Send
        + 'static,
    ) -> Result<T, DeliveryRefusal> {
        let mut unfinished = Arc::clone(&self.unfinished).lock_owned().await;
        let platform = Arc::clone(&self.platform);
        tokio::task::spawn_blocking(move || step(&*platform, &mut unfinished))
            .await
            .map_err(io::Error::other)
            .map_err(failed("writing received files crashed"))?
    }

    async fn make_folder(&self, parent: PathBuf, name: String) -> Result<PathBuf, DeliveryRefusal> {
        self.step(move |platform, _| {
            let made = place(&parent, &name, true, |path| std::fs::create_dir(path))
                .map_err(failed("could not make a received folder"))?;
            // An app is a folder, and macOS checks the mark on the folder itself.
            platform
                .mark_received(&made)
                .map_err(failed("could not mark a received folder"))?;
            Ok(made)
        })
        .await
    }

    /// Keeps the whole of a small file, by way of `part`, which must not exist.
    async fn keep_whole(
        &self,
        bytes: Bytes,
        modified: Option<u64>,
        part: PathBuf,
        to: (PathBuf, String),
    ) -> Result<PathBuf, DeliveryRefusal> {
        self.step(move |platform, unfinished| {
            *unfinished = Some(part.clone());
            // Only a new file: a part that could not be deleted is linked to a file kept before.
            let mut file = std::fs::File::create_new(&part)
                .map_err(failed("could not write a received file"))?;
            io::Write::write_all(&mut file, &bytes)
                .map_err(failed("could not write a received file"))?;
            date(&file, modified);
            drop(file);
            keep(platform, unfinished, &part, &to)
        })
        .await
    }

    /// Keeps the file whose bytes are all in `part`.
    async fn keep_part(
        &self,
        part: PathBuf,
        to: (PathBuf, String),
    ) -> Result<PathBuf, DeliveryRefusal> {
        self.step(move |platform, unfinished| keep(platform, unfinished, &part, &to))
            .await
    }
}

/// Moves the whole file at `part` to a free name in its folder.
fn keep(
    platform: &dyn super::Clipboard,
    unfinished: &mut Option<PathBuf>,
    part: &Path,
    (parent, name): &(PathBuf, String),
) -> Result<PathBuf, DeliveryRefusal> {
    // Marked before it appears, and the link shares the mark, so no way out of this leaves a file
    // the system would not warn about.
    platform
        .mark_received(part)
        .map_err(failed("could not mark a received file"))?;
    let placed = place(parent, name, false, |path| std::fs::hard_link(part, path))
        .map_err(failed("could not keep a received file"))?;
    // Left there, it would be taken for the start of the next file like it.
    std::fs::remove_file(part).map_err(failed("could not delete a received file's part"))?;
    *unfinished = None;
    Ok(placed)
}

/// Gives a received file the time it was last changed on the other side.
fn date(file: &std::fs::File, modified: Option<u64>) {
    let time =
        modified.and_then(|ms| SystemTime::UNIX_EPOCH.checked_add(Duration::from_millis(ms)));
    if let Some(time) = time {
        // Only the time shown; the file is whole either way.
        let _ = file.set_modified(time);
    }
}

/// Fetches every file and makes every folder of `listed` in `folder`, saying bytes written on
/// `progress`. Returns where the copy's top-level files and folders went.
async fn fetch_all(
    listed: Listed,
    peer: Option<[u8; 32]>,
    folder: &Path,
    disk: &Disk,
    progress: &watch::Sender<u64>,
) -> Result<Vec<PathBuf>, DeliveryRefusal> {
    let received = folder.to_path_buf();
    let partial = received.join(PARTIAL);
    let parts = partial.clone();
    let held = disk
        .step(move |_, _| {
            unfinished_parts(&parts)
                .map_err(failed("could not open the folder for unfinished files"))
        })
        .await?;
    // A small file is fetched whole before it is written, unless a part of it is here to continue.
    let whole = |entry: &FileEntry| {
        entry.size <= u64::from(SMALL_FILE)
            && (held.is_empty() || !held.contains(OsStr::new(&part_name(peer, entry))))
    };
    let mut ahead = ReadAhead::new(listed.clone());
    let mut folders: HashMap<&str, PathBuf> = HashMap::new();
    let mut top = Vec::new();
    let mut done = 0u64;
    for (index, entry) in (0u32..).zip(listed.entries()) {
        let (parent, name) = match entry.path.rsplit_once('/') {
            // `accept` took no list with a file before its folder.
            Some((parent, name)) => (folders.get(parent).ok_or(DeliveryRefusal::Failed)?, name),
            None => (&received, entry.path.as_str()),
        };
        let to = (parent.clone(), file_name(name));
        let placed = if entry.folder {
            let made = disk.make_folder(to.0, to.1).await?;
            folders.insert(&entry.path, made.clone());
            made
        } else {
            let part = partial.join(part_name(peer, entry));
            if whole(entry) {
                let mut download = ahead.take(index, 0, whole);
                let bytes = download
                    .whole()
                    .await
                    .map_err(failed("a delivered file did not come"))?;
                disk.keep_whole(bytes, entry.modified, part, to).await?
            } else {
                *disk.unfinished.lock().await = Some(part.clone());
                let offset = continue_from(&part, entry).await?;
                let download = ahead.take(index, offset, whole);
                write_part(download, entry, &part, offset, done, progress).await?;
                disk.keep_part(part, to).await?
            }
        };
        if !entry.folder {
            done += entry.size;
            progress.send_replace(done);
        }
        if !entry.path.contains('/') {
            top.push(placed);
        }
    }
    Ok(top)
}

/// How much of `entry` its part already holds. Deletes a part that is not the start of it.
async fn continue_from(part: &Path, entry: &FileEntry) -> Result<u64, DeliveryRefusal> {
    match tokio::fs::metadata(part).await {
        // Named by the file's path, size and time, so what it holds is the start of this file.
        Ok(held) if entry.modified.is_some() && held.len() <= entry.size => {
            info!(
                offset = held.len(),
                "continuing a file a delivery left unfinished"
            );
            Ok(held.len())
        }
        // What comes is added to the part, so one that stays would spoil the file.
        Ok(_) => tokio::fs::remove_file(part)
            .await
            .map(|()| 0)
            .map_err(failed("could not delete a part of another file")),
        Err(_) => Ok(0),
    }
}

/// Writes `download`, which starts at `offset` of `entry`, to the end of `part`.
async fn write_part(
    mut download: Download,
    entry: &FileEntry,
    part: &Path,
    offset: u64,
    done: u64,
    progress: &watch::Sender<u64>,
) -> Result<(), DeliveryRefusal> {
    // Written in place rather than on a blocking thread: a cancel drops this future, and a write
    // still running elsewhere would land after the cancel deleted the part, or after the next
    // delivery read how much of it there is. A chunk is small enough not to hold the runtime up.
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(part)
        .map_err(failed("could not write a received file"))?;
    let mut position = offset;
    while let Some(chunk) = download.received.recv().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) {
                    // The file changed on the other side: what is here is of the old one.
                    let _ = tokio::fs::remove_file(part).await;
                }
                return Err(failed("a delivered file did not come")(error));
            }
        };
        io::Write::write_all(&mut file, &chunk)
            .map_err(failed("could not write a received file"))?;
        position += chunk.len() as u64;
        progress.send_replace(done + position);
    }
    if position != entry.size {
        warn!("a delivered file ended short");
        return Err(DeliveryRefusal::Failed);
    }
    date(&file, entry.modified);
    Ok(())
}

/// Where a part of `entry` from `peer` is kept: named by what it is a part of, so the same file
/// sent again by the same machine finds it, and no other machine's delivery does.
fn part_name(peer: Option<[u8; 32]>, entry: &FileEntry) -> String {
    let mut hash = Sha256::new();
    hash.update(peer.unwrap_or_default());
    hash.update(entry.path.as_bytes());
    hash.update(entry.size.to_le_bytes());
    hash.update(entry.modified.unwrap_or_default().to_le_bytes());
    let digest = hash.finalize();
    digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Makes `name` in `parent` with `make`, which fails if the path is taken, adding " 2", " 3"
/// and so on until a name is free, so nothing already there is replaced.
fn place(
    parent: &Path,
    name: &str,
    folder: bool,
    make: impl Fn(&Path) -> io::Result<()>,
) -> io::Result<PathBuf> {
    // A file's number goes before its extension; a folder's and a dot file's at the end.
    let (stem, extension) = match name.rfind('.') {
        Some(at) if !folder && at > 0 => name.split_at(at),
        _ => (name, ""),
    };
    for number in 1u32.. {
        let path = if number == 1 {
            parent.join(name)
        } else {
            parent.join(format!("{stem} {number}{extension}"))
        };
        match make(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("no free name"))
}

/// Makes the folder for unfinished files at `partial` if it is not there, deletes the parts in it
/// no delivery continued for [`STALE`], and names the others.
fn unfinished_parts(partial: &Path) -> io::Result<HashSet<OsString>> {
    std::fs::create_dir_all(partial)?;
    let mut parts = HashSet::new();
    for entry in std::fs::read_dir(partial)? {
        let entry = entry?;
        let old = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .is_ok_and(|modified| modified.elapsed().is_ok_and(|age| age > STALE));
        // One that stays is continued like any other.
        if !old || std::fs::remove_file(entry.path()).is_err() {
            parts.insert(entry.file_name());
        }
    }
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_taken_name_gets_a_number_before_its_extension() {
        let dir = tempfile::tempdir().unwrap();
        let make = |path: &Path| {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map(drop)
        };
        for expected in ["a.txt", "a 2.txt", "a 3.txt"] {
            let placed = place(dir.path(), "a.txt", false, make).unwrap();
            assert_eq!(placed, dir.path().join(expected));
        }
        let placed = place(dir.path(), ".env", false, make).unwrap();
        assert_eq!(placed, dir.path().join(".env"));
        let placed = place(dir.path(), ".env", false, make).unwrap();
        assert_eq!(placed, dir.path().join(".env 2"));
        let folder = |path: &Path| std::fs::create_dir(path);
        std::fs::create_dir(dir.path().join("v1.2")).unwrap();
        let placed = place(dir.path(), "v1.2", true, folder).unwrap();
        assert_eq!(placed, dir.path().join("v1.2 2"));
    }
}
