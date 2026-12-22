//! Files in a copy or a delivery: listed when they are copied, and served only when the other
//! machine asks for one, each on a transfer stream of its own. The side reading grants the side
//! sending credit as it takes the bytes, so a slow paste holds no more than [`FILE_CREDIT`] in
//! flight.
//!
//! [`FILE_CREDIT`]: deskstream_proto::share::FILE_CREDIT

use std::io::{self, Read, Seek};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use bytes::Bytes;
use deskstream_proto::share::{
    FileEntry, MAX_FILES, MAX_TRANSFERS, SMALL_FILE, SMALL_FILES_BYTES, TransferCode,
};
use tokio::io::AsyncReadExt;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tracing::{debug, info, warn};

use super::{Allowed, TRANSFER_PRIORITY};
use crate::framing;

/// The most bytes of a file read from disk or the network at once.
pub(super) const CHUNK: usize = 256 << 10;

/// A copied file as it was when copied, so one that changed since is not sent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Source {
    path: PathBuf,
    size: u64,
    modified: Option<SystemTime>,
    /// Which file it is, so a link put in its place later is not read instead.
    identity: Option<(u64, u64)>,
}

/// The device and inode of the file `metadata` describes, where the platform says.
fn identity(metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((metadata.dev(), metadata.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        None
    }
}

/// Where each entry of a copy's file list is on this machine: None for a folder.
pub(super) type Sources = Vec<Option<Source>>;

pub(super) fn code(code: TransferCode) -> quinn::VarInt {
    quinn::VarInt::from_u32(code as u32)
}

/// Copied files and folders, as a list for the other side and where each is here.
pub(super) struct Listing {
    pub entries: Vec<FileEntry>,
    pub sources: Sources,
    /// Files and folders that could not be read, or whose names the list cannot hold.
    pub left_out: u32,
}

/// Lists copied files and folders, each folder before what it holds. A link inside a folder is
/// left out, so the listing never leaves the folders copied, and so are files it cannot read,
/// which it counts. None when there are more than [`MAX_FILES`].
pub(super) fn list(paths: &[PathBuf]) -> Option<Listing> {
    let mut entries = Vec::new();
    let mut sources = Vec::new();
    let mut left_out = 0u32;
    // Taken from the end: what is on disk, where it goes in the copy, and whether it is one of
    // the copied paths, which may be a link the person chose.
    let mut pending: Vec<(PathBuf, String, bool)> = Vec::new();
    for path in paths.iter().rev() {
        match path.file_name().and_then(|name| name.to_str()) {
            Some(name) => pending.push((path.clone(), wire_name(name), true)),
            None => left_out += 1,
        }
    }
    while let Some((path, name, copied)) = pending.pop() {
        let metadata = if copied {
            std::fs::metadata(&path)
        } else {
            std::fs::symlink_metadata(&path)
        };
        let Ok(metadata) = metadata else {
            info!("a copied file could not be read; it is left out");
            left_out += 1;
            continue;
        };
        if !metadata.is_dir() && !metadata.is_file() {
            continue;
        }
        if entries.len() == MAX_FILES {
            return None;
        }
        if metadata.is_file() {
            entries.push(FileEntry {
                path: name,
                size: metadata.len(),
                folder: false,
                modified: metadata.modified().ok().and_then(millis),
            });
            sources.push(Some(Source {
                path,
                size: metadata.len(),
                modified: metadata.modified().ok(),
                identity: identity(&metadata),
            }));
            continue;
        }
        entries.push(FileEntry {
            path: name.clone(),
            size: 0,
            folder: true,
            modified: None,
        });
        sources.push(None);
        let Ok(folder) = std::fs::read_dir(&path) else {
            info!("a copied folder could not be read; it goes empty");
            left_out += 1;
            continue;
        };
        let mut held: Vec<(PathBuf, String)> = Vec::new();
        for entry in folder {
            let Some((child, path)) = entry
                .ok()
                .and_then(|entry| Some((entry.file_name().into_string().ok()?, entry.path())))
            else {
                left_out += 1;
                continue;
            };
            // Finder's own record of a folder's view, which no other system uses.
            if child != ".DS_Store" {
                held.push((path, format!("{name}/{}", wire_name(&child))));
            }
        }
        held.sort_by(|a, b| b.1.cmp(&a.1));
        pending.extend(held.into_iter().map(|(path, name)| (path, name, false)));
    }
    Some(Listing {
        entries,
        sources,
        left_out,
    })
}

/// `time` in milliseconds since the Unix epoch, as a list holds it.
fn millis(time: SystemTime) -> Option<u64> {
    let since = time.duration_since(std::time::UNIX_EPOCH).ok()?;
    u64::try_from(since.as_millis()).ok()
}

/// `name` as a list may hold it: a Mac name may hold a backslash, which a receiver refuses.
fn wire_name(name: &str) -> String {
    name.replace('\\', "_")
}

/// What this side holds at once of the files the other side asked for, however many it asks for.
pub(super) struct Serving {
    /// Files longer than [`SMALL_FILE`], each holding a chunk and the credit it was granted.
    large: Semaphore,
    /// Bytes of small files, which are read whole.
    small: Arc<Semaphore>,
}

impl Default for Serving {
    fn default() -> Self {
        Self {
            large: Semaphore::new(MAX_TRANSFERS as usize),
            small: Arc::new(Semaphore::new(SMALL_FILES_BYTES as usize)),
        }
    }
}

/// A small file read whole. Its room is taken for as long as anything holds its bytes: a read that
/// outlives its stream, or QUIC until the other side has them.
struct Whole {
    bytes: Vec<u8>,
    _room: OwnedSemaphorePermit,
}

impl AsRef<[u8]> for Whole {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Sends a file the other side asked for, if `source` is one this side offered, from `offset`,
/// within the credit it grants.
pub(super) async fn serve(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    source: Option<Source>,
    offset: u64,
    mut allowed: Allowed,
    serving: &Serving,
) {
    let Some(source) = source.filter(|source| offset <= source.size) else {
        info!("refused a file not on offer");
        let _ = send.reset(code(TransferCode::Unavailable));
        return;
    };
    let bytes = source.size - offset;
    let _ = send.set_priority(TRANSFER_PRIORITY);
    let sending = async {
        // Acquiring fails only once closed, which these never are.
        let (_room, served) = if bytes <= u64::from(SMALL_FILE) {
            let room = Arc::clone(&serving.small).acquire_many_owned(bytes as u32);
            let Ok(room) = room.await else {
                return Served::Ended;
            };
            let served = send_small(&mut send, &mut recv, source, offset, room).await;
            (None, served)
        } else {
            let room = serving.large.acquire().await.ok();
            let served = send_large(&mut send, &mut recv, source, offset).await;
            (room, served)
        };
        // QUIC keeps what it sent until the other side has it, or until a reset lets it go.
        match served {
            Served::Whole if send.finish().is_ok() => drop(send.stopped().await),
            Served::Ended => drop(send.reset(code(TransferCode::Cancelled))),
            _ => {}
        }
        served
    };
    // Once either side stops sharing nothing more goes, even if it shares again.
    let served = tokio::select! {
        biased;
        () = allowed.revoked() => Served::Revoked,
        served = sending => served,
    };
    match served {
        Served::Whole => debug!(bytes, "file sent"),
        Served::Changed => {
            info!("a file asked for changed or went since it was copied");
            let _ = send.reset(code(TransferCode::Unavailable));
        }
        Served::Revoked => {
            info!("stopped sending a file: sharing stopped");
            let _ = send.reset(code(TransferCode::Cancelled));
        }
        Served::Ended => info!("stopped sending a file: the paste stopped or the session ended"),
    }
}

/// How sending a file ended.
enum Served {
    Whole,
    /// It is not as it was when copied, or became so while it was read.
    Changed,
    /// Either side stopped sharing.
    Revoked,
    /// The paste stopped, or the connection went.
    Ended,
}

/// Runs `work` on a file on a blocking thread. None when the file is not as it was when copied.
async fn on_disk<T: Send + 'static>(
    work: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    match tokio::task::spawn_blocking(work).await {
        Ok(done) => done,
        Err(error) => {
            warn!(%error, "reading a file to send crashed");
            None
        }
    }
}

/// Opens `source` at `offset`, if it is the file copied and has not changed.
fn open(source: &Source, offset: u64) -> Option<std::fs::File> {
    let mut file = std::fs::File::open(&source.path).ok()?;
    if !unchanged(&file.metadata().ok()?, source) {
        return None;
    }
    if offset != 0 {
        file.seek(io::SeekFrom::Start(offset)).ok()?;
    }
    Some(file)
}

/// The other side's `credit`, once it grants some when it has none left. None when it grants no
/// more.
async fn granted(recv: &mut quinn::RecvStream, mut credit: u64) -> Option<u64> {
    while credit == 0 {
        credit = framing::recv_brief::<u32>(recv).await.ok()??.into();
    }
    Some(credit)
}

/// How many pieces QUIC may split a small file into as the other side makes room for it. A slow
/// link takes a packet at a time, a few hundred for the largest. Each piece costs memory to track,
/// so a peer that makes room for a few bytes at a time gets no more of the file.
const MAX_PIECES: usize = 1024;

/// Reads the file in one trip to a blocking thread rather than one for each step, which adds up
/// over thousands of them, and sends it at once when the credit covers it. Whoever asks grants all
/// of a small file at first.
async fn send_small(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    source: Source,
    offset: u64,
    room: OwnedSemaphorePermit,
) -> Served {
    let left = source.size - offset;
    let whole = on_disk(move || {
        let mut file = open(&source, offset)?;
        let mut bytes = vec![0; left as usize];
        file.read_exact(&mut bytes).ok()?;
        unchanged(&file.metadata().ok()?, &source).then_some(Whole { bytes, _room: room })
    });
    let Some(whole) = whole.await else {
        return Served::Changed;
    };
    let mut credit = 0;
    while credit < left {
        match granted(recv, 0).await {
            Some(more) => credit += more,
            None => return Served::Ended,
        }
    }
    let mut unsent = [Bytes::from_owner(whole)];
    for _ in 0..MAX_PIECES {
        if send.write_chunks(&mut unsent).await.is_err() {
            return Served::Ended;
        }
        if unsent[0].is_empty() {
            return Served::Whole;
        }
    }
    Served::Ended
}

async fn send_large(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    source: Source,
    offset: u64,
) -> Served {
    let opened = on_disk(move || Some((open(&source, offset)?, source))).await;
    let Some((file, source)) = opened else {
        return Served::Changed;
    };
    let mut file = tokio::fs::File::from_std(file);
    let (mut position, mut credit) = (offset, 0);
    let mut buffer = vec![0; CHUNK];
    while position < source.size {
        let Some(most) = granted(recv, credit).await else {
            return Served::Ended;
        };
        let len = most.min(buffer.len() as u64).min(source.size - position) as usize;
        if file.read_exact(&mut buffer[..len]).await.is_err() {
            return Served::Changed;
        }
        if send.write_all(&buffer[..len]).await.is_err() {
            return Served::Ended;
        }
        credit = most - len as u64;
        position += len as u64;
    }
    // A file written to while it was read would paste as neither version.
    if file
        .metadata()
        .await
        .is_ok_and(|now| unchanged(&now, &source))
    {
        Served::Whole
    } else {
        Served::Changed
    }
}

fn unchanged(now: &std::fs::Metadata, source: &Source) -> bool {
    now.len() == source.size
        && now.modified().ok() == source.modified
        && identity(now) == source.identity
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use crate::{tls, transport};

    #[test]
    fn a_copied_folder_lists_before_what_it_holds_and_links_inside_stay_out() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Trip");
        std::fs::create_dir_all(root.join("b/c")).unwrap();
        std::fs::write(root.join("a.txt"), "aa").unwrap();
        std::fs::write(root.join("b/c/d.txt"), "dddd").unwrap();
        // A name a Mac allows and a receiver refuses; on Windows it would be a path.
        #[cfg(unix)]
        std::fs::write(root.join("b/x\\y.txt"), "xy").unwrap();
        std::fs::write(root.join(".DS_Store"), "x").unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, "secret").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("link.txt")).unwrap();
        let single = dir.path().join("single.bin");
        std::fs::write(&single, [0; 10]).unwrap();

        // A name that is not Unicode, which only Linux allows.
        #[cfg(target_os = "linux")]
        std::fs::write(
            root.join(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"bad\xff")),
            "x",
        )
        .unwrap();
        let Listing {
            entries,
            sources,
            left_out,
        } = list(&[root, single]).unwrap();
        assert_eq!(left_out, u32::from(cfg!(target_os = "linux")));
        let listed: Vec<(&str, u64, bool)> = entries
            .iter()
            .map(|entry| (entry.path.as_str(), entry.size, entry.folder))
            .collect();
        let mut expected = vec![
            ("Trip", 0, true),
            ("Trip/a.txt", 2, false),
            ("Trip/b", 0, true),
            ("Trip/b/c", 0, true),
            ("Trip/b/c/d.txt", 4, false),
        ];
        #[cfg(unix)]
        expected.push(("Trip/b/x_y.txt", 2, false));
        expected.push(("single.bin", 10, false));
        assert_eq!(listed, expected);
        assert_eq!(sources.len(), entries.len());
        assert!(sources[0].is_none() && sources[1].is_some());
    }

    /// Sends the largest small file to a peer that never makes room for more than `window` bytes.
    /// Returns how that ended and what came.
    async fn send_through(window: u32) -> (Served, Vec<u8>) {
        let (host, pc) = (Identity::generate().unwrap(), Identity::generate().unwrap());
        let endpoint = transport::host_endpoint(&host, ([127, 0, 0, 1], 0).into()).unwrap();
        let tls = tls::client_config(&pc, Some(host.fingerprint())).unwrap();
        let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls).unwrap();
        let mut config = quinn::ClientConfig::new(Arc::new(crypto));
        let mut limits = quinn::TransportConfig::default();
        limits.stream_receive_window(window.into());
        config.transport_config(Arc::new(limits));
        let dialer = quinn::Endpoint::client(([127, 0, 0, 1], 0).into()).unwrap();
        let connecting = dialer
            .connect_with(config, endpoint.local_addr().unwrap(), "localhost")
            .unwrap();
        let accepting = async { endpoint.accept().await.unwrap().await.unwrap() };
        let (connection, accepted) = tokio::join!(connecting, accepting);
        let connection = connection.unwrap();
        let (mut asking, mut coming) = connection.open_bi().await.unwrap();
        let credit = deskstream_proto::control::encode_frame(&SMALL_FILE).unwrap();
        asking.write_all(&credit).await.unwrap();
        let (mut send, mut recv) = accepted.accept_bi().await.unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small");
        std::fs::write(&path, vec![7; SMALL_FILE as usize]).unwrap();
        let source = list(&[path]).unwrap().sources[0].clone().unwrap();
        let room = Arc::new(Semaphore::new(1)).acquire_owned().await.unwrap();
        let sending = async {
            let served = send_small(&mut send, &mut recv, source, 0, room).await;
            send.finish().unwrap();
            served
        };
        let receiving = coming.read_to_end(SMALL_FILE as usize);
        let (served, came) = tokio::join!(sending, receiving);
        (served, came.unwrap())
    }

    #[tokio::test]
    async fn a_small_file_goes_in_a_bounded_number_of_pieces() {
        let (served, came) = send_through(16 << 10).await;
        assert!(matches!(served, Served::Whole));
        assert_eq!(came, vec![7; SMALL_FILE as usize]);

        let (served, came) = send_through(64).await;
        assert!(matches!(served, Served::Ended));
        assert!(came.len() <= 64 * MAX_PIECES, "{} bytes came", came.len());
    }
}
