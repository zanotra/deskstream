//! Files in a copy: listed when they are copied, and read across only when a paste on the other
//! machine asks for one, each on a transfer stream of its own. The side reading grants the side
//! sending credit as it takes the bytes, so a slow paste holds no more than [`FILE_CREDIT`] in
//! flight.

use std::io::{self, Seek};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use bytes::{Bytes, BytesMut};
use deskstream_proto::share::{FILE_CREDIT, FileEntry, MAX_FILES, TransferCode, TransferOpening};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tracing::{debug, info};

use super::{AbortOnDrop, Allowed, TRANSFER_PRIORITY};
use crate::framing;

/// The most bytes of a file read from disk or the network at once.
pub(super) const CHUNK: usize = 256 << 10;
/// How long a paste waits for the next bytes of a file before it fails.
const READ_WAIT: Duration = Duration::from_secs(30);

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

fn code(code: TransferCode) -> quinn::VarInt {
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

/// Sends a file the other side asked for, if `source` is one this side offered, from `offset`,
/// within the credit it grants.
pub(super) async fn serve(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    source: Option<Source>,
    offset: u64,
    mut allowed: Allowed,
) {
    let Some(source) = source.filter(|source| offset <= source.size) else {
        info!("refused a file not on offer");
        let _ = send.reset(code(TransferCode::Unavailable));
        return;
    };
    let bytes = source.size - offset;
    let _ = send.set_priority(TRANSFER_PRIORITY);
    // Once either side stops sharing nothing more goes, even if it shares again.
    let served = tokio::select! {
        biased;
        () = allowed.revoked() => Served::Revoked,
        served = send_file(&mut send, &mut recv, source, offset) => served,
    };
    match served {
        Served::Whole => {
            let _ = send.finish();
            debug!(bytes, "file sent");
        }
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

async fn send_file(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    source: Source,
    offset: u64,
) -> Served {
    // Open, verify the handle and position it in one blocking task per file. Separate
    // async filesystem calls cost several round trips to the pool for every small file.
    let opened = tokio::task::spawn_blocking(move || {
        let mut file = std::fs::File::open(&source.path).ok()?;
        if !unchanged(&file.metadata().ok()?, &source) {
            return None;
        }
        if offset != 0 {
            file.seek(io::SeekFrom::Start(offset)).ok()?;
        }
        Some((file, source))
    })
    .await;
    let (file, source) = match opened {
        Ok(Some(pair)) => pair,
        Ok(None) => return Served::Changed,
        Err(error) => {
            tracing::warn!(%error, "file open task failed");
            return Served::Changed;
        }
    };
    let mut file = tokio::fs::File::from_std(file);
    let (mut position, mut credit) = (offset, 0u64);
    let mut buffer = vec![0; (source.size - offset).min(CHUNK as u64) as usize];
    while position < source.size {
        while credit == 0 {
            match framing::recv::<u32>(recv).await {
                Ok(Some(more)) => credit += u64::from(more),
                _ => return Served::Ended,
            }
        }
        let len = credit.min(buffer.len() as u64).min(source.size - position) as usize;
        if file.read_exact(&mut buffer[..len]).await.is_err() {
            return Served::Changed;
        }
        if send.write_all(&buffer[..len]).await.is_err() {
            return Served::Ended;
        }
        credit -= len as u64;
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

/// The files of a copy from the other machine, read across as a paste asks for them.
pub trait RemoteFiles: Send + Sync {
    /// The files and folders, each folder before what it holds.
    fn entries(&self) -> &[FileEntry];

    /// Starts reading the copy's file at `index` of its list, from byte `offset`. Its reads
    /// block, so read it on a thread of its own or a blocking one, never on the runtime's.
    /// Dropping it stops the transfer.
    fn open(&self, index: u32, offset: u64) -> Box<dyn io::Read + Send>;
}

/// The files of a copy received on a connection.
pub(super) struct QuicFiles {
    connection: quinn::Connection,
    /// The copy's number, as the other side sent it.
    seq: u64,
    entries: Vec<FileEntry>,
    runtime: tokio::runtime::Handle,
}

impl QuicFiles {
    pub(super) fn new(connection: quinn::Connection, seq: u64, entries: Vec<FileEntry>) -> Self {
        Self {
            connection,
            seq,
            entries,
            runtime: tokio::runtime::Handle::current(),
        }
    }
}

impl RemoteFiles for QuicFiles {
    fn entries(&self) -> &[FileEntry] {
        &self.entries
    }

    fn open(&self, index: u32, offset: u64) -> Box<dyn io::Read + Send> {
        let size = self
            .entries
            .get(index as usize)
            .map_or(0, |entry| entry.size);
        Box::new(FileReader {
            runtime: self.runtime.clone(),
            download: Download::start(&self.runtime, &self.connection, self.seq, index, offset),
            current: Bytes::new(),
            left: size.saturating_sub(offset),
            ended: false,
        })
    }
}

/// A file from the other machine, read as it arrives.
struct FileReader {
    runtime: tokio::runtime::Handle,
    download: Download,
    current: Bytes,
    /// Bytes the list says are still to come.
    left: u64,
    /// Whether the other side ended the file cleanly.
    ended: bool,
}

impl FileReader {
    /// What the other side sent next: a chunk, or None once it ended the file cleanly.
    fn next(&mut self) -> io::Result<Option<Bytes>> {
        let received = &mut self.download.received;
        // Made inside the runtime: a timer needs one, and pastes read from threads of their own.
        let next = self
            .runtime
            .block_on(async { tokio::time::timeout(READ_WAIT, received.recv()).await });
        match next {
            Ok(Some(chunk)) => chunk.map(Some),
            Ok(None) => Ok(None),
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the other machine stopped sending the file",
            )),
        }
    }
}

impl FileReader {
    /// Waits for the other side to end the file cleanly, which it does only if the file was
    /// there and did not change while it was read.
    fn end(&mut self) -> io::Result<()> {
        if !self.ended {
            if self.next()?.is_some() {
                return Err(io::Error::other("the file came longer than listed"));
            }
            self.ended = true;
        }
        Ok(())
    }
}

impl io::Read for FileReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        if self.left == 0 {
            self.end()?;
            return Ok(0);
        }
        while self.current.is_empty() {
            match self.next()? {
                Some(chunk) if chunk.len() as u64 <= self.left => self.current = chunk,
                Some(_) => return Err(io::Error::other("the file came longer than listed")),
                None => return Err(io::ErrorKind::UnexpectedEof.into()),
            }
        }
        let len = buffer.len().min(self.current.len());
        // A paste takes the file as done at its last byte, so that waits for the clean end.
        if len as u64 == self.left {
            self.end()?;
        }
        buffer[..len].copy_from_slice(&self.current.split_to(len));
        self.left -= len as u64;
        Ok(len)
    }
}

/// Dropping the reader also stops a request that is waiting for its first bytes.
pub(super) struct Download {
    pub(super) received: mpsc::Receiver<io::Result<Bytes>>,
    _fetching: AbortOnDrop,
}

impl Download {
    pub(super) fn start(
        runtime: &tokio::runtime::Handle,
        connection: &quinn::Connection,
        seq: u64,
        index: u32,
        offset: u64,
    ) -> Self {
        let (chunks, received) = mpsc::channel(4);
        let opening = TransferOpening::File { seq, index, offset };
        let fetching = runtime.spawn(fetch(connection.clone(), opening, chunks));
        Self {
            received,
            _fetching: AbortOnDrop(fetching),
        }
    }
}

/// Reads a file from the other side into `chunks`, granting credit for each chunk the reader
/// has room for. Ends `chunks` cleanly only once the file came whole.
async fn fetch(
    connection: quinn::Connection,
    opening: TransferOpening,
    chunks: mpsc::Sender<io::Result<Bytes>>,
) {
    let fetched = async {
        let (mut send, mut recv) = connection.open_bi().await.map_err(io::Error::other)?;
        let _ = send.set_priority(TRANSFER_PRIORITY);
        framing::send(&mut send, &opening)
            .await
            .map_err(io::Error::other)?;
        framing::send(&mut send, &FILE_CREDIT)
            .await
            .map_err(io::Error::other)?;
        let mut buffer = BytesMut::with_capacity(CHUNK);
        let mut bufs = [const { Bytes::new() }; framing::READ_BATCH_CHUNKS];
        loop {
            // QUIC hands over a packet's worth at a time; drain a batch per connection lock and
            // hand off full [`CHUNK`] slices so each grant covers [`CHUNK`]. The credit granted is
            // larger, so the sender can fill it.
            let ended = loop {
                match recv.read_chunks(&mut bufs).await {
                    Ok(Some(count)) => {
                        let added: usize = bufs[..count].iter().map(Bytes::len).sum();
                        buffer.reserve(CHUNK.saturating_sub(buffer.len()).max(added));
                        for chunk in &mut bufs[..count] {
                            buffer.extend_from_slice(chunk);
                            *chunk = Bytes::new();
                        }
                        if buffer.len() >= CHUNK {
                            break false;
                        }
                    }
                    Ok(None) => break true,
                    Err(error) => return Err(read_error(error)),
                }
            };
            while buffer.len() >= CHUNK || (ended && !buffer.is_empty()) {
                let take = buffer.len().min(CHUNK);
                let chunk = buffer.split_to(take).freeze();
                let len = chunk.len() as u32;
                if chunks.send(Ok(chunk)).await.is_err() {
                    let _ = recv.stop(code(TransferCode::Cancelled));
                    return Ok(());
                }
                // The sender may already have sent the rest and gone; what it does decides.
                let _ = framing::send(&mut send, &len).await;
            }
            if ended {
                return Ok(());
            }
        }
    };
    if let Err(error) = fetched.await {
        let _ = chunks.send(Err(error)).await;
    }
}

fn read_error(error: quinn::ReadError) -> io::Error {
    match error {
        quinn::ReadError::Reset(reset) if reset == code(TransferCode::Unavailable) => {
            io::Error::new(
                io::ErrorKind::NotFound,
                "the file changed or went on the other machine since it was copied",
            )
        }
        other => io::Error::other(other),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
