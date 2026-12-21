//! Deliveries: files one side asks the other to fetch now and keep, rather than when a paste asks.
//! The side keeping them fetches each file as a paste would, into a part file it renames into
//! place only once whole, so its folder never shows half a file. A part left by a lost connection
//! is continued when the same file comes again; a cancel deletes it.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use deskstream_proto::share::{
    DeliveryRefusal, DeliveryReply, FileEntry, MAX_CLIPBOARD_BYTES, MAX_FILES, TransferCode,
    TransferOpening,
};
use sha2::{Digest, Sha256};
use tokio::sync::watch;
use tracing::{info, warn};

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

fn code(code: TransferCode) -> quinn::VarInt {
    quinn::VarInt::from_u32(code as u32)
}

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
    let current = Arc::new(Mutex::new(None));
    let fetching = fetch_all(
        &connection,
        seq,
        &entries,
        &received,
        &*clipboard,
        &progress,
        &current,
    );
    tokio::pin!(fetching);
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
            let part = current.lock().unwrap_or_else(|p| p.into_inner()).take();
            if let Some(part) = part {
                // What a cancel leaves is not continued.
                let _ = tokio::fs::remove_file(part).await;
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
    // A list a delivery could follow out of the folder it is kept in is not taken at all.
    let Some(entries) = entries.filter(|entries| {
        entries.len() <= MAX_FILES && entries.iter().all(|entry| entry.names().is_some())
    }) else {
        warn!(
            bytes = len,
            "the other machine sent a list of files that does not decode"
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

/// Fetches every file and makes every folder of `entries`, saying bytes written on `progress`.
/// The path of the file being fetched is in `current` while it is. Returns where the copy's
/// top-level files and folders went.
async fn fetch_all(
    connection: &quinn::Connection,
    seq: u64,
    entries: &[FileEntry],
    received: &ReceivedFiles,
    platform: &dyn super::Clipboard,
    progress: &watch::Sender<u64>,
    current: &Mutex<Option<PathBuf>>,
) -> Result<Vec<PathBuf>, DeliveryRefusal> {
    let failed = |what: &str, error: io::Error| {
        warn!(%error, "{what}");
        DeliveryRefusal::Failed
    };
    let partial = received.folder.join(PARTIAL);
    tokio::fs::create_dir_all(&partial)
        .await
        .map_err(|error| failed("could not make the folder for unfinished files", error))?;
    remove_stale(&partial).await;
    let peer = peer_fingerprint(connection).map(|fingerprint| fingerprint.0);
    let mut folders: HashMap<&str, PathBuf> = HashMap::new();
    let mut top = Vec::new();
    let mut done = 0u64;
    let mut upcoming = None;
    for (index, entry) in entries.iter().enumerate() {
        let (parent, name) = match entry.path.rsplit_once('/') {
            Some((parent, name)) => match folders.get(parent) {
                Some(parent) => (parent.clone(), name),
                None => {
                    warn!("a delivery lists a file before the folder that holds it");
                    return Err(DeliveryRefusal::Failed);
                }
            },
            None => (received.folder.clone(), entry.path.as_str()),
        };
        let name = file_name(name);
        let placed = if entry.folder {
            let made = place(&parent, &name, true, |path| std::fs::create_dir(path)).await;
            let made = made.map_err(|error| failed("could not make a received folder", error))?;
            folders.insert(&entry.path, made.clone());
            // An app is a folder, and macOS checks the mark on the folder itself.
            if let Err(error) = platform.mark_received(&made) {
                return Err(failed("could not mark a received folder", error));
            }
            made
        } else {
            let part = partial.join(part_name(peer, entry));
            *current.lock().unwrap_or_else(|p| p.into_inner()) = Some(part.clone());
            fetch_file(
                connection,
                (seq, index as u32),
                entry,
                &part,
                upcoming.take(),
                done,
                progress,
            )
            .await?;
            // Overlap one network request with marking and linking. Only this loop writes
            // files. If we cannot rule out a partial, wait for the normal resume check.
            if let Some(next) = entries
                .get(index + 1)
                .filter(|next| small_sibling(entry, next))
                && matches!(
                    tokio::fs::try_exists(partial.join(part_name(peer, next))).await,
                    Ok(false)
                )
            {
                upcoming = Some(files::Download::start(
                    &tokio::runtime::Handle::current(),
                    connection,
                    seq,
                    index as u32 + 1,
                    0,
                ));
            }
            // Marked before it appears, and the link shares the mark, so no way out of this
            // leaves a file the system would not warn about.
            if let Err(error) = platform.mark_received(&part) {
                return Err(failed("could not mark a received file", error));
            }
            let whole = part.clone();
            let placed = place(&parent, &name, false, move |path| {
                std::fs::hard_link(&whole, path)
            });
            let placed = placed.await;
            let placed = placed.map_err(|error| failed("could not keep a received file", error))?;
            let _ = tokio::fs::remove_file(&part).await;
            *current.lock().unwrap_or_else(|p| p.into_inner()) = None;
            done += entry.size;
            placed
        };
        if !entry.path.contains('/') {
            top.push(placed);
        }
    }
    Ok(top)
}

fn small_sibling(current: &FileEntry, next: &FileEntry) -> bool {
    !next.folder
        && next.size <= files::CHUNK as u64
        && next.path.rsplit_once('/').map(|(p, _)| p)
            == current.path.rsplit_once('/').map(|(p, _)| p)
}

/// Fetches the file at `index` of delivery `seq` into `part`, continuing what it holds when
/// it is that same file.
async fn fetch_file(
    connection: &quinn::Connection,
    (seq, index): (u64, u32),
    entry: &FileEntry,
    part: &Path,
    upcoming: Option<files::Download>,
    done: u64,
    progress: &watch::Sender<u64>,
) -> Result<(), DeliveryRefusal> {
    let failed = |what: &str, error: io::Error| {
        warn!(%error, "{what}");
        DeliveryRefusal::Failed
    };
    let held = tokio::fs::metadata(part)
        .await
        .map(|metadata| metadata.len());
    let offset = match held {
        // Named by the file's path, size and time, so what it holds is the start of this file.
        Ok(held) if entry.modified.is_some() && held <= entry.size => held,
        Ok(_) => {
            let _ = tokio::fs::remove_file(part).await;
            0
        }
        Err(_) => 0,
    };
    if offset > 0 {
        info!(offset, "continuing a file a delivery left unfinished");
    }
    // Written in place rather than on a blocking thread: a cancel drops this future, and a write
    // still running elsewhere would land after the cancel deleted the part, or after the next
    // delivery read how much of it there is. A chunk is small enough not to hold the runtime up.
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(part)
        .map_err(|error| failed("could not write a received file", error))?;
    let mut download = upcoming.filter(|_| offset == 0).unwrap_or_else(|| {
        files::Download::start(
            &tokio::runtime::Handle::current(),
            connection,
            seq,
            index,
            offset,
        )
    });
    let mut position = offset;
    while let Some(chunk) = download.received.recv().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                if error.kind() == io::ErrorKind::NotFound {
                    // The file changed on the other side: what is here is of the old one.
                    let _ = tokio::fs::remove_file(part).await;
                }
                return Err(failed("a delivered file did not come", error));
            }
        };
        if position + chunk.len() as u64 > entry.size {
            let _ = tokio::fs::remove_file(part).await;
            warn!("a delivered file came longer than listed");
            return Err(DeliveryRefusal::Failed);
        }
        io::Write::write_all(&mut file, &chunk)
            .map_err(|error| failed("could not write a received file", error))?;
        position += chunk.len() as u64;
        progress.send_replace(done + position);
    }
    if position != entry.size {
        warn!("a delivered file ended short");
        return Err(DeliveryRefusal::Failed);
    }
    if let Some(modified) = entry.modified {
        let time = SystemTime::UNIX_EPOCH + Duration::from_millis(modified);
        // Only the time shown; the file is whole either way.
        let _ = file.set_modified(time);
    }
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
async fn place(
    parent: &Path,
    name: &str,
    folder: bool,
    make: impl Fn(&Path) -> io::Result<()> + Send + 'static,
) -> io::Result<PathBuf> {
    let (parent, name) = (parent.to_path_buf(), name.to_owned());
    tokio::task::spawn_blocking(move || {
        // A file's number goes before its extension; a folder's and a dot file's at the end.
        let (stem, extension) = match name.rfind('.') {
            Some(at) if !folder && at > 0 => name.split_at(at),
            _ => (name.as_str(), ""),
        };
        for number in 1u32.. {
            let path = if number == 1 {
                parent.join(&name)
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
    })
    .await
    .map_err(io::Error::other)?
}

/// Deletes parts no delivery continued for [`STALE`].
async fn remove_stale(partial: &Path) {
    let partial = partial.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || {
        for entry in std::fs::read_dir(partial)?.flatten() {
            let old = entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .is_ok_and(|modified| modified.elapsed().is_ok_and(|age| age > STALE));
            if old {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        io::Result::Ok(())
    })
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_taken_name_gets_a_number_before_its_extension() {
        let dir = tempfile::tempdir().unwrap();
        let make = |path: &Path| {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(path)
                .map(drop)
        };
        for expected in ["a.txt", "a 2.txt", "a 3.txt"] {
            let placed = place(dir.path(), "a.txt", false, make).await.unwrap();
            assert_eq!(placed, dir.path().join(expected));
        }
        let placed = place(dir.path(), ".env", false, make).await.unwrap();
        assert_eq!(placed, dir.path().join(".env"));
        let placed = place(dir.path(), ".env", false, make).await.unwrap();
        assert_eq!(placed, dir.path().join(".env 2"));
        let folder = |path: &Path| std::fs::create_dir(path);
        std::fs::create_dir(dir.path().join("v1.2")).unwrap();
        let placed = place(dir.path(), "v1.2", true, folder).await.unwrap();
        assert_eq!(placed, dir.path().join("v1.2 2"));
    }
}
