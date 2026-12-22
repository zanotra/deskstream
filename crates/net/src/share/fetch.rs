//! Asking the other side for files it lists, for a paste and for a delivery alike. Each file comes
//! on a transfer stream of its own, and the small files that come next in the list are asked for
//! before they are read, so many of them take a few round trips rather than one each.

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use deskstream_proto::share::{
    FILE_CREDIT, FileEntry, MAX_SMALL_FILES, MAX_TRANSFERS, SMALL_FILE, TransferCode,
    TransferOpening,
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc};
use tokio::time::Instant;

use super::files::{CHUNK, code};
use super::{AbortOnDrop, Allowed, TRANSFER_PRIORITY};
use crate::framing;

/// How long a paste waits for the next bytes of a file before it fails.
const READ_WAIT: Duration = Duration::from_secs(30);
/// How long a paste may read nothing before the files asked for ahead of it are let go.
const IDLE: Duration = Duration::from_secs(5);

/// What this side asks the other for at once, across every paste and delivery of a session.
pub(super) struct Asking {
    /// Files a reader waits for. Each may have a whole [`FILE_CREDIT`] on the way, so more of them
    /// than the connection's window has room for would hold up video.
    reading: Semaphore,
    /// Small files asked for ahead, each held until its reader is done with it.
    ahead: Arc<Semaphore>,
    /// Held while a file asked for ahead waits for a stream. An older peer allows few, so those
    /// waiting go in turn, and whatever else needs a stream competes with one of them only.
    opening: tokio::sync::Mutex<()>,
}

impl Default for Asking {
    fn default() -> Self {
        Self {
            reading: Semaphore::new(MAX_TRANSFERS as usize),
            ahead: Arc::new(Semaphore::new(MAX_SMALL_FILES as usize)),
            opening: tokio::sync::Mutex::default(),
        }
    }
}

/// The files of a copy or a delivery the other side listed.
#[derive(Clone)]
pub(super) struct Listed {
    connection: quinn::Connection,
    asking: Arc<Asking>,
    /// The number the other side gave the list.
    seq: u64,
    entries: Arc<[FileEntry]>,
    runtime: tokio::runtime::Handle,
}

impl Listed {
    /// Called on the runtime that is to fetch the files.
    pub fn new(
        connection: quinn::Connection,
        asking: Arc<Asking>,
        seq: u64,
        entries: Vec<FileEntry>,
    ) -> Self {
        Self {
            connection,
            asking,
            seq,
            entries: entries.into(),
            runtime: tokio::runtime::Handle::current(),
        }
    }

    pub fn entries(&self) -> &[FileEntry] {
        &self.entries
    }

    /// Bytes of the file at `index` from `offset` on, as listed.
    fn left(&self, index: u32, offset: u64) -> u64 {
        self.entries
            .get(index as usize)
            .map_or(0, |entry| entry.size.saturating_sub(offset))
    }

    /// The first file after `index`, or of the whole list.
    fn file_after(&self, index: Option<u32>) -> Option<u32> {
        let from = index.map_or(0, |index| index as usize + 1);
        let files = self.entries.get(from..)?;
        let skipped = files.iter().position(|entry| !entry.folder)?;
        u32::try_from(from + skipped).ok()
    }

    /// Asks for the file at `index` from `offset` on, with room held for it when it is `ahead` of
    /// its reader.
    fn ask(&self, index: u32, offset: u64, ahead: Option<OwnedSemaphorePermit>) -> Download {
        let (chunks, received) = mpsc::channel(4);
        let asked = Asked {
            connection: self.connection.clone(),
            asking: Arc::clone(&self.asking),
            opening: TransferOpening::File {
                seq: self.seq,
                index,
                offset,
            },
            left: self.left(index, offset),
            ahead: ahead.is_some(),
        };
        Download {
            received,
            _fetching: AbortOnDrop(self.runtime.spawn(asked.fetch(chunks))),
            _ahead: ahead,
        }
    }
}

/// The files of a list as something reads them in order, with the small ones that come next asked
/// for already.
pub(super) struct ReadAhead {
    files: Listed,
    /// Asked for and not read yet, in list order with nothing but folders between.
    queue: VecDeque<(u32, Download)>,
    /// The file read last.
    last: Option<u32>,
}

impl ReadAhead {
    pub fn new(files: Listed) -> Self {
        Self {
            files,
            queue: VecDeque::new(),
            last: None,
        }
    }

    /// The file at `index` from `offset` on. When it follows the one before, the small files after
    /// it that `may_ask` allows are asked for too. When it does not, those asked for are let go.
    pub fn take(
        &mut self,
        index: u32,
        offset: u64,
        may_ask: impl Fn(&FileEntry) -> bool,
    ) -> Download {
        // The same file again, or from elsewhere in it, says nothing of what comes next.
        if self.last == Some(index) {
            return self.files.ask(index, offset, None);
        }
        // A reader may pass over files, as Explorer does those whose path is too long for it.
        let queued = self.queue.iter().any(|(at, _)| *at == index);
        let follows = queued || self.files.file_after(self.last) == Some(index);
        self.last = Some(index);
        while self.queue.front().is_some_and(|(at, _)| *at != index) {
            self.queue.pop_front();
        }
        let download = self
            .queue
            .pop_front()
            .map(|(_, download)| download)
            .filter(|_| offset == 0)
            .unwrap_or_else(|| self.files.ask(index, offset, None));
        if follows {
            self.ask_ahead(index, may_ask);
        }
        download
    }

    fn ask_ahead(&mut self, index: u32, may_ask: impl Fn(&FileEntry) -> bool) {
        let mut last = self.queue.back().map_or(index, |(at, _)| *at);
        while let Some(next) = self.files.file_after(Some(last)) {
            let entry = &self.files.entries[next as usize];
            if entry.size > u64::from(SMALL_FILE) || !may_ask(entry) {
                break;
            }
            let Ok(room) = Arc::clone(&self.files.asking.ahead).try_acquire_owned() else {
                break;
            };
            self.queue
                .push_back((next, self.files.ask(next, 0, Some(room))));
            last = next;
        }
    }
}

/// The files of a copy from the other machine, read across as a paste asks for them.
pub trait RemoteFiles: Send + Sync {
    /// The files and folders, each folder before what it holds.
    fn entries(&self) -> &[FileEntry];

    /// Starts reading the copy's file at `index` of its list, from byte `offset`. Files opened in
    /// list order have the small ones among them fetched ahead. Its reads block, so read it on a
    /// thread of its own or a blocking one, never on the runtime's. Dropping it stops the
    /// transfer.
    fn open(&self, index: u32, offset: u64) -> Box<dyn io::Read + Send>;
}

/// The files of a copy received on a connection.
pub(super) struct PastedFiles {
    files: Listed,
    allowed: Allowed,
    paste: Arc<Mutex<Paste>>,
}

/// A paste of a copy's files, as far as it got.
struct Paste {
    ahead: ReadAhead,
    /// When it last read something.
    used: Instant,
    /// Lets what was asked for ahead go; running while there is any.
    letting_go: Option<AbortOnDrop>,
}

fn lock(paste: &Mutex<Paste>) -> MutexGuard<'_, Paste> {
    // Usable after a panic elsewhere: at worst it asked for less than it could.
    paste.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PastedFiles {
    /// `files` can be read until `allowed` is revoked.
    pub fn new(files: Listed, allowed: Allowed) -> Self {
        let paste = Paste {
            ahead: ReadAhead::new(files.clone()),
            used: Instant::now(),
            letting_go: None,
        };
        Self {
            files,
            allowed,
            paste: Arc::new(Mutex::new(paste)),
        }
    }
}

impl RemoteFiles for PastedFiles {
    fn entries(&self) -> &[FileEntry] {
        self.files.entries()
    }

    fn open(&self, index: u32, offset: u64) -> Box<dyn io::Read + Send> {
        let download = (!self.allowed.is_revoked()).then(|| {
            let mut paste = lock(&self.paste);
            paste.used = Instant::now();
            let download = paste.ahead.take(index, offset, |_| true);
            if !paste.ahead.queue.is_empty() && paste.letting_go.is_none() {
                let letting_go = let_go(Arc::downgrade(&self.paste), self.allowed.clone());
                paste.letting_go = Some(AbortOnDrop(self.files.runtime.spawn(letting_go)));
            }
            download
        });
        Box::new(FileReader {
            runtime: self.files.runtime.clone(),
            allowed: self.allowed.clone(),
            download,
            paste: Arc::clone(&self.paste),
            current: Bytes::new(),
            left: self.files.left(index, offset),
            ended: false,
        })
    }
}

/// Lets go of what `paste` asked for ahead once it has read nothing for [`IDLE`], as when the
/// person cancelled it, or `allowed` is revoked.
async fn let_go(paste: Weak<Mutex<Paste>>, mut allowed: Allowed) {
    loop {
        let Some(due) = paste.upgrade().map(|paste| lock(&paste).used + IDLE) else {
            return;
        };
        let revoked = tokio::select! {
            () = allowed.revoked() => true,
            () = tokio::time::sleep_until(due) => false,
        };
        let Some(paste) = paste.upgrade() else {
            return;
        };
        let mut paste = lock(&paste);
        if revoked || paste.used + IDLE <= Instant::now() {
            paste.ahead.queue.clear();
            paste.letting_go = None;
            return;
        }
    }
}

/// A file from the other machine, read as it arrives.
struct FileReader {
    runtime: tokio::runtime::Handle,
    allowed: Allowed,
    /// None when sharing had stopped before it was opened.
    download: Option<Download>,
    paste: Arc<Mutex<Paste>>,
    current: Bytes,
    /// Bytes the list says are still to come.
    left: u64,
    /// Whether the other side ended the file cleanly.
    ended: bool,
}

impl FileReader {
    /// The other side serves nothing of this copy once either side stopped sharing, even if it
    /// shares again, so neither does what came before that.
    fn check_shared(&self) -> io::Result<()> {
        if self.allowed.is_revoked() {
            return Err(unshared());
        }
        Ok(())
    }

    /// What the other side sent next: a chunk, or None once it ended the file cleanly.
    fn next(&mut self) -> io::Result<Option<Bytes>> {
        let Some(download) = &mut self.download else {
            return Err(unshared());
        };
        // Made inside the runtime: a timer needs one, and pastes read from threads of their own.
        let next = self
            .runtime
            .block_on(async { tokio::time::timeout(READ_WAIT, download.received.recv()).await });
        lock(&self.paste).used = Instant::now();
        // It may have stopped meanwhile.
        self.check_shared()?;
        match next {
            Ok(Some(chunk)) => chunk.map(Some),
            Ok(None) => Ok(None),
            Err(_) => Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "the other machine stopped sending the file",
            )),
        }
    }

    /// Waits for the other side to end the file cleanly, which it does only if the file was
    /// there and did not change while it was read.
    fn end(&mut self) -> io::Result<()> {
        if !self.ended {
            if self.next()?.is_some() {
                return Err(longer());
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
        self.check_shared()?;
        if self.left == 0 {
            self.end()?;
            return Ok(0);
        }
        while self.current.is_empty() {
            match self.next()? {
                Some(chunk) => self.current = chunk,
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

/// A file on its way. Dropping it stops the request, even one still waiting for its first bytes.
pub(super) struct Download {
    /// Never more bytes than listed. Ends without an error once the file came whole.
    pub received: mpsc::Receiver<io::Result<Bytes>>,
    _fetching: AbortOnDrop,
    /// Its room among the files asked for ahead, if it was.
    _ahead: Option<OwnedSemaphorePermit>,
}

impl Download {
    /// The whole file, for a small one.
    pub async fn whole(&mut self) -> io::Result<Bytes> {
        let Some(first) = self.received.recv().await.transpose()? else {
            return Ok(Bytes::new());
        };
        // One chunk holds a small file; what follows is only how it ended.
        match self.received.recv().await.transpose()? {
            None => Ok(first),
            Some(_) => Err(longer()),
        }
    }
}

fn unshared() -> io::Error {
    io::Error::other("sharing stopped since the file was copied")
}

fn longer() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "the file came longer than listed",
    )
}

/// A file being asked for.
struct Asked {
    connection: quinn::Connection,
    asking: Arc<Asking>,
    opening: TransferOpening,
    /// Bytes the list says it has.
    left: u64,
    /// Whether it is asked for before its reader needs it.
    ahead: bool,
}

impl Asked {
    /// Reads the file into `chunks`, granting credit for each chunk the reader has room for. Ends
    /// `chunks` cleanly only once the file came whole.
    async fn fetch(self, chunks: mpsc::Sender<io::Result<Bytes>>) {
        if let Err(error) = self.read(&chunks).await {
            // A reader that has gone needs no error.
            let _ = chunks.send(Err(error)).await;
        }
    }

    async fn read(mut self, chunks: &mpsc::Sender<io::Result<Bytes>>) -> io::Result<()> {
        let (_reading, streams) = if self.ahead {
            let _turn = self.asking.opening.lock().await;
            (None, self.connection.open_bi().await)
        } else {
            let reading = self.asking.reading.acquire().await;
            let reading = reading.map_err(io::Error::other)?;
            (Some(reading), self.connection.open_bi().await)
        };
        let (mut send, mut recv) = streams.map_err(io::Error::other)?;
        // Only fails on a stream already closed, which the writes below report.
        let _ = send.set_priority(TRANSFER_PRIORITY);
        framing::send(&mut send, &self.opening)
            .await
            .map_err(io::Error::other)?;
        // Never more than the file has left, so the credit out bounds what can be on the way.
        let first = self.left.min(FILE_CREDIT.into()) as u32;
        let mut ungranted = self.left - u64::from(first);
        if first > 0 {
            framing::send(&mut send, &first)
                .await
                .map_err(io::Error::other)?;
        }
        let mut buffer = BytesMut::with_capacity(self.left.min(CHUNK as u64) as usize);
        let mut bufs = [const { Bytes::new() }; framing::READ_BATCH_CHUNKS];
        loop {
            // QUIC hands over a packet's worth at a time; drain a batch per connection lock and
            // hand off full [`CHUNK`] slices so each grant covers [`CHUNK`]. The credit granted is
            // larger, so the sender can fill it.
            let ended = loop {
                let Some(count) = recv.read_chunks(&mut bufs).await.map_err(read_error)? else {
                    break true;
                };
                let added: usize = bufs[..count].iter().map(Bytes::len).sum();
                if (buffer.len() + added) as u64 > self.left {
                    return Err(longer());
                }
                let chunk = self.left.min(CHUNK as u64) as usize;
                buffer.reserve(chunk.saturating_sub(buffer.len()).max(added));
                for chunk in &mut bufs[..count] {
                    buffer.extend_from_slice(chunk);
                    *chunk = Bytes::new();
                }
                if buffer.len() >= CHUNK {
                    break false;
                }
            };
            while buffer.len() >= CHUNK || (ended && !buffer.is_empty()) {
                let chunk = buffer.split_to(buffer.len().min(CHUNK)).freeze();
                let len = chunk.len() as u64;
                self.left -= len;
                if chunks.send(Ok(chunk)).await.is_err() {
                    // The reader went; dropping the stream stops the other side.
                    return Ok(());
                }
                let grant = ungranted.min(len);
                if grant > 0 {
                    ungranted -= grant;
                    // The sender may already have gone; what it sent decides.
                    let _ = framing::send(&mut send, &(grant as u32)).await;
                }
            }
            if ended {
                return if self.left == 0 {
                    Ok(())
                } else {
                    Err(io::ErrorKind::UnexpectedEof.into())
                };
            }
        }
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
