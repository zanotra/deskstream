//! Host and client over real QUIC on loopback, with a fake platform standing in for capture,
//! encoding and input injection.

// Helpers here unwrap too: a panic in a test is its failure report.
#![allow(clippy::unwrap_used)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use bytes::Bytes;
use deskstream_net::CursorSink;
use deskstream_net::client::{self, SessionOptions};
use deskstream_net::host::{
    Host, HostPlatform, PlatformSession, PlatformStream, SessionRequest, View,
};
use deskstream_net::identity::{Fingerprint, Identity};
use deskstream_net::presence::{PresenceEndpoint, PresenceWatch};
use deskstream_net::store::{KnownHost, PairedClients};
use deskstream_net::transport::SessionEndpoint;
use deskstream_net::{
    AudioSink, Clipboard, ClipboardChanges, Copied, EncodedAudio, EncodedFrame, FilesOutcome,
    FrameSink, Frames, LocalClipboard, MicrophonePacket, NetError, ReceivedFiles, RemoteFiles,
    SoundPacket, Tokens, VideoFrame, pair, transport,
};
use deskstream_proto::CloseCode;
use deskstream_proto::audio::{ClientAudio, HostAudio};
use deskstream_proto::control::{
    Codec, CursorImage, Display, DisplayBounds, DisplayId, Fit, MAX_MADE_DISPLAYS, Machine, Os,
    PairRefusal, SessionRequests, Slot, StreamInfo, Streaming, Target, VideoFormat, VirtualMode,
};
use deskstream_proto::input::{InputEvent, MouseButton};
use deskstream_proto::share::{
    ClipboardItem, DeliveryRefusal, DeliveryReply, FILE_CREDIT, FileEntry, MAX_CLIPBOARD_BYTES,
    MAX_SMALL_FILES, MAX_TRANSFER_STREAMS, MAX_TRANSFERS, SMALL_FILE, SMALL_FILES_BYTES, Sharing,
    TransferCode, TransferOpening,
};
use deskstream_proto::video::first_frame;
use tokio::sync::mpsc;

const WAIT: Duration = Duration::from_secs(5);
/// Copies of several MiB take up to 7 s in a debug build on a busy runner.
const BULK_WAIT: Duration = Duration::from_secs(30);

/// Lets a test hold a platform change just before it returns.
struct Change {
    info: StreamInfo,
    finish: std::sync::mpsc::Sender<()>,
}

struct FakePlatform {
    inputs: Arc<Mutex<Vec<InputEvent>>>,
    requests: Mutex<Vec<SessionRequest>>,
    refuse: Option<String>,
    /// What the platform could do with sound, before the client's request narrows it.
    audio: HostAudio,
    sounds: Mutex<Vec<AudioSink>>,
    microphone: Arc<Mutex<Vec<MicrophonePacket>>>,
    /// What it can encode; every format when None.
    encodes: Option<Vec<VideoFormat>>,
    /// Starts this format whatever was asked, like a platform with a bug.
    starts: Option<VideoFormat>,
    /// How many bytes a keyframe takes in a format at a bitrate divisor; 8 like every other
    /// frame when None.
    keyframe_bytes: Option<fn(VideoFormat, u32) -> usize>,
    /// Every restart asked for, in order, and the fit each asked for.
    restarts: Arc<Mutex<Vec<(VideoFormat, u32)>>>,
    changes: Option<mpsc::UnboundedSender<Change>>,
    refuse_restart: bool,
    /// Takes a new frame rate in the encoder it runs, without a new stream or a keyframe.
    changes_rate_in_place: bool,
    fits: Arc<Mutex<Vec<Fit>>>,
    /// Sessions running now, and whether a session ever started while another still ran.
    running: Arc<AtomicUsize>,
    overlapped: AtomicBool,
    /// Every stream's sink and what it was asked to show, in the order they opened.
    sinks: Arc<Mutex<Vec<FrameSink>>>,
    views: Arc<Mutex<Vec<(Slot, View)>>>,
    /// What each stream's encoder aims for, below the most a stream may take.
    bitrate: u32,
    cursors: Mutex<Vec<CursorSink>>,
    clipboard: FakeClipboard,
    /// Every input with the display it landed on.
    placed: Arc<Mutex<Vec<(DisplayId, InputEvent)>>>,
    /// A display it lists but cannot capture, like one that went away a moment ago.
    unshowable: Option<DisplayId>,
    /// Every display a client removed, in order.
    removed: Arc<Mutex<Vec<DisplayId>>>,
    /// Times the host locked the screen.
    locks: AtomicUsize,
    /// Whether it can make displays, and every one it made.
    makes_displays: bool,
    made: Arc<Mutex<Vec<VirtualMode>>>,
    makes: Makes,
    /// Where it keeps files a client sends.
    received: Option<ReceivedFiles>,
    /// Streams take this long to stop, as a capture waiting on the OS may.
    stopping: Duration,
    /// Streams take this long to open.
    opening: Duration,
    /// Streams opened and not dropped yet, across sessions.
    live: Arc<AtomicUsize>,
    captures: Captures,
    devices: Arc<Devices>,
}

/// The graphics device its streams share, as the Windows host's do.
#[derive(Default)]
struct Devices {
    last: Mutex<Weak<()>>,
    made: AtomicUsize,
    /// Times a session was handed one.
    handed_over: AtomicUsize,
}

impl Devices {
    fn open(&self) -> Arc<()> {
        let mut last = self.last.lock().unwrap();
        last.upgrade().unwrap_or_else(|| {
            self.made.fetch_add(1, Ordering::AcqRel);
            let device = Arc::new(());
            *last = Arc::downgrade(&device);
            device
        })
    }

    fn made(&self) -> usize {
        self.made.load(Ordering::Acquire)
    }

    fn handed_over(&self) -> usize {
        self.handed_over.load(Ordering::Acquire)
    }

    /// How many hold the device: each open stream, and a session taking over.
    fn holders(&self) -> usize {
        self.last.lock().unwrap().strong_count()
    }
}

/// How displays are made for a hello, and what became of them. They are numbered from [`MADE`] up,
/// in the order asked for, whether made or not.
#[derive(Clone, Default)]
struct Makes {
    /// Whether each can be made, in turn, once the test says so; at once and always when None.
    answers: Arc<Mutex<Option<std::sync::mpsc::Receiver<bool>>>>,
    /// Every shape asked for, as its making starts.
    begun: Arc<Mutex<Vec<VirtualMode>>>,
    /// Displays of sessions running and ended that are there now.
    there: Arc<Mutex<Vec<DisplayId>>>,
    now: Arc<AtomicUsize>,
    /// How many were started on before any capture gave a picture.
    before_picture: Arc<AtomicUsize>,
}

impl Makes {
    /// Displays wait for the answer sent to what this returns.
    fn answered() -> (Self, std::sync::mpsc::Sender<bool>) {
        let (answer, answers) = std::sync::mpsc::channel();
        let makes = Self {
            answers: Arc::new(Mutex::new(Some(answers))),
            ..Self::default()
        };
        (makes, answer)
    }

    fn begun(&self) -> usize {
        self.begun.lock().unwrap().len()
    }

    async fn begins(&self, count: usize) {
        eventually("the host starts on a display", || self.begun() == count).await;
    }

    fn there(&self) -> Vec<DisplayId> {
        self.there.lock().unwrap().clone()
    }
}

/// How streams capture, and what became of it.
#[derive(Clone, Default)]
struct Captures {
    /// The displays never change, so a capture gives the one picture it starts with.
    still: bool,
    /// A capture gives no picture at all.
    blank: bool,
    /// How long a capture takes to give its first picture, and how many pictures all gave.
    first_after: Duration,
    pictures: Arc<AtomicUsize>,
    /// Every pause and resume, in order.
    pauses: Arc<Mutex<Vec<(Slot, bool)>>>,
    /// Captures started so far, and running now.
    started: Arc<AtomicU64>,
    /// Keyframes asked of them.
    asked: Arc<AtomicUsize>,
    running: Arc<AtomicUsize>,
    /// A display that went away while nothing captured it.
    unplugged: Arc<Mutex<Option<DisplayId>>>,
}

impl Captures {
    fn started(&self) -> u64 {
        self.started.load(Ordering::Acquire)
    }

    fn running(&self) -> usize {
        self.running.load(Ordering::Acquire)
    }

    /// Waits until pauses have left `count` captures running.
    async fn left(&self, count: usize) {
        eventually("the capture stops", || self.running() == count).await;
    }
}

/// The main display, and a second one left of it, which the host lists first.
const MAIN: DisplayId = DisplayId(1);
const LEFT: DisplayId = DisplayId(7);
/// The display the fake makes for a session; it never lists it.
const MADE: DisplayId = DisplayId(100);

fn fake_displays() -> Vec<Display> {
    let display = |id, name: &str, x, main| Display {
        id,
        name: name.into(),
        bounds: DisplayBounds {
            x,
            y: 0,
            width: 2560,
            height: 1440,
        },
        pixels: (5120, 2880),
        refresh_hz: 60,
        main,
        for_session: false,
        yours: false,
    };
    vec![
        display(MAIN, "Built-in", 0, true),
        display(LEFT, "Left", -2560, false),
    ]
}

/// A machine's clipboard in memory.
#[derive(Clone, Default)]
struct FakeClipboard(Arc<Board>);

#[derive(Default)]
struct Board {
    content: Mutex<Option<ClipboardItem>>,
    /// Where the handle opened last reports copies, with that handle's number.
    watcher: Mutex<Option<(usize, ClipboardChanges)>>,
    /// Handles ever opened.
    opened: AtomicUsize,
    /// Every item the other machine put here, in order.
    written: Mutex<Vec<ClipboardItem>>,
    /// What reads the files of the item written last, if it listed some.
    files: Mutex<Option<Arc<dyn RemoteFiles>>>,
    /// Handles open now.
    open: AtomicUsize,
    /// Reports what is written to it as a copy, as a clipboard manager that copies it again
    /// would.
    echoes: AtomicBool,
    /// Takes a while to open, as a real one may.
    slow: AtomicBool,
    /// Cannot be opened, as when the platform refuses access.
    broken: AtomicBool,
    marking_fails: AtomicBool,
    /// Held by a test to keep a file from being marked, and how many got that far.
    marking: Mutex<()>,
    marking_begun: AtomicUsize,
    /// Files the other machine delivered, as marked, and each delivery as put on the clipboard.
    marked: Mutex<Vec<std::path::PathBuf>>,
    written_files: Mutex<Vec<Vec<std::path::PathBuf>>>,
    /// Its disk has no room.
    full: AtomicBool,
}

impl FakeClipboard {
    fn echoing() -> Self {
        let clipboard = Self::default();
        clipboard.0.echoes.store(true, Ordering::Release);
        clipboard
    }

    /// The user copies `text`.
    fn copy(&self, text: &str) {
        self.copy_item(text_item(text));
    }

    fn copy_item(&self, item: ClipboardItem) {
        *self.0.content.lock().unwrap() = Some(item.clone());
        if let Some((_, watcher)) = &*self.0.watcher.lock().unwrap() {
            watcher.copied(Copied::Item(item));
        }
    }

    /// The user copies files and folders.
    fn copy_files(&self, paths: &[&std::path::Path]) {
        if let Some((_, watcher)) = &*self.0.watcher.lock().unwrap() {
            watcher.copied(Copied::Files {
                paths: paths.iter().map(|path| path.to_path_buf()).collect(),
                text: Some("names".to_owned()),
            });
        }
    }

    /// What reads the files of the item written last.
    fn remote_files(&self) -> Option<Arc<dyn RemoteFiles>> {
        self.0.files.lock().unwrap().clone()
    }

    /// The user copies something larger than a copy may be, as the platform reports it.
    fn copy_too_large(&self) {
        if let Some((_, watcher)) = &*self.0.watcher.lock().unwrap() {
            watcher.copied(Copied::TooLarge);
        }
    }

    fn written_items(&self) -> Vec<ClipboardItem> {
        self.0.written.lock().unwrap().clone()
    }

    fn written(&self) -> Vec<Option<String>> {
        let written = self.0.written.lock().unwrap();
        written.iter().map(|item| item.text.clone()).collect()
    }

    fn is_open(&self) -> bool {
        self.0.open.load(Ordering::Acquire) > 0
    }

    fn as_dyn(&self) -> Arc<dyn Clipboard> {
        Arc::new(self.clone())
    }
}

fn text_item(text: &str) -> ClipboardItem {
    ClipboardItem {
        text: Some(text.to_owned()),
        html: Some(format!("<p>{text}</p>")),
        rtf: None,
        png: None,
        files: None,
    }
}

impl Clipboard for FakeClipboard {
    fn open(&self, changes: ClipboardChanges) -> Result<Box<dyn LocalClipboard>, String> {
        if self.0.slow.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(300));
        }
        if self.0.broken.load(Ordering::Acquire) {
            return Err("broken for the test".to_owned());
        }
        let number = self.0.opened.fetch_add(1, Ordering::AcqRel);
        *self.0.watcher.lock().unwrap() = Some((number, changes));
        self.0.open.fetch_add(1, Ordering::AcqRel);
        Ok(Box::new(FakeLocal(Arc::clone(&self.0), number)))
    }

    fn mark_received(&self, path: &std::path::Path) -> std::io::Result<()> {
        self.0.marking_begun.fetch_add(1, Ordering::AcqRel);
        let _turn = self.0.marking.lock().unwrap();
        if self.0.marking_fails.load(Ordering::Acquire) {
            return Err(std::io::Error::other("cannot mark the file"));
        }
        self.0.marked.lock().unwrap().push(path.to_path_buf());
        Ok(())
    }

    fn free_space(&self, _folder: &std::path::Path) -> std::io::Result<u64> {
        Ok(if self.0.full.load(Ordering::Acquire) {
            1 << 20
        } else {
            1 << 50
        })
    }
}

/// A handle, and its number among those opened.
struct FakeLocal(Arc<Board>, usize);

impl LocalClipboard for FakeLocal {
    fn read(&self) -> Option<Copied> {
        self.0.content.lock().unwrap().clone().map(Copied::Item)
    }

    fn write(
        &self,
        item: &ClipboardItem,
        files: Option<Arc<dyn RemoteFiles>>,
    ) -> Result<(), String> {
        assert_eq!(item.files, None, "the list comes with the files");
        *self.0.files.lock().unwrap() = files;
        *self.0.content.lock().unwrap() = Some(item.clone());
        self.0.written.lock().unwrap().push(item.clone());
        if self.0.echoes.load(Ordering::Acquire)
            && let Some((_, watcher)) = &*self.0.watcher.lock().unwrap()
        {
            watcher.copied(Copied::Item(item.clone()));
        }
        Ok(())
    }

    fn write_files(&self, paths: &[std::path::PathBuf]) -> Result<(), String> {
        self.0.written_files.lock().unwrap().push(paths.to_vec());
        Ok(())
    }
}

impl Drop for FakeLocal {
    fn drop(&mut self) {
        // A session drops a handle it closed after it may have opened the next one.
        let mut watcher = self.0.watcher.lock().unwrap();
        if watcher
            .as_ref()
            .is_some_and(|(number, _)| *number == self.1)
        {
            *watcher = None;
        }
        self.0.open.fetch_sub(1, Ordering::AcqRel);
    }
}

impl Default for FakePlatform {
    fn default() -> Self {
        Self {
            inputs: Arc::default(),
            requests: Mutex::default(),
            refuse: None,
            audio: HostAudio {
                sound: true,
                microphone: true,
            },
            sounds: Mutex::default(),
            microphone: Arc::default(),
            encodes: None,
            starts: None,
            keyframe_bytes: None,
            restarts: Arc::default(),
            changes: None,
            refuse_restart: false,
            changes_rate_in_place: false,
            fits: Arc::default(),
            running: Arc::default(),
            overlapped: AtomicBool::default(),
            sinks: Arc::default(),
            views: Arc::default(),
            bitrate: 20_000_000,
            cursors: Mutex::default(),
            clipboard: FakeClipboard::default(),
            placed: Arc::default(),
            unshowable: None,
            removed: Arc::default(),
            locks: AtomicUsize::default(),
            makes_displays: true,
            made: Arc::default(),
            makes: Makes::default(),
            received: None,
            stopping: Duration::ZERO,
            opening: Duration::ZERO,
            live: Arc::default(),
            captures: Captures::default(),
            devices: Arc::default(),
        }
    }
}

const FAKE_SIZE: (u32, u32) = (640, 360);
/// The display a restarted stream is sized from: what the fit allows of 1920x1080 at 120 Hz.
const FAKE_DISPLAY: (u32, u32, u32) = (1920, 1080, 120);

/// Stands in for an encoder fed by a capture: a thread pushing numbered frames until stopped.
struct FakeEncoder {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl FakeEncoder {
    fn start(
        sink: FrameSink,
        format: VideoFormat,
        divisor: u32,
        keyframe_bytes: Option<fn(VideoFormat, u32) -> usize>,
        captures: Captures,
    ) -> Self {
        sink.begin_stream(FAKE_SIZE.0, FAKE_SIZE.1);
        captures.running.fetch_add(1, Ordering::AcqRel);
        let capture = captures.started.fetch_add(1, Ordering::AcqRel) + 1;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut index = 0u64;
            std::thread::sleep(captures.first_after);
            while !stopped.load(Ordering::Acquire) && !sink.is_closed() {
                let keyframe = sink.take_keyframe_request();
                captures
                    .asked
                    .fetch_add(usize::from(keyframe), Ordering::AcqRel);
                if captures.blank || captures.still && index > 0 {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                // Says which capture it is from, too.
                let mut data = (capture << 32 | index).to_le_bytes().to_vec();
                if keyframe && let Some(bytes) = keyframe_bytes {
                    data.resize(bytes(format, divisor), 0);
                }
                captures.pictures.fetch_add(1, Ordering::AcqRel);
                sink.push(EncodedFrame {
                    codec: format.codec(),
                    data: Bytes::from(data),
                    keyframe,
                    encode_us: 1_000,
                    encoded_at: std::time::Instant::now(),
                });
                index += 1;
                std::thread::sleep(Duration::from_millis(5));
            }
            captures.running.fetch_sub(1, Ordering::AcqRel);
        });
        Self { stop, thread }
    }

    /// Stops it once every frame it made is in the sink.
    fn finish(self) {
        self.stop.store(true, Ordering::Release);
        self.thread.join().unwrap();
    }
}

struct FakeSession {
    opening: Duration,
    live: Arc<AtomicUsize>,
    stopping: Duration,
    formats: Vec<VideoFormat>,
    starts: Option<VideoFormat>,
    bitrate: u32,
    keyframe_bytes: Option<fn(VideoFormat, u32) -> usize>,
    restarts: Arc<Mutex<Vec<(VideoFormat, u32)>>>,
    changes: Option<mpsc::UnboundedSender<Change>>,
    refuse_restart: bool,
    changes_rate_in_place: bool,
    fits: Arc<Mutex<Vec<Fit>>>,
    audio: HostAudio,
    inputs: Arc<Mutex<Vec<InputEvent>>>,
    placed: Arc<Mutex<Vec<(DisplayId, InputEvent)>>>,
    unshowable: Option<DisplayId>,
    removed: Arc<Mutex<Vec<DisplayId>>>,
    made: Arc<Mutex<Vec<VirtualMode>>>,
    makes: Makes,
    /// The displays made for this session, and how many shapes it was asked for.
    given: Mutex<Vec<DisplayId>>,
    asked: AtomicUsize,
    microphone: Arc<Mutex<Vec<MicrophonePacket>>>,
    running: Arc<AtomicUsize>,
    views: Arc<Mutex<Vec<(Slot, View)>>>,
    sinks: Arc<Mutex<Vec<FrameSink>>>,
    /// The display each open stream shows.
    shown: Arc<Mutex<HashMap<Slot, DisplayId>>>,
    captures: Captures,
    devices: Arc<Devices>,
}

impl PlatformSession for FakeSession {
    fn audio(&self) -> HostAudio {
        self.audio
    }

    fn input(&self, slot: Slot, event: InputEvent) {
        if let Some(display) = self.shown.lock().unwrap().get(&slot) {
            self.placed.lock().unwrap().push((*display, event));
        }
        self.inputs.lock().unwrap().push(event);
    }

    fn microphone(&self, packet: MicrophonePacket) {
        self.microphone.lock().unwrap().push(packet);
    }

    fn make(&self, mode: VirtualMode, _: &[VirtualMode]) -> Result<DisplayId, String> {
        let makes = &self.makes;
        assert_eq!(makes.now.fetch_add(1, Ordering::AcqRel), 0, "one at a time");
        if self.captures.pictures.load(Ordering::Acquire) == 0 {
            makes.before_picture.fetch_add(1, Ordering::AcqRel);
        }
        makes.begun.lock().unwrap().push(mode);
        let id = DisplayId(MADE.0 + self.asked.fetch_add(1, Ordering::AcqRel) as u32);
        let can = match &*makes.answers.lock().unwrap() {
            Some(answers) => answers.recv_timeout(WAIT).unwrap(),
            None => true,
        };
        if can {
            self.made.lock().unwrap().push(mode);
            self.given.lock().unwrap().push(id);
            makes.there.lock().unwrap().push(id);
        }
        makes.now.fetch_sub(1, Ordering::AcqRel);
        can.then_some(id)
            .ok_or_else(|| "it could not be placed".to_owned())
    }

    fn yours(&self, id: DisplayId) -> bool {
        self.given.lock().unwrap().contains(&id)
    }

    fn remove(&self, id: DisplayId) -> Result<(), String> {
        self.removed.lock().unwrap().push(id);
        Ok(())
    }

    fn open(
        &self,
        slot: Slot,
        view: &View,
        sink: FrameSink,
    ) -> Result<Box<dyn PlatformStream>, String> {
        std::thread::sleep(self.opening);
        self.views.lock().unwrap().push((slot, *view));
        self.sinks.lock().unwrap().push(sink.clone());
        let device = self.devices.open();
        let display = view.target.map_or(MAIN, |target| shown(target, &self.made));
        if self.unshowable == Some(display) {
            return Err("the display went away".into());
        }
        let format = self.starts.unwrap_or(self.formats[0]);
        let encoder = FakeEncoder::start(
            sink.clone(),
            format,
            1,
            self.keyframe_bytes,
            self.captures.clone(),
        );
        let info = StreamInfo {
            format,
            width: FAKE_SIZE.0,
            height: FAKE_SIZE.1,
            fps: 60,
            display,
            bitrate: view
                .max_bitrate
                .map_or(self.bitrate, |most| self.bitrate.min(most)),
        };
        let before = self.shown.lock().unwrap().insert(slot, display);
        assert!(
            before.is_none(),
            "stream {slot} opened while its last was stopping"
        );
        self.live.fetch_add(1, Ordering::AcqRel);
        Ok(Box::new(FakeStream {
            live: Arc::clone(&self.live),
            stopping: self.stopping,
            slot,
            stream: Mutex::new((info, Some(encoder))),
            sink,
            keyframe_bytes: self.keyframe_bytes,
            restarts: Arc::clone(&self.restarts),
            changes: self.changes.clone(),
            refuse_restart: self.refuse_restart,
            changes_rate_in_place: self.changes_rate_in_place,
            fits: Arc::clone(&self.fits),
            unshowable: self.unshowable,
            made: Arc::clone(&self.made),
            divisor: Mutex::new(1),
            shown: Arc::clone(&self.shown),
            captures: self.captures.clone(),
            paused: AtomicBool::new(false),
            _device: device,
        }))
    }
}

impl Drop for FakeSession {
    fn drop(&mut self) {
        assert!(
            self.shown.lock().unwrap().is_empty(),
            "every stream stops before the session"
        );
        assert_eq!(
            self.makes.now.load(Ordering::Acquire),
            0,
            "the host waits for the display being made"
        );
        let given = self.given.lock().unwrap();
        self.makes
            .there
            .lock()
            .unwrap()
            .retain(|id| !given.contains(id));
        // A real capture takes a while to stop; this makes a session that starts too early
        // overlap with it.
        std::thread::sleep(Duration::from_millis(100));
        self.inputs.lock().unwrap().push(InputEvent::ReleaseAll);
        self.running.fetch_sub(1, Ordering::AcqRel);
    }
}

struct FakeStream {
    live: Arc<AtomicUsize>,
    stopping: Duration,
    slot: Slot,
    stream: Mutex<(StreamInfo, Option<FakeEncoder>)>,
    sink: FrameSink,
    keyframe_bytes: Option<fn(VideoFormat, u32) -> usize>,
    restarts: Arc<Mutex<Vec<(VideoFormat, u32)>>>,
    changes: Option<mpsc::UnboundedSender<Change>>,
    refuse_restart: bool,
    changes_rate_in_place: bool,
    fits: Arc<Mutex<Vec<Fit>>>,
    unshowable: Option<DisplayId>,
    made: Arc<Mutex<Vec<VirtualMode>>>,
    divisor: Mutex<u32>,
    shown: Arc<Mutex<HashMap<Slot, DisplayId>>>,
    captures: Captures,
    paused: AtomicBool,
    _device: Arc<()>,
}

impl FakeStream {
    /// Captures as `info` says, unless paused.
    fn capture(&self, info: &StreamInfo, divisor: u32) -> Option<FakeEncoder> {
        if self.paused.load(Ordering::Acquire) {
            self.sink.begin_stream(FAKE_SIZE.0, FAKE_SIZE.1);
            return None;
        }
        Some(FakeEncoder::start(
            self.sink.clone(),
            info.format,
            divisor,
            self.keyframe_bytes,
            self.captures.clone(),
        ))
    }

    fn finish_change(&self, info: StreamInfo) -> StreamInfo {
        if let Some(changes) = &self.changes {
            let (finish, wait) = std::sync::mpsc::channel();
            changes.send(Change { info, finish }).unwrap();
            wait.recv_timeout(WAIT).unwrap();
        }
        info
    }
}

impl PlatformStream for FakeStream {
    fn info(&self) -> StreamInfo {
        self.stream.lock().unwrap().0
    }

    fn restart(
        &self,
        format: VideoFormat,
        fit: Fit,
        bitrate_divisor: u32,
    ) -> Result<StreamInfo, String> {
        self.restarts
            .lock()
            .unwrap()
            .push((format, bitrate_divisor));
        self.fits.lock().unwrap().push(fit);
        if self.refuse_restart {
            self.finish_change(self.info());
            return Err("the encoder could not restart".into());
        }
        let mut stream = self.stream.lock().unwrap();
        let was = stream.0;
        stream.0.format = format;
        stream.0.width = fit.max_width.min(FAKE_DISPLAY.0);
        stream.0.height = fit.max_height.min(FAKE_DISPLAY.1);
        stream.0.fps = fit.max_fps.min(FAKE_DISPLAY.2);
        let only_rate = StreamInfo {
            fps: stream.0.fps,
            ..was
        } == stream.0
            && *self.divisor.lock().unwrap() == bitrate_divisor;
        if self.changes_rate_in_place && only_rate {
            let info = stream.0;
            drop(stream);
            return Ok(self.finish_change(info));
        }
        if let Some(encoder) = stream.1.take() {
            encoder.finish();
        }
        *self.divisor.lock().unwrap() = bitrate_divisor;
        stream.1 = self.capture(&stream.0, bitrate_divisor);
        let info = stream.0;
        drop(stream);
        Ok(self.finish_change(info))
    }

    fn show(&self, target: Target) -> Result<StreamInfo, String> {
        let display = shown(target, &self.made);
        if self.unshowable == Some(display) {
            return Err("the display went away".into());
        }
        let mut stream = self.stream.lock().unwrap();
        if let Some(encoder) = stream.1.take() {
            encoder.finish();
        }
        stream.0.display = display;
        self.shown.lock().unwrap().insert(self.slot, display);
        let divisor = *self.divisor.lock().unwrap();
        stream.1 = self.capture(&stream.0, divisor);
        let info = stream.0;
        drop(stream);
        Ok(self.finish_change(info))
    }

    fn set_paused(&self, paused: bool) {
        self.captures
            .pauses
            .lock()
            .unwrap()
            .push((self.slot, paused));
        self.paused.store(paused, Ordering::Release);
        let mut stream = self.stream.lock().unwrap();
        if paused {
            if let Some(encoder) = stream.1.take() {
                encoder.finish();
            }
        } else if *self.captures.unplugged.lock().unwrap() == Some(stream.0.display) {
            self.sink.display_gone(stream.0.display);
        } else {
            let divisor = *self.divisor.lock().unwrap();
            stream.1 = self.capture(&stream.0, divisor);
        }
    }
}

impl Drop for FakeStream {
    fn drop(&mut self) {
        self.live.fetch_sub(1, Ordering::AcqRel);
        if let Some(encoder) = self.stream.get_mut().unwrap().1.take() {
            encoder.stop.store(true, Ordering::Release);
        }
        std::thread::sleep(self.stopping);
        self.shown.lock().unwrap().remove(&self.slot);
    }
}

/// The display `target` names, making it first when it is one to make.
fn shown(target: Target, made: &Mutex<Vec<VirtualMode>>) -> DisplayId {
    match target {
        Target::Display(display) => display,
        Target::Virtual(mode) => {
            made.lock().unwrap().push(mode);
            MADE
        }
    }
}

impl HostPlatform for FakePlatform {
    fn formats(&self) -> Vec<VideoFormat> {
        self.encodes.clone().unwrap_or(VideoFormat::ALL.to_vec())
    }

    fn lock_screen(&self) -> Result<(), String> {
        // A session's capture has stopped by the time the host locks.
        assert_eq!(self.running.load(Ordering::Acquire), 0);
        self.locks.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn makes_displays(&self) -> bool {
        self.makes_displays
    }

    fn start_session(
        &self,
        request: &SessionRequest,
        cursor: CursorSink,
        sound: AudioSink,
    ) -> Result<Box<dyn PlatformSession>, String> {
        self.requests.lock().unwrap().push(request.clone());
        self.cursors.lock().unwrap().push(cursor);
        self.sounds.lock().unwrap().push(sound);
        if let Some(reason) = &self.refuse {
            return Err(reason.clone());
        }
        if self.running.fetch_add(1, Ordering::AcqRel) != 0 {
            self.overlapped.store(true, Ordering::Release);
        }
        Ok(Box::new(FakeSession {
            opening: self.opening,
            live: Arc::clone(&self.live),
            stopping: self.stopping,
            formats: request.formats.clone(),
            starts: self.starts,
            bitrate: self.bitrate,
            keyframe_bytes: self.keyframe_bytes,
            restarts: Arc::clone(&self.restarts),
            changes: self.changes.clone(),
            refuse_restart: self.refuse_restart,
            changes_rate_in_place: self.changes_rate_in_place,
            fits: Arc::clone(&self.fits),
            // Claims everything it can, as a careless platform might; the host narrows it.
            audio: self.audio,
            inputs: Arc::clone(&self.inputs),
            placed: Arc::clone(&self.placed),
            unshowable: self.unshowable,
            removed: Arc::clone(&self.removed),
            made: Arc::clone(&self.made),
            makes: self.makes.clone(),
            given: Mutex::default(),
            asked: AtomicUsize::default(),
            microphone: Arc::clone(&self.microphone),
            running: Arc::clone(&self.running),
            views: Arc::clone(&self.views),
            sinks: Arc::clone(&self.sinks),
            shown: Arc::default(),
            captures: self.captures.clone(),
            devices: Arc::clone(&self.devices),
        }))
    }

    fn clipboard(&self) -> Option<Arc<dyn Clipboard>> {
        Some(self.clipboard.as_dyn())
    }

    fn received_files(&self) -> Option<ReceivedFiles> {
        self.received.clone()
    }

    fn hand_over(&self) -> Option<Box<dyn Send>> {
        let device = self.devices.last.lock().unwrap().upgrade()?;
        self.devices.handed_over.fetch_add(1, Ordering::AcqRel);
        Some(Box::new(device))
    }
}

struct Fixture {
    host: Host,
    host_identity: Identity,
    platform: Arc<FakePlatform>,
    address: String,
    _dir: tempfile::TempDir,
}

fn start_host(platform: FakePlatform) -> Fixture {
    start_host_on(platform, SocketAddr::from(([127, 0, 0, 1], 0)))
}

fn start_host_on(platform: FakePlatform, listen: SocketAddr) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let host_identity = Identity::generate().unwrap();
    let clients = PairedClients::load(dir.path().join("clients.json")).unwrap();
    let platform = Arc::new(platform);
    let host = Host::new(
        "Test PC".into(),
        Os::Windows,
        Some(Machine::Tower),
        clients,
        Arc::clone(&platform) as Arc<dyn HostPlatform>,
        tokio::runtime::Handle::current(),
    );
    host.set_displays(fake_displays());
    let endpoint = transport::host_endpoint(&host_identity, listen).unwrap();
    let address = endpoint.local_addr().unwrap().to_string();
    let serving = host.clone();
    tokio::spawn(async move { serving.serve(endpoint).await });
    Fixture {
        host,
        host_identity,
        platform,
        address,
        _dir: dir,
    }
}

/// A 2560x1440 monitor at 120 Hz, with no limit on frames.
const FIT: Fit = Fit {
    max_width: 2560,
    max_height: 1440,
    max_fps: 120,
    max_frame_bytes: None,
};

fn options() -> SessionOptions {
    SessionOptions {
        formats: VideoFormat::ALL.to_vec(),
        fit: FIT,
        audio: ClientAudio {
            sound: true,
            microphone: true,
        },
        sharing: Sharing { clipboard: true },
        clipboard: None,
        show: None,
        make: Vec::new(),
        max_bitrate: None,
        requests: SessionRequests::default(),
        raw_wheel: false,
    }
}

async fn paired(fixture: &Fixture) -> (Identity, KnownHost) {
    let client = Identity::generate().unwrap();
    let pin = fixture.host.open_pairing();
    let known = pair(&client, &fixture.address, "Test PC", None, &pin)
        .await
        .unwrap();
    (client, known)
}

async fn open_session(
    client: &Identity,
    known: &KnownHost,
    options: client::SessionOptions,
) -> deskstream_net::Result<(client::ClientSession, client::Incoming)> {
    client::connect(&SessionEndpoint::default(), client, known, None)
        .await?
        .start(options)
        .await
}

async fn next_frame(frames: &mut Frames) -> VideoFrame {
    tokio::time::timeout(WAIT, frames.recv())
        .await
        .expect("a frame in time")
        .expect("open session")
}

async fn wait_for(platform: &FakePlatform, check: impl Fn(&[InputEvent]) -> bool) {
    tokio::time::timeout(WAIT, async {
        while !check(&platform.inputs.lock().unwrap()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "the host received the input in time: {:?}",
            platform.inputs.lock().unwrap()
        )
    });
}

/// Teardown finishes on a blocking thread after the client sees the session end.
async fn no_session(fixture: &Fixture) {
    let mut status = fixture.host.status();
    tokio::time::timeout(WAIT, status.wait_for(|status| status.session.is_none()))
        .await
        .expect("the session leaves the status once it ends")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn pairing_pins_both_certificates() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    assert_eq!(known.fingerprint, fixture.host_identity.fingerprint());
    assert_eq!(known.name, "Test PC");
    let clients = fixture.host.paired_clients();
    assert_eq!(clients.len(), 1);
    assert_eq!(clients[0].fingerprint, client.fingerprint());
    assert_eq!(clients[0].name, "Test PC");
    assert_eq!(
        fixture.host.status().borrow().pairing_pin,
        None,
        "pairing closes once used"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mutual_pairing_lets_both_sides_connect_after_one_pin() {
    let device_a = start_host(FakePlatform::default());
    let device_b = start_host(FakePlatform::default());
    let port_a = device_a.address.parse::<SocketAddr>().unwrap().port();

    // Device A pairs with Device B once using B's PIN and A's single device identity.
    let pin = device_b.host.open_pairing();
    let known_b = pair(
        &device_a.host_identity,
        &device_b.address,
        "Device A",
        Some(port_a),
        &pin,
    )
    .await
    .unwrap();
    device_a
        .host
        .add_paired(known_b.name.clone(), known_b.fingerprint)
        .unwrap();

    // Device B learns A's reachable host address from the single pairing exchange.
    let event = device_b
        .host
        .status()
        .borrow()
        .last_paired
        .clone()
        .expect("host records the newly paired peer");
    assert_eq!(event.sequence, 1);
    assert_eq!(event.peer.name, "Device A");
    assert_eq!(event.peer.fingerprint, device_a.host_identity.fingerprint());
    let address_a = event
        .peer
        .host_address
        .expect("host records peer's advertised host address");
    assert_eq!(address_a, device_a.address);

    let known_a = KnownHost {
        name: event.peer.name,
        address: address_a,
        fingerprint: event.peer.fingerprint,
    };

    // Device B connects back to Device A without a second PIN pairing.
    let (session_b_to_a, _incoming) = open_session(&device_b.host_identity, &known_a, options())
        .await
        .expect("B connects back to A using the mutual pairing");
    session_b_to_a.close();
    no_session(&device_a).await;

    // Device A also connects to Device B as usual.
    let (session_a_to_b, _incoming) = open_session(&device_a.host_identity, &known_b, options())
        .await
        .expect("A connects to B using the mutual pairing");
    session_a_to_b.close();
    no_session(&device_b).await;

    // Re-pairing increments the sequence so listeners detect the fresh pairing.
    let pin = device_b.host.open_pairing();
    pair(
        &device_a.host_identity,
        &device_b.address,
        "Device A",
        Some(port_a),
        &pin,
    )
    .await
    .unwrap();
    assert_eq!(
        device_b
            .host
            .status()
            .borrow()
            .last_paired
            .as_ref()
            .unwrap()
            .sequence,
        2
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_pins_are_refused_and_close_pairing() {
    let fixture = start_host(FakePlatform::default());
    let client = Identity::generate().unwrap();
    let pin = fixture.host.open_pairing();
    let wrong: deskstream_net::Pin = if pin.to_string() == "000 000" {
        "000001".parse().unwrap()
    } else {
        "000000".parse().unwrap()
    };
    for attempt in 1..=deskstream_net::MAX_PIN_FAILURES {
        let error = pair(&client, &fixture.address, "Test PC", None, &wrong)
            .await
            .unwrap_err();
        let expected = if attempt < deskstream_net::MAX_PIN_FAILURES {
            PairRefusal::WrongPin
        } else {
            PairRefusal::TooManyAttempts
        };
        assert!(
            matches!(error, NetError::PairingRefused(refusal) if refusal == expected),
            "attempt {attempt}: {error}"
        );
    }
    let error = pair(&client, &fixture.address, "Test PC", None, &pin)
        .await
        .unwrap_err();
    assert!(
        matches!(error, NetError::PairingRefused(PairRefusal::NotPairing)),
        "{error}"
    );
    assert!(fixture.host.paired_clients().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn pairing_requires_an_open_window() {
    let fixture = start_host(FakePlatform::default());
    let client = Identity::generate().unwrap();
    let error = pair(
        &client,
        &fixture.address,
        "Test PC",
        None,
        &"123456".parse().unwrap(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, NetError::PairingRefused(PairRefusal::NotPairing)),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn unpaired_clients_get_no_session() {
    let fixture = start_host(FakePlatform::default());
    let stranger = Identity::generate().unwrap();
    let known = KnownHost {
        name: "Test PC".into(),
        address: fixture.address.clone(),
        fingerprint: fixture.host_identity.fingerprint(),
    };
    let error = open_session(&stranger, &known, options())
        .await
        .err()
        .unwrap();
    assert!(
        matches!(error, NetError::Closed(CloseCode::NotPaired)),
        "{error}"
    );
    assert!(
        fixture.platform.requests.lock().unwrap().is_empty(),
        "no capture for strangers"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn client_refuses_a_host_with_another_certificate() {
    let fixture = start_host(FakePlatform::default());
    let (client, mut known) = paired(&fixture).await;
    known.fingerprint = Fingerprint([9; 32]);
    let error = open_session(&client, &known, options())
        .await
        .err()
        .unwrap();
    assert!(matches!(error, NetError::Connection(_)), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn session_streams_frames_in_order_and_carries_input() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    assert_eq!(session.host_name, "Test PC");
    assert_eq!(session.host_os, Os::Windows);
    assert_eq!(session.stream.borrow().format, VideoFormat::HevcMain444_10);
    let (slot, view) = fixture.platform.views.lock().unwrap()[0];
    assert_eq!((slot, view.fit), (0, FIT));

    // A busy machine can fall behind the encoder's 200 frames a second, and then frames are
    // skipped, but only up to a keyframe: a decoder never gets one whose reference it lacks.
    let first = next_frame(&mut frames).await;
    assert!(first.keyframe, "a session starts with a keyframe");
    let mut last = first.number;
    for _ in 0..20 {
        let frame = next_frame(&mut frames).await;
        assert!(frame.number > last, "frames arrive in order");
        assert!(
            frame.number == last + 1 || frame.keyframe,
            "frame {} follows {last} without a keyframe",
            frame.number
        );
        assert_eq!(frame.data.len(), 8);
        last = frame.number;
    }

    session.input.send(InputEvent::Key {
        usage: 0x04,
        down: true,
    });
    session.input.send(InputEvent::Button {
        button: MouseButton::Left,
        down: true,
        x: 10,
        y: 20,
    });
    session
        .input
        .send(InputEvent::PointerMove { x: 300, y: 400 });
    wait_for(&fixture.platform, |inputs| {
        inputs.contains(&InputEvent::Key {
            usage: 0x04,
            down: true,
        }) && inputs.contains(&InputEvent::Button {
            button: MouseButton::Left,
            down: true,
            x: 10,
            y: 20,
        }) && inputs.contains(&InputEvent::PointerMove { x: 300, y: 400 })
    })
    .await;

    session.input.request_keyframe();
    tokio::time::timeout(WAIT, async {
        while !next_frame(&mut frames).await.keyframe {}
    })
    .await
    .expect("a keyframe after asking for one");

    session.close();
    wait_for(&fixture.platform, |inputs| {
        inputs.last() == Some(&InputEvent::ReleaseAll)
    })
    .await;
    no_session(&fixture).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_clients_bitrate_cap_reaches_the_platform() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let options = SessionOptions {
        max_bitrate: Some(20_000_000),
        ..options()
    };
    let (session, mut incoming) = open_session(&client, &known, options).await.unwrap();
    next_frame(&mut incoming.frames).await;
    session.close();
    let views = fixture.platform.views.lock().unwrap().clone();
    assert_eq!(views[0].1.max_bitrate, Some(20_000_000));
}

/// Waits until the host has locked the screen `count` times, or says it did not.
async fn locked(fixture: &Fixture, count: usize) {
    tokio::time::timeout(WAIT, async {
        while fixture.platform.locks.load(Ordering::Acquire) < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the host locked the screen");
}

fn locking() -> SessionOptions {
    SessionOptions {
        requests: SessionRequests {
            lock_when_ended: true,
            idle_timeout_secs: None,
        },
        ..options()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_host_locks_the_screen_after_a_session_that_asked() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (session, mut incoming) = open_session(&client, &known, options()).await.unwrap();
    next_frame(&mut incoming.frames).await;
    session.close();
    no_session(&fixture).await;
    let (session, mut incoming) = open_session(&client, &known, locking()).await.unwrap();
    next_frame(&mut incoming.frames).await;
    assert_eq!(
        fixture.platform.locks.load(Ordering::Acquire),
        0,
        "a session that did not ask leaves the screen unlocked"
    );
    session.close();
    locked(&fixture, 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_taken_over_leaves_the_screen_to_the_next() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (first, mut incoming) = open_session(&client, &known, locking()).await.unwrap();
    next_frame(&mut incoming.frames).await;
    let (second, mut incoming) = open_session(&client, &known, locking()).await.unwrap();
    next_frame(&mut incoming.frames).await;
    let reason = tokio::time::timeout(WAIT, first.closed()).await.unwrap();
    assert!(
        matches!(reason, NetError::Closed(CloseCode::Replaced)),
        "{reason}"
    );
    // The second session started only once the first had torn down.
    assert_eq!(fixture.platform.locks.load(Ordering::Acquire), 0);
    second.close();
    locked(&fixture, 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_takeover_that_fails_still_locks_as_the_session_it_replaced_asked() {
    let platform = FakePlatform {
        starts: Some(VideoFormat::H264),
        ..FakePlatform::default()
    };
    let fixture = start_host(platform);
    let (client, known) = paired(&fixture).await;
    let (first, mut incoming) = open_session(&client, &known, locking()).await.unwrap();
    next_frame(&mut incoming.frames).await;
    let refused = SessionOptions {
        formats: vec![VideoFormat::HevcMain],
        ..options()
    };
    let error = open_session(&client, &known, refused).await.err().unwrap();
    assert!(matches!(error, NetError::SessionRefused(_)), "{error}");
    let reason = tokio::time::timeout(WAIT, first.closed()).await.unwrap();
    assert!(
        matches!(reason, NetError::Closed(CloseCode::Replaced)),
        "{reason}"
    );
    locked(&fixture, 1).await;
    let devices = &fixture.platform.devices;
    assert_eq!((devices.handed_over(), devices.holders()), (1, 0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_without_input_for_its_idle_timeout_ends() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let options = SessionOptions {
        requests: SessionRequests {
            lock_when_ended: true,
            idle_timeout_secs: Some(1),
        },
        ..options()
    };
    let started = std::time::Instant::now();
    let (session, mut incoming) = open_session(&client, &known, options).await.unwrap();
    next_frame(&mut incoming.frames).await;
    // Input before the timeout puts it off.
    tokio::time::sleep(Duration::from_millis(700)).await;
    session.input.send(InputEvent::PointerMove { x: 10, y: 10 });
    let reason = tokio::time::timeout(WAIT, session.closed()).await.unwrap();
    assert!(
        matches!(reason, NetError::Closed(CloseCode::Idle)),
        "{reason}"
    );
    assert!(
        started.elapsed() >= Duration::from_millis(1_600),
        "the move put the timeout off: {:?}",
        started.elapsed()
    );
    locked(&fixture, 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_session_replaces_the_current_one() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (first, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut first_frames = incoming.frames;
    next_frame(&mut first_frames).await;
    let (_second, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut second_frames = incoming.frames;
    next_frame(&mut second_frames).await;
    let reason = tokio::time::timeout(WAIT, first.closed()).await.unwrap();
    assert!(
        matches!(reason, NetError::Closed(CloseCode::Replaced)),
        "{reason}"
    );
    assert_eq!(
        fixture
            .host
            .status()
            .borrow()
            .session
            .as_ref()
            .map(|client| client.name.as_str()),
        Some("Test PC")
    );
    assert!(
        !fixture.platform.overlapped.load(Ordering::Acquire),
        "the second capture started before the first stopped"
    );
    assert_eq!(fixture.platform.running.load(Ordering::Acquire), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_starts_on_the_device_of_the_one_it_takes_over() {
    let fixture = start_host(FakePlatform::default());
    let devices = &fixture.platform.devices;
    let (client, known) = paired(&fixture).await;
    let (first, mut incoming) = open_session(&client, &known, options()).await.unwrap();
    next_frame(&mut incoming.frames).await;
    assert_eq!(devices.handed_over(), 0, "it took over from nobody");
    let (second, mut incoming) = open_session(&client, &known, options()).await.unwrap();
    next_frame(&mut incoming.frames).await;
    first.closed().await;
    assert!(!fixture.platform.overlapped.load(Ordering::Acquire));
    assert_eq!(devices.made(), 1);
    eventually("only the stream holds it", || devices.holders() == 1).await;
    second.close();
    no_session(&fixture).await;
    assert_eq!(devices.holders(), 0, "no session is open");
    let (_third, mut incoming) = open_session(&client, &known, options()).await.unwrap();
    next_frame(&mut incoming.frames).await;
    assert_eq!(devices.made(), 2, "nothing was left to start on");
}

#[tokio::test(flavor = "multi_thread")]
async fn takeovers_all_at_once_share_one_device() {
    let fixture = start_host(FakePlatform {
        opening: Duration::from_millis(50),
        ..FakePlatform::default()
    });
    let devices = &fixture.platform.devices;
    let (client, known) = paired(&fixture).await;
    let (_first, mut incoming) = open_session(&client, &known, options()).await.unwrap();
    next_frame(&mut incoming.frames).await;
    let mut takeovers = tokio::task::JoinSet::new();
    for _ in 0..4 {
        let (client, known) = (client.clone(), known.clone());
        takeovers.spawn(async move { open_session(&client, &known, options()).await.ok() });
    }
    // The last stays open and the others end as replaced.
    let sessions = tokio::time::timeout(WAIT, takeovers.join_all())
        .await
        .unwrap();
    assert!(sessions.iter().any(Option::is_some));
    assert!(!fixture.platform.overlapped.load(Ordering::Acquire));
    assert_eq!(devices.made(), 1);
    eventually("one stream holds it", || devices.holders() == 1).await;
    for (session, _) in sessions.into_iter().flatten() {
        session.close();
    }
    no_session(&fixture).await;
    assert_eq!(devices.holders(), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_paired_clients_session_touches_the_device() {
    let fixture = start_host(FakePlatform::default());
    let devices = &fixture.platform.devices;
    let (client, known) = paired(&fixture).await;
    let stranger = Identity::generate().unwrap();
    let others_knock = async || {
        let refused = open_session(&stranger, &known, options()).await;
        assert!(refused.is_err(), "a stranger got a session");
        let (_watch, _) = PresenceWatch::open(&client, &known).await.unwrap();
        paired(&fixture).await;
    };
    others_knock().await;
    assert_eq!(devices.made(), 0, "no session was asked for");
    let (_session, mut incoming) = open_session(&client, &known, options()).await.unwrap();
    next_frame(&mut incoming.frames).await;
    others_knock().await;
    assert_eq!((devices.made(), devices.handed_over()), (1, 0));
    assert_eq!(devices.holders(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn capture_failure_reaches_the_client() {
    let platform = FakePlatform {
        refuse: Some("screen recording is not allowed".into()),
        ..FakePlatform::default()
    };
    let fixture = start_host(platform);
    let (client, known) = paired(&fixture).await;
    let error = open_session(&client, &known, options())
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&error, NetError::SessionRefused(reason) if reason == "screen recording is not allowed"),
        "{error}"
    );
    no_session(&fixture).await;
}

/// Opens a session where the client decodes `client` and the host encodes `host`, and says what
/// the host chose and what the platform was asked for.
async fn negotiate(
    client: &[VideoFormat],
    host: &[VideoFormat],
) -> (Result<VideoFormat, NetError>, Vec<SessionRequest>) {
    let platform = FakePlatform {
        encodes: Some(host.to_vec()),
        ..FakePlatform::default()
    };
    let fixture = start_host(platform);
    let (identity, known) = paired(&fixture).await;
    let options = SessionOptions {
        formats: client.to_vec(),
        ..options()
    };
    let chosen = open_session(&identity, &known, options)
        .await
        .map(|(session, _incoming)| {
            let format = session.stream.borrow().format;
            session.close();
            format
        });
    let requests = fixture.platform.requests.lock().unwrap().clone();
    (chosen, requests)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_platform_hears_whether_the_client_sends_its_wheel_raw() {
    for raw_wheel in [false, true] {
        let fixture = start_host(FakePlatform::default());
        let (identity, known) = paired(&fixture).await;
        let options = SessionOptions {
            raw_wheel,
            ..options()
        };
        let (session, _incoming) = open_session(&identity, &known, options).await.unwrap();
        assert_eq!(
            fixture.platform.requests.lock().unwrap()[0].raw_wheel,
            raw_wheel
        );
        session.close();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_host_sends_the_clients_favourite_format_it_can_encode() {
    use VideoFormat::*;
    let (chosen, requests) = negotiate(&VideoFormat::ALL, &VideoFormat::ALL).await;
    assert_eq!(chosen.unwrap(), HevcMain444_10, "full chroma when both can");
    assert_eq!(requests[0].formats, VideoFormat::ALL);

    let (chosen, requests) = negotiate(&VideoFormat::ALL, &[H264, HevcMain]).await;
    assert_eq!(
        chosen.unwrap(),
        HevcMain,
        "4:2:0 when the host has no 4:4:4"
    );
    assert_eq!(
        requests[0].formats,
        [HevcMain, H264],
        "the platform is offered only what both support, in the client's order"
    );

    let (chosen, _) = negotiate(&[HevcMain, H264], &VideoFormat::ALL).await;
    assert_eq!(
        chosen.unwrap(),
        HevcMain,
        "4:2:0 when the client has no 4:4:4"
    );

    let (chosen, _) = negotiate(&[HevcMain444, HevcMain444_10], &VideoFormat::ALL).await;
    assert_eq!(chosen.unwrap(), HevcMain444, "the client's order decides");
}

#[tokio::test(flavor = "multi_thread")]
async fn no_common_format_refuses_the_session_before_capture() {
    use VideoFormat::*;
    let (chosen, requests) = negotiate(&[H264], &[HevcMain, HevcMain444]).await;
    let error = chosen.unwrap_err();
    assert!(
        matches!(&error, NetError::SessionRefused(reason)
            if reason == "the host encodes HEVC 4:2:0, HEVC 4:4:4 and the client decodes H.264 4:2:0"),
        "{error}"
    );
    assert!(requests.is_empty(), "no capture starts");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_with_no_common_format_leaves_the_running_session_alone() {
    let platform = FakePlatform {
        encodes: Some(vec![VideoFormat::HevcMain]),
        ..FakePlatform::default()
    };
    let fixture = start_host(platform);
    let (client, known) = paired(&fixture).await;
    let (running, mut incoming) = open_session(&client, &known, options()).await.unwrap();
    next_frame(&mut incoming.frames).await;
    let options = SessionOptions {
        formats: vec![VideoFormat::H264],
        ..options()
    };
    let error = open_session(&client, &known, options).await.err();
    assert!(
        matches!(error, Some(NetError::SessionRefused(_))),
        "{error:?}"
    );
    next_frame(&mut incoming.frames).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(200), running.closed())
            .await
            .is_err(),
        "the running session was closed"
    );
    assert_eq!(fixture.platform.requests.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_format_the_client_did_not_offer_is_never_sent() {
    let platform = FakePlatform {
        starts: Some(VideoFormat::HevcMain444_10),
        ..FakePlatform::default()
    };
    let fixture = start_host(platform);
    let (client, known) = paired(&fixture).await;
    let options = SessionOptions {
        formats: vec![VideoFormat::HevcMain],
        ..options()
    };
    let error = open_session(&client, &known, options).await.err().unwrap();
    assert!(
        matches!(&error, NetError::SessionRefused(reason)
            if reason == "the host started HEVC 4:4:4 10-bit, which was not asked for"),
        "{error}"
    );
    tokio::time::timeout(WAIT, async {
        while fixture.platform.running.load(Ordering::Acquire) != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the capture it started stops");
}

/// A client whose decoder takes at most 16 000 bytes a frame at 2560x1440, which leaves 1 000 for
/// the fake's 640x360 pictures.
fn limited_options() -> SessionOptions {
    SessionOptions {
        fit: Fit {
            max_frame_bytes: Some(16_000),
            ..FIT
        },
        ..options()
    }
}

/// A dependent frame over the limit set by limited_options.
fn oversized_frame() -> EncodedFrame {
    EncodedFrame {
        codec: Codec::Hevc,
        data: Bytes::from_static(&[0; 1_500]),
        keyframe: false,
        encode_us: 1_000,
        encoded_at: std::time::Instant::now(),
    }
}

/// Frames until a keyframe of this many bytes, checking that none is over the client's limit.
async fn keyframe_of(frames: &mut Frames, bytes: usize) -> VideoFrame {
    tokio::time::timeout(WAIT, async {
        loop {
            let frame = next_frame(frames).await;
            assert!(
                frame.data.len() <= 1_000,
                "{} bytes reached the client",
                frame.data.len()
            );
            if frame.keyframe && frame.data.len() == bytes {
                return frame;
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("a keyframe of {bytes} bytes in time"))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_keyframe_too_large_for_the_client_halves_the_bitrate() {
    let platform = FakePlatform {
        keyframe_bytes: Some(|_, divisor| if divisor == 1 { 1_500 } else { 900 }),
        ..FakePlatform::default()
    };
    let fixture = start_host(platform);
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, limited_options())
        .await
        .unwrap();
    let mut frames = incoming.frames;
    keyframe_of(&mut frames, 900).await;
    assert_eq!(
        *fixture.platform.restarts.lock().unwrap(),
        [(VideoFormat::HevcMain444_10, 2)]
    );
    assert_eq!(session.stream.borrow().format, VideoFormat::HevcMain444_10);
    session.input.request_keyframe();
    keyframe_of(&mut frames, 900).await;
    assert_eq!(fixture.platform.restarts.lock().unwrap().len(), 1);
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn keyframes_still_too_large_switch_full_chroma_to_4_2_0() {
    let platform = FakePlatform {
        keyframe_bytes: Some(|format, _| if format.full_chroma() { 1_500 } else { 600 }),
        ..FakePlatform::default()
    };
    let fixture = start_host(platform);
    let (client, known) = paired(&fixture).await;
    let (mut session, incoming) = open_session(&client, &known, limited_options())
        .await
        .unwrap();
    let mut frames = incoming.frames;
    let first = keyframe_of(&mut frames, 600).await;
    assert_eq!(first.codec, Codec::Hevc);
    assert_eq!(
        *fixture.platform.restarts.lock().unwrap(),
        [(VideoFormat::HevcMain444_10, 2), (VideoFormat::HevcMain, 1)]
    );
    tokio::time::timeout(
        WAIT,
        session
            .stream
            .wait_for(|stream| stream.format == VideoFormat::HevcMain),
    )
    .await
    .expect("the client hears of the new stream")
    .unwrap();
    assert!(next_frame(&mut frames).await.data.len() <= 1_000);
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn each_stream_changes_video_on_its_own() {
    let platform = FakePlatform {
        encodes: Some(vec![VideoFormat::HevcMain444_10, VideoFormat::HevcMain]),
        ..FakePlatform::default()
    };
    let fixture = start_host(platform);
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut main_frames = incoming.frames;
    next_frame(&mut main_frames).await;
    let (left, mut left_frames) = session
        .open(1, Some(Target::Display(LEFT)), FIT)
        .await
        .unwrap();
    next_frame(&mut left_frames).await;

    left.input.video(vec![VideoFormat::HevcMain], FIT);
    let mut changed = left.info.clone();
    tokio::time::timeout(
        WAIT,
        changed.wait_for(|info| info.format == VideoFormat::HevcMain),
    )
    .await
    .expect("stream 1 moves to the format asked for")
    .unwrap();
    assert_eq!(
        session.stream.borrow().format,
        VideoFormat::HevcMain444_10,
        "stream 0 stays as it was"
    );

    let mut refused = session.refused.clone();
    refused.mark_unchanged();
    session.input.video(vec![VideoFormat::H264], FIT);
    tokio::time::timeout(WAIT, refused.changed())
        .await
        .expect("stream 0 hears why it could not")
        .unwrap();
    assert!(left.refused.borrow().is_none(), "stream 1 hears nothing");
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_changes_video_when_the_client_asks() {
    let platform = FakePlatform {
        encodes: Some(vec![VideoFormat::HevcMain444_10, VideoFormat::HevcMain]),
        ..FakePlatform::default()
    };
    let fixture = start_host(platform);
    let (client, known) = paired(&fixture).await;
    let (mut session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    assert_eq!(session.stream.borrow().format, VideoFormat::HevcMain444_10);
    let quality = FIT;
    let latency = Fit {
        max_width: 1280,
        max_height: 720,
        max_fps: 240,
        ..quality
    };

    // Low latency: another format, smaller and faster.
    session
        .input
        .video(vec![VideoFormat::H264, VideoFormat::HevcMain], latency);
    let changed = tokio::time::timeout(
        WAIT,
        session
            .stream
            .wait_for(|stream| stream.format == VideoFormat::HevcMain),
    )
    .await
    .expect("the stream moves to the first format the host encodes")
    .unwrap()
    .to_owned();
    assert_eq!(
        (changed.width, changed.height, changed.fps),
        (1280, 720, 120)
    );
    tokio::time::timeout(WAIT, async {
        while next_frame(&mut frames).await.codec != Codec::Hevc {}
    })
    .await
    .unwrap();
    assert_eq!(
        *fixture.platform.restarts.lock().unwrap(),
        [(VideoFormat::HevcMain, 1)]
    );

    // A format the host does not encode is refused, and the stream stays as it was.
    let mut refused = session.refused.clone();
    refused.mark_unchanged();
    session.input.video(vec![VideoFormat::H264], quality);
    tokio::time::timeout(WAIT, refused.changed())
        .await
        .expect("the host says it could not")
        .unwrap();
    assert!(
        refused
            .borrow()
            .as_deref()
            .unwrap()
            .contains("asked for H.264 4:2:0"),
        "{:?}",
        refused.borrow()
    );
    assert_eq!(*session.stream.borrow(), changed);

    // The format and fit it has restart nothing; the same format at another fit does.
    session.input.video(vec![VideoFormat::HevcMain], latency);
    session.input.video(vec![VideoFormat::HevcMain], quality);
    tokio::time::timeout(WAIT, session.stream.wait_for(|stream| stream.width == 1920))
        .await
        .expect("the stream grows")
        .unwrap();
    assert_eq!(
        *fixture.platform.restarts.lock().unwrap(),
        [(VideoFormat::HevcMain, 1), (VideoFormat::HevcMain, 1)]
    );
    assert_eq!(*fixture.platform.fits.lock().unwrap(), [latency, quality]);
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn keyframes_too_large_at_every_setting_are_retried() {
    // Every setting is tried and too large; the next keyframe, of a simpler picture, fits.
    static KEYFRAMES: AtomicUsize = AtomicUsize::new(0);
    let platform = FakePlatform {
        keyframe_bytes: Some(|_, _| {
            if KEYFRAMES.fetch_add(1, Ordering::AcqRel) < 5 {
                1_500
            } else {
                600
            }
        }),
        ..FakePlatform::default()
    };
    let fixture = start_host(platform);
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, limited_options())
        .await
        .unwrap();
    let mut frames = incoming.frames;
    keyframe_of(&mut frames, 600).await;
    assert_eq!(
        *fixture.platform.restarts.lock().unwrap(),
        [
            (VideoFormat::HevcMain444_10, 2),
            (VideoFormat::HevcMain, 1),
            (VideoFormat::HevcMain, 2),
            (VideoFormat::HevcMain, 4)
        ]
    );
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_frames_during_backoff_do_not_restart_the_retry() {
    let fixture = start_host(FakePlatform {
        refuse_restart: true,
        ..FakePlatform::default()
    });
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, limited_options())
        .await
        .unwrap();
    let mut frames = incoming.frames;
    keyframe_of(&mut frames, 8).await;
    let sink = fixture.platform.sinks.lock().unwrap()[0].clone();
    sink.push(oversized_frame());
    eventually("the encoder refuses the lower bitrate", || {
        !fixture.platform.restarts.lock().unwrap().is_empty()
    })
    .await;
    // Another oversized frame arrives while the controller waits to retry.
    tokio::time::sleep(Duration::from_millis(100)).await;
    sink.push(oversized_frame());
    keyframe_of(&mut frames, 8).await;
    next_frame(&mut frames).await;
    assert_eq!(
        fixture.platform.restarts.lock().unwrap().len(),
        1,
        "the stale frame must not trigger another restart"
    );
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn stream_changes_continue_during_keyframe_backoff() {
    static AT_FLOOR: AtomicBool = AtomicBool::new(false);
    let fixture = start_host(FakePlatform {
        keyframe_bytes: Some(|_, divisor| {
            if divisor == 4 {
                AT_FLOOR.store(true, Ordering::Release);
            }
            1_500
        }),
        ..FakePlatform::default()
    });
    let (client, known) = paired(&fixture).await;
    let (mut session, _incoming) = open_session(&client, &known, limited_options())
        .await
        .unwrap();
    eventually("the last setting makes an oversized keyframe", || {
        AT_FLOOR.load(Ordering::Acquire)
    })
    .await;
    // Give the controller time to receive the last oversized frame and arm its timer.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let sink = fixture.platform.sinks.lock().unwrap()[0].clone();
    tokio::time::timeout(Duration::from_millis(700), async {
        sink.control().refit();
        eventually("the platform gets its refit", || {
            fixture.platform.restarts.lock().unwrap().len() == 5
        })
        .await;
        session.input.show(Target::Display(LEFT));
        session.input.video(vec![VideoFormat::H264], FIT);
        session
            .stream
            .wait_for(|s| s.display == LEFT && s.format == VideoFormat::H264)
            .await
            .unwrap();
    })
    .await
    .expect("refit, switch and video finish before the one-second retry");
    assert_eq!(
        &fixture.platform.restarts.lock().unwrap()[4..],
        &[(VideoFormat::HevcMain, 4), (VideoFormat::H264, 4)]
    );
    session.close();
}

/// A new frame rate taken in place brings no keyframe of its own, so the picture depends on the
/// one the retry asks for.
#[tokio::test(flavor = "multi_thread")]
async fn a_rate_changed_in_place_keeps_the_keyframe_retry() {
    static AT_FLOOR: AtomicBool = AtomicBool::new(false);
    static SIMPLER: AtomicBool = AtomicBool::new(false);
    let fixture = start_host(FakePlatform {
        keyframe_bytes: Some(|_, divisor| {
            if SIMPLER.load(Ordering::Acquire) {
                return 600;
            }
            if divisor == 4 {
                AT_FLOOR.store(true, Ordering::Release);
            }
            1_500
        }),
        changes_rate_in_place: true,
        ..FakePlatform::default()
    });
    let (client, known) = paired(&fixture).await;
    // The fake starts at the size this fit gives, so only the rate changes below.
    let (mut session, incoming) = open_session(&client, &known, limited_options())
        .await
        .unwrap();
    let mut frames = incoming.frames;
    eventually("the last setting makes an oversized keyframe", || {
        AT_FLOOR.load(Ordering::Acquire)
    })
    .await;
    // Give the controller time to receive the last oversized frame and arm its timer.
    tokio::time::sleep(Duration::from_millis(50)).await;
    SIMPLER.store(true, Ordering::Release);
    let started = fixture.platform.captures.started();
    let slower = Fit {
        max_fps: 30,
        ..limited_options().fit
    };
    session.input.video(vec![VideoFormat::HevcMain], slower);
    tokio::time::timeout(WAIT, session.stream.wait_for(|s| s.fps == 30))
        .await
        .unwrap()
        .unwrap();
    // Only the retry asks for it.
    keyframe_of(&mut frames, 600).await;
    assert_eq!(fixture.platform.captures.started(), started);
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn stream_changes_reach_the_client_in_platform_order() {
    let (tx, mut changes) = mpsc::unbounded_channel();
    let fixture = start_host(FakePlatform {
        changes: Some(tx),
        ..FakePlatform::default()
    });
    let (client, known) = paired(&fixture).await;
    let (mut session, _incoming) = open_session(&client, &known, options()).await.unwrap();
    let next = async |changes: &mut mpsc::UnboundedReceiver<Change>| {
        tokio::time::timeout(WAIT, changes.recv())
            .await
            .unwrap()
            .unwrap()
    };
    session.input.show(Target::Display(LEFT));
    let mut change = next(&mut changes).await;
    assert_eq!(change.info.display, LEFT);
    session.input.video(vec![VideoFormat::HevcMain], FIT);
    session.input.video(vec![VideoFormat::H264], FIT);
    session.input.show(Target::Virtual(SIZED));
    session.input.show(Target::Display(MAIN));
    fixture.platform.sinks.lock().unwrap()[0].control().refit();
    // The input follows both video requests and the switch on the control stream.
    session.input.send(InputEvent::ReleaseAll);
    eventually("the host received the pending changes", || {
        fixture
            .platform
            .inputs
            .lock()
            .unwrap()
            .contains(&InputEvent::ReleaseAll)
    })
    .await;
    assert!(changes.is_empty(), "no platform changes overlap");
    // Each of the three pending changes can run next. Hold it until the client
    // has seen the preceding result, including the display and format together.
    for _ in 0..3 {
        let previous = change.info;
        change.finish.send(()).unwrap();
        change = next(&mut changes).await;
        tokio::time::timeout(WAIT, session.stream.wait_for(|s| *s == previous))
            .await
            .unwrap()
            .unwrap();
    }
    change.finish.send(()).unwrap();
    tokio::time::timeout(WAIT, session.stream.wait_for(|s| *s == change.info))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(change.info.display, MAIN);
    assert!(
        fixture.platform.made.lock().unwrap().is_empty(),
        "only the latest switch runs"
    );
    assert_eq!(change.info.format, VideoFormat::H264);
    let restarts = fixture.platform.restarts.lock().unwrap();
    assert_eq!(restarts.len(), 2, "one video and one refit");
    assert!(
        !restarts.contains(&(VideoFormat::HevcMain, 1)),
        "only the latest video runs"
    );
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn reopening_a_slot_waits_for_an_in_flight_change() {
    let (tx, mut changes) = mpsc::unbounded_channel();
    let fixture = start_host(FakePlatform {
        changes: Some(tx),
        ..FakePlatform::default()
    });
    let (client, known) = paired(&fixture).await;
    let (session, _incoming) = open_session(&client, &known, options()).await.unwrap();
    let (stream, _frames) = session.open(1, None, FIT).await.unwrap();
    stream.input.show(Target::Display(LEFT));
    let change = tokio::time::timeout(WAIT, changes.recv())
        .await
        .unwrap()
        .unwrap();
    drop(stream);
    let reopened = session.open(1, None, FIT);
    tokio::pin!(reopened);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut reopened)
            .await
            .is_err()
    );
    change.finish.send(()).unwrap();
    let (stream, _) = tokio::time::timeout(WAIT, reopened).await.unwrap().unwrap();
    assert_eq!(stream.info.borrow().display, MAIN);
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_during_a_failed_restart_skips_the_next_format() {
    let (tx, mut changes) = mpsc::unbounded_channel();
    let fixture = start_host(FakePlatform {
        changes: Some(tx),
        refuse_restart: true,
        ..FakePlatform::default()
    });
    let (client, known) = paired(&fixture).await;
    let (session, _incoming) = open_session(&client, &known, options()).await.unwrap();
    let (stream, _frames) = session.open(1, None, FIT).await.unwrap();
    let sink = fixture.platform.sinks.lock().unwrap()[1].clone();
    stream
        .input
        .video(vec![VideoFormat::H264, VideoFormat::HevcMain], FIT);
    let first = tokio::time::timeout(WAIT, changes.recv())
        .await
        .unwrap()
        .unwrap();
    drop(stream);
    eventually("the host stops sending frames", || sink.is_closed()).await;
    first.finish.send(()).unwrap();
    tokio::select! {
        Some(extra) = changes.recv() => {
            extra.finish.send(()).unwrap();
            panic!("the closed stream tried a fallback format");
        }
        () = eventually("the platform drops the stream", || fixture.platform.live.load(Ordering::Acquire) == 1) => {}
    }
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn unpairing_ends_the_clients_session() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    assert!(fixture.host.unpair(client.fingerprint()).unwrap());
    // Closed with NotPaired. If that close is lost on a busy machine, the host has forgotten the
    // connection by the time the client next sends, and answers with a stateless reset.
    let reason = tokio::time::timeout(WAIT, session.closed()).await.unwrap();
    assert!(
        matches!(reason, NetError::Closed(CloseCode::NotPaired))
            || matches!(reason, NetError::Connection(quinn::ConnectionError::Reset)),
        "{reason}"
    );
    let error = open_session(&client, &known, options())
        .await
        .err()
        .unwrap();
    assert!(
        matches!(error, NetError::Closed(CloseCode::NotPaired)),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn strangers_cannot_crowd_out_a_paired_client() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    // Strangers that connect and then say nothing hold the host's unpaired slots.
    let mut idle = Vec::new();
    for _ in 0..4 {
        let stranger = Identity::generate().unwrap();
        idle.push(
            transport::connect(&stranger, &fixture.address, None)
                .await
                .unwrap(),
        );
    }
    // Give the host time to take a slot for each before the next one arrives.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let stranger = Identity::generate().unwrap();
    let crowded = transport::connect(&stranger, &fixture.address, None)
        .await
        .unwrap();
    // Refused with Busy. If that close is lost on a busy machine, the host has forgotten the
    // connection by the time the stranger next sends, and answers with a stateless reset.
    let closed = tokio::time::timeout(WAIT, crowded.closed()).await.unwrap();
    let busy = quinn::VarInt::from_u32(CloseCode::Busy as u32);
    assert!(
        matches!(&closed, quinn::ConnectionError::ApplicationClosed(close) if close.error_code == busy)
            || closed == quinn::ConnectionError::Reset,
        "{closed}"
    );
    let (_session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    assert!(next_frame(&mut frames).await.keyframe);
    drop(idle);
}

/// Carries one client's packets to a host and back, and counts the retries among them.
struct Wire {
    address: String,
    retries: Arc<AtomicUsize>,
}

impl Wire {
    /// The host sees the client at the loopback address of `host`'s family.
    async fn to(host: SocketAddr) -> Self {
        let near = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let far = tokio::net::UdpSocket::bind(SocketAddr::new(host.ip(), 0))
            .await
            .unwrap();
        far.connect(host).await.unwrap();
        let address = near.local_addr().unwrap().to_string();
        let retries = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&retries);
        // Ends with the test's runtime. A socket error here only loses a packet, as links do.
        tokio::spawn(async move {
            let (mut up, mut down) = ([0; 65_536], [0; 65_536]);
            let mut client = None;
            loop {
                tokio::select! {
                    Ok((len, from)) = near.recv_from(&mut up) => {
                        client = Some(from);
                        let _ = far.send(&up[..len]).await;
                    }
                    Ok(len) = far.recv(&mut down) => {
                        // A long header of type 3, in QUIC version 1.
                        if down[0] & 0xb0 == 0xb0 && down[1..5] == [0, 0, 0, 1] {
                            counted.fetch_add(1, Ordering::AcqRel);
                        }
                        let _ = near.send_to(&down[..len], client.unwrap()).await;
                    }
                }
            }
        });
        Self { address, retries }
    }

    /// Whether the host asked for a retry since this was last asked.
    fn retried(&self) -> bool {
        self.retries.swap(0, Ordering::AcqRel) > 0
    }
}

/// A folder of tokens that only one host's are kept in.
struct TokenDir(tempfile::TempDir);

impl TokenDir {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn tokens(&self) -> Tokens {
        Tokens::new(self.0.path().to_owned())
    }

    fn file(&self) -> Option<std::path::PathBuf> {
        std::fs::read_dir(self.0.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            // One still being written.
            .find(|path| path.extension().is_none())
    }

    fn token(&self) -> Vec<u8> {
        std::fs::read(self.file().unwrap()).unwrap()
    }

    fn replace(&self, token: &[u8]) {
        std::fs::write(self.file().unwrap(), token).unwrap();
    }

    async fn filled(&self) {
        eventually("the host's token is kept", || self.file().is_some()).await;
    }
}

/// Runs a session up to its first picture, and until the client has a token for the next one.
async fn returning_session(
    fixture: &Fixture,
    client: &Identity,
    known: &KnownHost,
    dir: &TokenDir,
) {
    let tokens = dir.tokens();
    let endpoint = SessionEndpoint::default();
    let connected = client::connect(&endpoint, client, known, Some(&tokens))
        .await
        .unwrap();
    let (session, incoming) = connected.start(options()).await.unwrap();
    let mut frames = incoming.frames;
    assert!(next_frame(&mut frames).await.keyframe);
    dir.filled().await;
    session.close();
    no_session(fixture).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_returning_client_skips_the_retry() {
    let fixture = start_host(FakePlatform::default());
    let (client, mut known) = paired(&fixture).await;
    let wire = Wire::to(fixture.address.parse().unwrap()).await;
    known.address = wire.address.clone();
    let dir = TokenDir::new();
    returning_session(&fixture, &client, &known, &dir).await;
    assert!(wire.retried(), "nothing vouches for an unknown client");
    // Each connection leaves a token for the next.
    for _ in 0..2 {
        returning_session(&fixture, &client, &known, &dir).await;
        assert!(!wire.retried(), "a returning client has a token");
    }
    let (_session, _incoming) = open_session(&client, &known, options()).await.unwrap();
    assert!(wire.retried(), "being paired does not validate an address");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_that_is_not_valid_only_costs_the_retry() {
    let any = SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0));
    let fixture = start_host_on(FakePlatform::default(), any);
    let port = fixture.address.parse::<SocketAddr>().unwrap().port();
    let wire = Wire::to(SocketAddr::from(([127, 0, 0, 1], port))).await;
    let client = Identity::generate().unwrap();
    let pin = fixture.host.open_pairing();
    let known = pair(&client, &wire.address, "PC", None, &pin)
        .await
        .unwrap();
    let dir = TokenDir::new();
    returning_session(&fixture, &client, &known, &dir).await;
    let used = dir.token();
    returning_session(&fixture, &client, &known, &dir).await;
    wire.retried();

    dir.replace(&used);
    returning_session(&fixture, &client, &known, &dir).await;
    assert!(wire.retried(), "used twice");

    let mut forged = dir.token();
    forged[0] ^= 1;
    dir.replace(&forged);
    returning_session(&fixture, &client, &known, &dir).await;
    assert!(wire.retried(), "changed by one bit");

    // The long one would fill the first packet.
    for made_up in [&[7; 58][..], &[7; 1200]] {
        dir.replace(made_up);
        returning_session(&fixture, &client, &known, &dir).await;
        assert!(wire.retried(), "made up, {} bytes", made_up.len());
    }

    let elsewhere = Wire::to(SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, port))).await;
    let moved = KnownHost {
        address: elsewhere.address.clone(),
        ..known.clone()
    };
    let moved_dir = TokenDir::new();
    returning_session(&fixture, &client, &moved, &moved_dir).await;
    elsewhere.retried();
    moved_dir.replace(&dir.token());
    returning_session(&fixture, &client, &moved, &moved_dir).await;
    assert!(elsewhere.retried(), "given to another address");

    // The host took none of it badly: the same token still works from its own address.
    returning_session(&fixture, &client, &known, &dir).await;
    assert!(!wire.retried(), "valid and unused");
}

#[tokio::test(flavor = "multi_thread")]
async fn watches_leave_their_token_to_the_session() {
    let fixture = start_host(FakePlatform::default());
    let (client, mut known) = paired(&fixture).await;
    let wire = Wire::to(fixture.address.parse().unwrap()).await;
    known.address = wire.address.clone();
    let dir = TokenDir::new();
    let endpoint = PresenceEndpoint::collecting(dir.tokens());
    for _ in 0..2 {
        PresenceWatch::open_on(&endpoint, &client, &known)
            .await
            .unwrap();
        dir.filled().await;
        assert!(wire.retried(), "a watch uses no token");
    }
    returning_session(&fixture, &client, &known, &dir).await;
    assert!(!wire.retried(), "the session uses the watch's");
}

#[tokio::test(flavor = "multi_thread")]
async fn names_from_the_network_are_cleaned_where_they_arrive() {
    let fixture = start_host(FakePlatform::default());
    let client = Identity::generate().unwrap();
    let pin = fixture.host.open_pairing();
    pair(
        &client,
        &fixture.address,
        "PC\u{1b}]0;owned\u{7}",
        None,
        &pin,
    )
    .await
    .unwrap();
    assert_eq!(fixture.host.paired_clients()[0].name, "PC ]0;owned");
}

#[tokio::test(flavor = "multi_thread")]
async fn video_recovers_when_the_decoder_stays_behind_through_a_keyframe() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (_session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    while frames.newer_waiting() {
        next_frame(&mut frames).await;
    }
    // Not decoding lets the queue fill: frames are skipped, a keyframe is asked for, and it
    // arrives while the queue is still full, so the client has to ask again within the host's
    // keyframe interval.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let mut frame = next_frame(&mut frames).await;
    while frames.newer_waiting() {
        frame = next_frame(&mut frames).await;
    }
    if !frame.keyframe {
        frame = next_frame(&mut frames).await;
    }
    assert!(frame.keyframe, "decoding resumes at a keyframe");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_gone_before_its_session_is_accepted_leaves_no_stream() {
    let fixture = start_host(FakePlatform {
        opening: Duration::from_millis(500),
        ..FakePlatform::default()
    });
    let (client, known) = paired(&fixture).await;
    let endpoint = SessionEndpoint::default();
    let connected = client::connect(&endpoint, &client, &known, None)
        .await
        .unwrap();
    // Gone while stream 0 opens, so the host's answer cannot reach it.
    let _ = tokio::time::timeout(Duration::from_millis(200), connected.start(options())).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(
        fixture.platform.live.load(Ordering::Acquire),
        0,
        "stream 0 of the session the client left is still open"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_capture_that_stops_ends_the_session() {
    stopping_ends_the_session(FrameSink::capture_stopped, CloseCode::CaptureStopped).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_session_moves_to_the_main_display_when_its_display_goes() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let options = SessionOptions {
        show: Some(Target::Display(LEFT)),
        ..options()
    };
    let (session, incoming) = open_session(&client, &known, options).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    let sink = fixture.platform.sinks.lock().unwrap()[0].clone();
    sink.display_gone(LEFT);
    // The host's list catches up after the capture has noticed.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let only_main: Vec<Display> = fake_displays()
        .into_iter()
        .filter(|display| display.id != LEFT)
        .collect();
    fixture.host.set_displays(only_main);

    shows(&session, MAIN).await;
    let mut moved = session.moved.clone();
    let gone = tokio::time::timeout(WAIT, moved.wait_for(Option::is_some))
        .await
        .expect("the client hears why the picture changed")
        .unwrap()
        .clone();
    assert_eq!(gone.as_deref(), Some("Left"));
    // The capture that showed it says so again as it stops, which changes nothing.
    sink.display_gone(LEFT);
    tokio::time::sleep(Duration::from_millis(300)).await;
    for _ in 0..3 {
        next_frame(&mut frames).await;
    }
    assert_eq!(session.stream.borrow().display, MAIN);
    assert!(!moved.has_changed().unwrap(), "no second move");
    let ended = tokio::time::timeout(Duration::from_millis(200), session.closed()).await;
    assert!(ended.is_err(), "the session carries on");
}

#[tokio::test(flavor = "multi_thread")]
async fn restarts_wait_for_a_live_display_after_display_loss() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (mut session, _incoming) = open_session(
        &client,
        &known,
        SessionOptions {
            show: Some(Target::Display(LEFT)),
            ..limited_options()
        },
    )
    .await
    .unwrap();
    let sink = fixture.platform.sinks.lock().unwrap()[0].clone();
    sink.display_gone(LEFT);
    // The capture reports the loss before the OS updates the display list.
    tokio::time::sleep(Duration::from_millis(50)).await;
    sink.push(oversized_frame());
    sink.control().refit();
    session.input.video(vec![VideoFormat::H264], FIT);
    session.input.send(InputEvent::ReleaseAll);
    wait_for(&fixture.platform, |events| {
        events.contains(&InputEvent::ReleaseAll)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        fixture.platform.restarts.lock().unwrap().is_empty(),
        "no restart on the lost display"
    );

    fixture.host.set_displays(
        fake_displays()
            .into_iter()
            .filter(|d| d.id != LEFT)
            .collect(),
    );
    tokio::time::timeout(
        WAIT,
        session
            .stream
            .wait_for(|s| s.display == MAIN && s.format == VideoFormat::H264),
    )
    .await
    .unwrap()
    .unwrap();
    eventually(
        "both the refit and video request run on the live display",
        || fixture.platform.restarts.lock().unwrap().len() == 2,
    )
    .await;
    // The oversized frame belonged to the old capture.
    assert!(
        fixture
            .platform
            .restarts
            .lock()
            .unwrap()
            .iter()
            .all(|&(_, divisor)| divisor == 1)
    );
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_switch_cancels_a_pending_move_to_main() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (mut session, _incoming) = open_session(
        &client,
        &known,
        SessionOptions {
            show: Some(Target::Display(LEFT)),
            ..options()
        },
    )
    .await
    .unwrap();
    fixture.platform.sinks.lock().unwrap()[0].display_gone(LEFT);
    // The list still includes LEFT. Moving elsewhere must not wait for it to catch up.
    tokio::time::sleep(Duration::from_millis(50)).await;
    session.input.show(Target::Virtual(SIZED));
    tokio::time::timeout(Duration::from_secs(1), shows(&session, MADE))
        .await
        .unwrap();
    fixture.host.set_displays(
        fake_displays()
            .into_iter()
            .filter(|d| d.id != LEFT)
            .collect(),
    );
    session.input.video(vec![VideoFormat::H264], FIT);
    let info = *tokio::time::timeout(
        WAIT,
        session.stream.wait_for(|s| s.format == VideoFormat::H264),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(info.display, MADE);
    assert!(session.moved.borrow().is_none());
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_whose_display_goes_ends_saying_so_when_it_cannot_move() {
    let fixture = start_host(FakePlatform {
        unshowable: Some(MAIN),
        ..FakePlatform::default()
    });
    let (client, known) = paired(&fixture).await;
    let options = SessionOptions {
        show: Some(Target::Display(LEFT)),
        ..options()
    };
    let (session, incoming) = open_session(&client, &known, options).await.unwrap();
    next_frame(&mut { incoming.frames }).await;
    fixture.platform.sinks.lock().unwrap()[0].display_gone(LEFT);
    fixture.host.set_displays(
        fake_displays()
            .into_iter()
            .filter(|display| display.id != LEFT)
            .collect(),
    );
    let reason = tokio::time::timeout(WAIT, session.closed()).await.unwrap();
    assert!(
        matches!(reason, NetError::Closed(CloseCode::DisplayGone)),
        "{reason}"
    );
    no_session(&fixture).await;
}

async fn stopping_ends_the_session(stop: fn(&FrameSink), code: CloseCode) {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    stop(&fixture.platform.sinks.lock().unwrap()[0]);
    let reason = tokio::time::timeout(WAIT, session.closed()).await.unwrap();
    assert!(
        matches!(reason, NetError::Closed(closed) if closed == code),
        "{reason}"
    );
    no_session(&fixture).await;
    wait_for(&fixture.platform, |inputs| {
        inputs.last() == Some(&InputEvent::ReleaseAll)
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_hosts_pointer_shape_reaches_the_client() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    let mut cursor = session.cursor.clone();
    assert_eq!(
        *cursor.borrow(),
        None,
        "no pointer until the host sends one"
    );

    let arrow = CursorImage {
        width: 2,
        height: 1,
        hot_x: 1,
        hot_y: 0,
        rgba: vec![255, 0, 0, 255, 0, 0, 255, 128],
    };
    let sink = fixture.platform.cursors.lock().unwrap()[0].clone();
    sink.update(Some(arrow.clone()));
    tokio::time::timeout(
        WAIT,
        cursor.wait_for(|image| image.as_ref() == Some(&arrow)),
    )
    .await
    .expect("the shape in time")
    .unwrap();

    sink.update(None);
    tokio::time::timeout(WAIT, cursor.wait_for(Option::is_none))
        .await
        .expect("hiding in time")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn frames_carry_their_timing_and_the_clocks_relate() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    let first = next_frame(&mut frames).await;
    let second = next_frame(&mut frames).await;
    for frame in [&first, &second] {
        let timing = frame.timing;
        assert_eq!(timing.encode_us, 1_000, "the platform's encode time");
        assert!(timing.first_byte_us <= timing.received_us);
    }
    assert!(second.timing.sent_us > first.timing.sent_us);

    let sent = tokio::time::timeout(WAIT, async {
        loop {
            if let Some(sent) = session.clock.from_host(second.timing.sent_us) {
                return sent;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a pong in time");
    // On loopback the frame arrives within moments of being sent. The offset estimate's own
    // accuracy is the clock tests' business; this only checks the clocks are related at all.
    let arrived = second.timing.first_byte_us as i64;
    assert!(
        (arrived - sent).abs() < 100_000,
        "sent {sent} µs, arrived {arrived} µs on the client's clock"
    );
    assert!(session.clock.round_trip_us().is_some());
}

async fn next_streaming(watch: &mut PresenceWatch) -> Streaming {
    let presence = tokio::time::timeout(WAIT, watch.changed()).await.unwrap();
    presence.unwrap().streaming
}

#[tokio::test(flavor = "multi_thread")]
async fn presence_follows_the_session_and_measures_the_round_trip() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    // Paired under the same name, so only the certificate tells the two apart.
    let (other, other_known) = paired(&fixture).await;
    let endpoint = PresenceEndpoint::default();
    let ((mut watch, presence), (mut other_watch, _)) = tokio::try_join!(
        PresenceWatch::open_on(&endpoint, &client, &known),
        PresenceWatch::open_on(&endpoint, &other, &other_known),
    )
    .unwrap();
    assert_eq!(presence.host_name, "Test PC");
    assert_eq!(presence.streaming, Streaming::Nobody);
    assert_eq!(presence.os, Os::Windows);
    assert_eq!(presence.machine, Some(Machine::Tower));
    assert!(watch.round_trip().get() > Duration::ZERO);

    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    assert_eq!(next_streaming(&mut watch).await, Streaming::You);
    assert_eq!(
        next_streaming(&mut other_watch).await,
        Streaming::Other("Test PC".into())
    );

    session.close();
    assert_eq!(next_streaming(&mut watch).await, Streaming::Nobody);
}

#[tokio::test(flavor = "multi_thread")]
async fn presence_is_only_for_paired_clients() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    // Closed with NotPaired, and never a reply stream that ends as if the host had nothing to
    // say. If the close is lost on a busy machine, the host has forgotten the connection by the
    // time the client next sends, and answers with a stateless reset.
    let not_paired = |error: &NetError| {
        matches!(error, NetError::Closed(CloseCode::NotPaired))
            || matches!(error, NetError::Connection(quinn::ConnectionError::Reset))
    };
    let stranger = Identity::generate().unwrap();
    let error = PresenceWatch::open(&stranger, &known).await.err().unwrap();
    assert!(not_paired(&error), "{error}");

    let (mut watch, _) = PresenceWatch::open(&client, &known).await.unwrap();
    assert!(fixture.host.unpair(client.fingerprint()).unwrap());
    let error = tokio::time::timeout(WAIT, watch.changed())
        .await
        .unwrap()
        .err()
        .unwrap();
    assert!(not_paired(&error), "{error}");
}

/// A device that moved is looked for where it connects from, so only a paired one may say where.
#[tokio::test(flavor = "multi_thread")]
async fn the_host_notes_where_paired_clients_connect_from() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let addresses = || fixture.host.status().borrow().addresses.clone();
    assert!(addresses().is_empty(), "pairing says it by itself");

    let stranger = Identity::generate().unwrap();
    assert!(PresenceWatch::open(&stranger, &known).await.is_err());
    assert!(addresses().is_empty());

    let (_watch, _) = PresenceWatch::open(&client, &known).await.unwrap();
    let seen: std::net::SocketAddr = known.address.parse().unwrap();
    assert_eq!(
        addresses(),
        std::collections::HashMap::from([(client.fingerprint(), seen.ip())])
    );

    assert!(fixture.host.unpair(client.fingerprint()).unwrap());
    assert!(addresses().is_empty());
}

// Paused time jumps to the next timer whenever nothing else can happen, which against a silent
// socket is always, so the real handshake runs its full wait at once.
#[tokio::test(start_paused = true)]
async fn presence_reports_an_unanswered_address() {
    let client = Identity::generate().unwrap();
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let known = KnownHost {
        name: "Gone Mac".into(),
        address: silent.local_addr().unwrap().to_string(),
        fingerprint: Fingerprint([4; 32]),
    };
    let started = tokio::time::Instant::now();
    let error = PresenceWatch::open(&client, &known).await.err().unwrap();
    assert!(error.is_unanswered(), "{error}");
    // Past the packets sent at 1 and 3 seconds, and well short of an open watch's idle timeout.
    let waited = started.elapsed();
    assert!(
        (Duration::from_millis(3_500)..Duration::from_secs(5)).contains(&waited),
        "{waited:?}"
    );
}

/// A device can fall asleep between the handshake and its first word.
#[tokio::test]
async fn presence_gives_up_on_a_device_that_connects_and_says_nothing() {
    let client = Identity::generate().unwrap();
    let host = Identity::generate().unwrap();
    let endpoint = transport::host_endpoint(&host, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let known = KnownHost {
        name: "Drowsy Mac".into(),
        address: endpoint.local_addr().unwrap().to_string(),
        fingerprint: host.fingerprint(),
    };
    let started = tokio::time::Instant::now();
    let mute = async {
        let _connection = endpoint.accept().await.unwrap().await.unwrap();
        tokio::time::pause();
        std::future::pending::<()>().await
    };
    let error = tokio::select! {
        opened = PresenceWatch::open(&client, &known) => opened.err().unwrap(),
        () = mute => unreachable!(),
    };
    assert!(error.is_unanswered(), "{error}");
    let waited = started.elapsed();
    assert!(waited < Duration::from_secs(5), "{waited:?}");
}

/// An open watch rides out silence that would fail a new one, so a brief outage does not turn the
/// card offline and keep-alives can stay far apart.
#[test]
fn an_open_watch_waits_out_a_long_silence() {
    // Runs only inside `block_on`, so once that returns the host is silent and closes nothing.
    // Shut down instead, it could still say goodbye: the stream's task may end before the network's.
    let hosting = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (vanish, vanished) = tokio::sync::oneshot::channel::<()>();
    let (ready, is_ready) = std::sync::mpsc::channel();
    let host = std::thread::spawn(move || {
        let fixture = hosting.block_on(async {
            let fixture = start_host(FakePlatform::default());
            ready.send(paired(&fixture).await).unwrap();
            vanished.await.unwrap();
            fixture
        });
        (hosting, fixture)
    });
    let (client, known) = is_ready.recv().unwrap();
    let watching = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (mut watch, _) = watching
        .block_on(PresenceWatch::open(&client, &known))
        .unwrap();
    vanish.send(()).unwrap();
    // Kept until the end, since dropping it would close the connection.
    let _frozen = host.join().unwrap();
    let waited = watching.block_on(async {
        tokio::time::pause();
        let started = tokio::time::Instant::now();
        let error = watch.changed().await.err().unwrap();
        assert!(error.is_unanswered(), "{error}");
        started.elapsed()
    });
    // The first unanswered keep-alive restarts the 20 second timeout.
    assert!(
        (Duration::from_secs(19)..Duration::from_secs(27)).contains(&waited),
        "{waited:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_v19_client_works_against_v20_host() {
    use deskstream_proto::control::{
        ClientHello, ClientOpening, HostHello, Presence, decode_body, encode_frame,
    };

    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;

    // 1. Legacy v19 Presence opening succeeds and replies with protocol 19.
    let conn = transport::connect(&client, &known.address, Some(known.fingerprint))
        .await
        .unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    send.write_all(&encode_frame(&ClientOpening::Presence { protocol: 19 }).unwrap())
        .await
        .unwrap();
    let _ = send.finish();
    let body = read_frame(&mut recv).await;
    let presence: Presence = decode_body(&body).unwrap();
    assert_eq!(presence.protocol, 19);
    assert_eq!(presence.host_name, "Test PC");
    conn.close(0u32.into(), b"");

    // 2. Legacy v19 Session opening succeeds and replies with Accepted (protocol 19).
    let conn = transport::connect(&client, &known.address, Some(known.fingerprint))
        .await
        .unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    let hello = ClientHello {
        protocol: 19,
        formats: vec![VideoFormat::H264],
        fit: FIT,
        audio: ClientAudio::default(),
        sharing: Sharing::NONE,
        show: None,
        make: Vec::new(),
        max_bitrate: None,
        requests: SessionRequests::default(),
    };
    send.write_all(&encode_frame(&ClientOpening::Session(hello)).unwrap())
        .await
        .unwrap();
    let body = read_frame(&mut recv).await;
    let reply: HostHello = decode_body(&body).unwrap();
    assert!(matches!(reply, HostHello::Accepted { protocol: 19, .. }));
    conn.close(0u32.into(), b"");
    no_session(&fixture).await;
}

async fn read_frame(recv: &mut quinn::RecvStream) -> Vec<u8> {
    let mut prefix = [0; 4];
    recv.read_exact(&mut prefix).await.unwrap();
    let mut body = vec![0; deskstream_proto::control::frame_len(prefix).unwrap()];
    recv.read_exact(&mut body).await.unwrap();
    body
}

async fn next_connection(endpoint: &quinn::Endpoint) -> quinn::Connection {
    // Retransmitted Initial packets can arrive ahead of the validated retry.
    loop {
        let incoming = endpoint.accept().await.unwrap();
        if incoming.remote_address_validated() {
            return incoming.await.unwrap();
        }
        incoming.retry().unwrap();
    }
}

async fn next_opening(
    endpoint: &quinn::Endpoint,
) -> (
    quinn::Connection,
    quinn::SendStream,
    deskstream_proto::control::ClientOpening,
) {
    use deskstream_proto::control::decode_body;

    let connection = next_connection(endpoint).await;
    let (send, mut recv) = connection.accept_bi().await.unwrap();
    let body = read_frame(&mut recv).await;
    (connection, send, decode_body(&body).unwrap())
}

fn extensible(
    opening: deskstream_proto::control::ClientOpening,
) -> deskstream_proto::control::ExtensibleOpening {
    let deskstream_proto::control::ClientOpening::Extensible(bytes) = opening else {
        panic!("expected an extensible opening");
    };
    deskstream_proto::control::decode_json_body(&bytes).unwrap()
}

async fn peer_close(connection: &quinn::Connection) -> CloseCode {
    let quinn::ConnectionError::ApplicationClosed(close) = connection.closed().await else {
        panic!("expected a peer close code");
    };
    CloseCode::from_u32(close.error_code.into_inner().try_into().unwrap()).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn incompatible_openings_get_a_version_reply_and_mismatch_close() {
    use deskstream_proto::control::{ClientOpening, decode_json_body, encode_frame};
    use serde_json::json;

    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    for mut request in [
        json!({"kind": "presence"}),
        json!({"kind": "session", "formats": [], "fit": FIT}),
        json!({"kind": "pair", "client_name": "Laptop", "spake": []}),
    ] {
        request["min_protocol"] = json!(30);
        request["max_protocol"] = json!(31);
        let opening = ClientOpening::Extensible(serde_json::to_vec(&request).unwrap());
        let conn = transport::connect(&client, &known.address, Some(known.fingerprint))
            .await
            .unwrap();
        let (mut send, mut recv) = conn.open_bi().await.unwrap();
        send.write_all(&encode_frame(&opening).unwrap())
            .await
            .unwrap();
        let body = tokio::time::timeout(WAIT, read_frame(&mut recv))
            .await
            .unwrap();
        let reply: serde_json::Value = decode_json_body(&body).unwrap();
        assert_eq!(reply["protocol"], 0);
        assert_eq!(reply["max_protocol"], deskstream_proto::PROTOCOL_VERSION);
        assert_eq!(
            tokio::time::timeout(WAIT, peer_close(&conn)).await.unwrap(),
            CloseCode::VersionMismatch
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pairing_reconnects_with_v19_after_an_unanswered_opening() {
    use deskstream_proto::control::ExtensibleOpening;

    let fixture = start_host(FakePlatform::default());
    let endpoint =
        transport::host_endpoint(&fixture.host_identity, "127.0.0.1:0".parse().unwrap()).unwrap();
    let address = endpoint.local_addr().unwrap().to_string();
    let client = Identity::generate().unwrap();
    let pin = fixture.host.open_pairing();
    let server = async {
        let (conn, mut send, request) = next_opening(&endpoint).await;
        let ExtensibleOpening::Pair(start) = extensible(request) else {
            panic!("expected pairing")
        };
        assert_eq!(start.host_port, Some(9420));
        // Leave the connection open to observe how the client abandons the first attempt.
        send.finish().unwrap();
        let code = peer_close(&conn).await;
        let host = fixture.host.clone();
        tokio::spawn(async move { host.serve(endpoint).await });
        code
    };
    let (code, result) = tokio::time::timeout(WAIT, async {
        tokio::join!(server, pair(&client, &address, "Laptop", Some(9420), &pin))
    })
    .await
    .unwrap();
    assert_eq!(code, CloseCode::Normal);
    assert_eq!(
        result.unwrap().fingerprint,
        fixture.host_identity.fingerprint()
    );
    let peer = fixture
        .host
        .status()
        .borrow()
        .last_paired
        .clone()
        .unwrap()
        .peer;
    assert_eq!(peer.fingerprint, client.fingerprint());
    // Only the positional v19 request omits the advertised port.
    assert_eq!(peer.host_address, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn v20_client_falls_back_to_unmodified_v19_host() {
    use deskstream_proto::control::{
        ClientOpening, ExtensibleOpening, HostHello, PairReply, Presence, Streaming, encode_frame,
    };

    let host_identity = Identity::generate().unwrap();
    let endpoint =
        transport::host_endpoint(&host_identity, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let address = endpoint.local_addr().unwrap().to_string();
    let known = KnownHost {
        name: "Legacy Mac".into(),
        address,
        fingerprint: host_identity.fingerprint(),
    };
    let client = Identity::generate().unwrap();

    let server = async {
        for _ in 0..3 {
            // A v19 host drops the unknown variant without replying.
            let first = {
                let (_conn, _send, opening) = next_opening(&endpoint).await;
                extensible(opening)
            };
            let (conn, mut send, retry) = next_opening(&endpoint).await;
            let frame = match (first, retry) {
                (ExtensibleOpening::Presence(_), ClientOpening::Presence { protocol: 19 }) => {
                    let presence = Presence {
                        protocol: 19,
                        host_name: "Legacy\u{7}Mac".into(),
                        streaming: Streaming::Nobody,
                        os: Os::MacOs,
                        machine: Some(Machine::Compact),
                        displays: fake_displays(),
                        makes_displays: true,
                    };

                    send.write_all(&encode_frame(&presence).unwrap())
                        .await
                        .unwrap();
                    encode_frame(&Presence {
                        streaming: Streaming::You,
                        ..presence
                    })
                }
                (ExtensibleOpening::Session(_), ClientOpening::Session(hello))
                    if hello.protocol == 19 =>
                {
                    let reply = HostHello::Accepted {
                        protocol: 19,
                        host_name: "Legacy Mac".into(),
                        os: Os::MacOs,
                        stream: StreamInfo {
                            format: VideoFormat::H264,
                            width: 1920,
                            height: 1080,
                            fps: 60,
                            display: DisplayId(1),
                            bitrate: 16_000_000,
                        },
                        audio: HostAudio::default(),
                        sharing: Sharing::NONE,
                        displays: fake_displays(),
                        makes_displays: true,
                        made: Vec::new(),
                    };

                    encode_frame(&reply)
                }
                (ExtensibleOpening::Pair(first), ClientOpening::Pair(start))
                    if start.protocol == 19 =>
                {
                    assert!(
                        start.spake != first.spake,
                        "retry must use fresh pairing state"
                    );
                    encode_frame(&PairReply::Refused(PairRefusal::VersionMismatch))
                }
                _ => panic!("expected a matching v19 retry"),
            }
            .unwrap();
            send.write_all(&frame).await.unwrap();
            assert_eq!(peer_close(&conn).await, CloseCode::Normal);
        }
    };

    let attempts = async {
        let (mut watch, presence) = PresenceWatch::open(&client, &known).await.unwrap();
        assert_eq!(presence.protocol, 19);
        assert_eq!(presence.host_name, "Legacy Mac");
        assert_eq!(watch.changed().await.unwrap().streaming, Streaming::You);
        drop(watch);

        let (session, _incoming) = open_session(&client, &known, options()).await.unwrap();
        assert_eq!(session.host_name, "Legacy Mac");
        session.close();

        let error = pair(
            &client,
            &known.address,
            "Laptop",
            None,
            &deskstream_net::Pin::random(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, NetError::VersionMismatch { host: None }),
            "{error}"
        );
    };
    tokio::time::timeout(WAIT, async { tokio::join!(server, attempts) })
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn future_and_breaking_extensible_peers_negotiate_cleanly() {
    use deskstream_proto::control::{
        ClientOpening, ExtensiblePresence, decode_json_body, encode_frame, encode_json_frame,
    };

    // 1. Future v25 client with unknown JSON fields connects to our v20 host.
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let conn = transport::connect(&client, &known.address, Some(known.fingerprint))
        .await
        .unwrap();
    let (mut send, mut recv) = conn.open_bi().await.unwrap();
    let future_req = br#"{
        "kind": "presence",
        "min_protocol": 20,
        "max_protocol": 25,
        "capabilities": ["mutual-pairing", "hdr"],
        "unknown_future_field": "ignored"
    }"#;
    send.write_all(&encode_frame(&ClientOpening::Extensible(future_req.to_vec())).unwrap())
        .await
        .unwrap();
    let _ = send.finish();
    let body = read_frame(&mut recv).await;
    let reply: ExtensiblePresence = decode_json_body(&body).unwrap();
    assert_eq!(reply.protocol, deskstream_proto::PROTOCOL_VERSION);
    assert_eq!(reply.max_protocol, deskstream_proto::PROTOCOL_VERSION);
    conn.close(0u32.into(), b"");

    // 2. Simulated future breaking v30 host refuses with VersionMismatch without falling back.
    let host_identity = Identity::generate().unwrap();
    let endpoint =
        transport::host_endpoint(&host_identity, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let address = endpoint.local_addr().unwrap().to_string();
    let future_known = KnownHost {
        name: "Future Mac".into(),
        address,
        fingerprint: host_identity.fingerprint(),
    };
    use deskstream_proto::control::{ExtensibleHostHello, ExtensibleOpening, ExtensiblePairReply};
    let server = async {
        for _ in 0..3 {
            let (conn, mut send, opening) = next_opening(&endpoint).await;
            let frame = match extensible(opening) {
                ExtensibleOpening::Presence(_) => encode_json_frame(&ExtensiblePresence {
                    protocol: 0,
                    min_protocol: 30,
                    max_protocol: 30,
                    host_name: "Future Mac".into(),
                    streaming: Streaming::Nobody,
                    os: Os::MacOs,
                    machine: None,
                    displays: Vec::new(),
                    makes_displays: false,
                    capabilities: Vec::new(),
                }),
                ExtensibleOpening::Session(_) => encode_json_frame(&ExtensibleHostHello::Refused {
                    protocol: 30,
                    min_protocol: 30,
                    max_protocol: 30,
                    reason: "incompatible".into(),
                }),
                ExtensibleOpening::Pair(_) => encode_json_frame(&ExtensiblePairReply::Refused {
                    protocol: 0,
                    min_protocol: 30,
                    max_protocol: 30,
                    refusal: PairRefusal::VersionMismatch,
                }),
            }
            .unwrap();
            send.write_all(&frame).await.unwrap();
            send.finish().unwrap();
            assert_eq!(peer_close(&conn).await, CloseCode::Normal);
        }
    };
    let attempts = async {
        let errors = [
            PresenceWatch::open(&client, &future_known)
                .await
                .err()
                .unwrap(),
            open_session(&client, &future_known, options())
                .await
                .err()
                .unwrap(),
            pair(
                &client,
                &future_known.address,
                "Laptop",
                None,
                &deskstream_net::Pin::random(),
            )
            .await
            .unwrap_err(),
        ];
        for error in errors {
            assert!(
                matches!(error, NetError::VersionMismatch { host: Some(30) }),
                "{error}"
            );
        }
    };
    tokio::time::timeout(WAIT, async { tokio::join!(server, attempts) })
        .await
        .unwrap();
}

/// Pushes a packet into `sink` every 5 ms, each captured 5 ms before it is pushed, until the
/// returned flag is set. Also returns when each packet was captured, by sequence number.
fn play_sound(sink: AudioSink) -> (Arc<AtomicBool>, Arc<Mutex<Vec<std::time::Instant>>>) {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    let captures = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&captures);
    std::thread::spawn(move || {
        while !stopped.load(Ordering::Acquire) && !sink.is_closed() {
            let captured_at = std::time::Instant::now() - Duration::from_millis(5);
            captured.lock().unwrap().push(captured_at);
            sink.push(EncodedAudio {
                data: Bytes::from_static(&[1, 2, 3]),
                captured_at,
            });
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    (stop, captures)
}

async fn next_sound(sound: &mut mpsc::Receiver<SoundPacket>) -> SoundPacket {
    tokio::time::timeout(WAIT, sound.recv())
        .await
        .expect("sound in time")
        .expect("sound in the session")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_hosts_sound_reaches_the_client_until_it_mutes() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut sound = incoming.sound;
    assert!(session.audio.sound);
    assert!(fixture.platform.requests.lock().unwrap()[0].audio.sound);
    let sink = fixture.platform.sounds.lock().unwrap()[0].clone();
    let (stop, captures) = play_sound(sink);

    let first = next_sound(&mut sound).await;
    let mut last = first.seq;
    for _ in 0..10 {
        let packet = next_sound(&mut sound).await;
        assert!(packet.seq > last, "loopback keeps packets in order");
        assert_eq!(&packet.data[..], [1, 2, 3]);
        last = packet.seq;
    }
    // Once a pong relates the clocks, each packet says when it was captured on the client's.
    tokio::time::timeout(WAIT, async {
        while next_sound(&mut sound).await.captured_us.is_none() {}
    })
    .await
    .expect("related clocks in time");
    // Both ends share this machine's clock, so a packet says when it was captured, within half
    // the round trip of the best ping the client knew when it converted the time. For a packet
    // captured from here on, that ping was no slower than the latest one now.
    let round_trip_us = session.clock.round_trip_us().unwrap();
    let since = std::time::Instant::now();
    let (packet, captured_at) = loop {
        let packet = next_sound(&mut sound).await;
        let captured_at = captures.lock().unwrap()[packet.seq as usize];
        if captured_at > since {
            break (packet, captured_at);
        }
    };
    let off = packet
        .captured_us
        .unwrap()
        .abs_diff(session.clock.us_at(captured_at) as i64);
    let within = round_trip_us / 2 + 100;
    assert!(off <= within, "captured {off} µs off, more than {within}");

    // Sound the host sent before it heard of the mute still arrives, later on a busy machine.
    session.input.set_sound(false);
    let mut last = packet.seq;
    tokio::time::timeout(WAIT, async {
        while let Ok(Some(packet)) =
            tokio::time::timeout(Duration::from_millis(300), sound.recv()).await
        {
            last = packet.seq;
        }
    })
    .await
    .expect("no sound while muted");

    session.input.set_sound(true);
    let resumed = next_sound(&mut sound).await;
    // The fake makes a packet every 5 ms, so the 300 ms of silence held dozens.
    assert!(
        resumed.seq > last + 20,
        "sound made while muted is skipped, not queued: {last} then {}",
        resumed.seq
    );
    stop.store(true, Ordering::Release);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_takes_no_sound_gets_none() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let mut options = options();
    options.audio.sound = false;
    let (session, incoming) = open_session(&client, &known, options).await.unwrap();
    let mut sound = incoming.sound;
    assert!(!session.audio.sound);
    assert!(
        !fixture.platform.requests.lock().unwrap()[0].audio.sound,
        "the platform is told not to capture"
    );
    let sink = fixture.platform.sounds.lock().unwrap()[0].clone();
    assert!(sink.is_closed(), "nothing would send it");
    // Unmuting cannot start what the session never had.
    session.input.set_sound(true);
    assert!(
        tokio::time::timeout(WAIT, sound.recv())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_cannot_capture_sound_says_so() {
    let platform = FakePlatform {
        audio: HostAudio {
            sound: false,
            microphone: false,
        },
        ..FakePlatform::default()
    };
    let fixture = start_host(platform);
    let (client, known) = paired(&fixture).await;
    let (session, mut incoming) = open_session(&client, &known, options()).await.unwrap();
    assert_eq!(session.audio, HostAudio::default());
    assert!(session.microphone.is_none());
    next_frame(&mut incoming.frames).await;
    assert!(
        tokio::time::timeout(WAIT, incoming.sound.recv())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_microphone_reaches_a_host_that_takes_it() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (session, _incoming) = open_session(&client, &known, options()).await.unwrap();
    assert!(session.audio.microphone);
    let microphone = session.microphone.clone().expect("the host takes it");
    // Packets go once a ping relates the clocks. The first may wait on the host's start, and
    // only a quick one bounds the offset tightly enough to check below.
    tokio::time::timeout(WAIT, async {
        while session.clock.round_trip_us().is_none_or(|us| us > 2_000) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the clocks related in time");
    let captured_at = std::time::Instant::now();
    for _ in 0..5 {
        microphone.send(&[9; 40], captured_at);
    }
    let received = Arc::clone(&fixture.platform.microphone);
    tokio::time::timeout(WAIT, async {
        while received.lock().unwrap().len() < 5 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the microphone in time");
    let mut seqs: Vec<u32> = received.lock().unwrap().iter().map(|p| p.seq).collect();
    seqs.sort_unstable();
    assert_eq!(seqs, [0, 1, 2, 3, 4]);
    for packet in received.lock().unwrap().iter() {
        assert_eq!(packet.data, [9; 40][..]);
        // Both ends share this machine's clock, so the host places the capture where the client
        // made it, within the uncertainty of relating the clocks.
        let off = if packet.captured_at > captured_at {
            packet.captured_at - captured_at
        } else {
            captured_at - packet.captured_at
        };
        assert!(off < Duration::from_millis(10), "off by {off:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_microphone_needs_both_sides() {
    // A client that offers none sends none, even to a host that could take it.
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let mut without = options();
    without.audio.microphone = false;
    let (session, _incoming) = open_session(&client, &known, without).await.unwrap();
    assert!(!session.audio.microphone);
    assert!(session.microphone.is_none());
    assert!(
        !fixture.platform.requests.lock().unwrap()[0]
            .audio
            .microphone
    );

    // A host with nowhere to play it takes none.
    let platform = FakePlatform {
        audio: HostAudio {
            sound: true,
            microphone: false,
        },
        ..FakePlatform::default()
    };
    let fixture = start_host(platform);
    let (client, known) = paired(&fixture).await;
    let (session, _incoming) = open_session(&client, &known, options()).await.unwrap();
    assert_eq!(
        session.audio,
        HostAudio {
            sound: true,
            microphone: false
        }
    );
    assert!(session.microphone.is_none());
}

/// Waits until `check` holds, or fails the test saying `what` did not happen.
async fn eventually(what: &str, check: impl Fn() -> bool) {
    eventually_within(WAIT, what, check).await;
}

async fn eventually_within(limit: Duration, what: &str, check: impl Fn() -> bool) {
    tokio::time::timeout(limit, async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{what} in time"));
}

/// A session where both machines have a clipboard, with `pc` as the client's.
async fn sharing_session(
    host: FakeClipboard,
    pc: &FakeClipboard,
) -> (
    Fixture,
    Identity,
    KnownHost,
    client::ClientSession,
    client::Incoming,
) {
    let fixture = start_host(FakePlatform {
        clipboard: host,
        ..FakePlatform::default()
    });
    let (identity, known) = paired(&fixture).await;
    let options = SessionOptions {
        clipboard: Some(pc.as_dyn()),
        ..options()
    };
    let (session, incoming) = open_session(&identity, &known, options).await.unwrap();
    (fixture, identity, known, session, incoming)
}

#[tokio::test(flavor = "multi_thread")]
async fn copies_reach_the_other_machine_both_ways_and_never_come_back() {
    // Both clipboards copy again what they are given, as clipboard managers do.
    let (mac, pc) = (FakeClipboard::echoing(), FakeClipboard::echoing());
    pc.copy("copied on the PC before connecting");
    mac.copy("copied on the Mac before connecting");
    let (fixture, _identity, _known, session, _incoming) = sharing_session(mac.clone(), &pc).await;
    eventually("the PC's clipboard reaches the Mac at the start", || {
        mac.written() == [Some("copied on the PC before connecting".into())]
    })
    .await;

    mac.copy("from the Mac");
    eventually("a copy on the Mac reaches the PC", || {
        pc.written() == [Some("from the Mac".into())]
    })
    .await;
    pc.copy("from the PC");
    eventually("a copy on the PC reaches the Mac", || {
        mac.written().len() == 2
    })
    .await;
    // A copy echoed back would have arrived by now.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(pc.written(), [Some("from the Mac".into())]);
    assert_eq!(
        mac.written(),
        [
            Some("copied on the PC before connecting".into()),
            Some("from the PC".into())
        ]
    );
    assert_eq!(
        mac.0.written.lock().unwrap()[1],
        text_item("from the PC"),
        "every representation arrives"
    );
    let status = session.sharing.status();
    assert_eq!((status.sent, status.received), (2, 1));
    assert!(status.shared().clipboard);
    session.close();
    no_session(&fixture).await;
    eventually("both clipboards close with the session", || {
        !mac.is_open() && !pc.is_open()
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_image_goes_with_the_text_copied_beside_it() {
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    let (_fixture, _identity, _known, session, _incoming) = sharing_session(mac.clone(), &pc).await;
    eventually("both clipboards open", || mac.is_open() && pc.is_open()).await;
    // Large enough to take many packets, small enough that a debug build decodes it quickly.
    let image = ClipboardItem {
        text: Some("a caption".into()),
        png: Some((0..1 << 20).map(|byte| byte as u8).collect()),
        ..ClipboardItem::default()
    };
    mac.copy_item(image.clone());
    eventually("the image reaches the PC", || {
        pc.written_items() == [image.clone()]
    })
    .await;
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn either_side_can_stop_sharing_mid_session() {
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    let (fixture, identity, _known, session, _incoming) = sharing_session(mac.clone(), &pc).await;
    eventually("both clipboards open", || mac.is_open() && pc.is_open()).await;

    // The Mac stops sharing with this PC.
    assert!(
        fixture
            .host
            .set_sharing(identity.fingerprint(), Sharing::NONE)
            .unwrap()
    );
    eventually("the PC hears the Mac stopped sharing", || {
        !session.sharing.status().theirs.clipboard
    })
    .await;
    eventually("both clipboards close", || !mac.is_open() && !pc.is_open()).await;
    pc.copy("not for the Mac");
    mac.copy("not for the PC");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(mac.written().is_empty() && pc.written().is_empty());
    assert!(
        !fixture.host.paired_clients()[0].share_clipboard,
        "the Mac keeps the setting"
    );

    // On again: the PC sends what it holds, as at the start of a session.
    fixture
        .host
        .set_sharing(identity.fingerprint(), Sharing { clipboard: true })
        .unwrap();
    eventually(
        "the PC's clipboard reaches the Mac when sharing starts again",
        || mac.written() == [Some("not for the Mac".into())],
    )
    .await;
    // The PC counts a copy as the Mac's once the Mac acknowledges all of it.
    eventually("the PC learns the Mac has it", || {
        session.sharing.status().sent == 1
    })
    .await;

    // The PC stops sharing for this session.
    session.sharing.set(Sharing::NONE);
    eventually("the Mac's clipboard closes", || !mac.is_open()).await;
    mac.copy("still not for the PC");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(pc.written().is_empty());

    // On again, twice: the PC's clipboard has not changed since the Mac got it, so the Mac keeps
    // its newer copy; the same thing copied again is a new copy and goes.
    for round in 0..2 {
        if round > 0 {
            session.sharing.set(Sharing::NONE);
            eventually("both clipboards close", || !mac.is_open() && !pc.is_open()).await;
        }
        session.sharing.set(Sharing { clipboard: true });
        eventually("both clipboards open again", || {
            mac.is_open() && pc.is_open()
        })
        .await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(
            mac.written().len(),
            1,
            "an unchanged clipboard was sent again"
        );
    }
    pc.copy("not for the Mac");
    eventually("the same copy made again reaches the Mac", || {
        mac.written().len() == 2
    })
    .await;
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_that_does_not_share_opens_no_clipboard() {
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    pc.copy("private");
    let fixture = start_host(FakePlatform {
        clipboard: mac.clone(),
        ..FakePlatform::default()
    });
    let (identity, known) = paired(&fixture).await;
    let options = SessionOptions {
        clipboard: Some(pc.as_dyn()),
        sharing: Sharing::NONE,
        ..options()
    };
    let (session, mut incoming) = open_session(&identity, &known, options).await.unwrap();
    next_frame(&mut incoming.frames).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!mac.is_open() && !pc.is_open());
    assert!(mac.written().is_empty());
    assert!(session.sharing.status().theirs.clipboard);
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_machine_whose_clipboard_cannot_open_says_it_is_unavailable() {
    let broken = FakeClipboard::default();
    broken.0.broken.store(true, Ordering::Release);
    for clipboard in [None, Some(broken.as_dyn())] {
        let mac = FakeClipboard::default();
        let fixture = start_host(FakePlatform {
            clipboard: mac.clone(),
            ..FakePlatform::default()
        });
        let (identity, known) = paired(&fixture).await;
        let options = SessionOptions {
            clipboard,
            ..options()
        };
        let (session, mut incoming) = open_session(&identity, &known, options).await.unwrap();
        next_frame(&mut incoming.frames).await;
        eventually("the session says the clipboard is unavailable", || {
            session.sharing.status().unavailable
        })
        .await;
        assert_eq!(session.sharing.status().shared(), Sharing::NONE);
        session.close();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_newest_copy_wins() {
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    let (_fixture, _identity, _known, session, _incoming) = sharing_session(mac.clone(), &pc).await;
    eventually("both clipboards open", || mac.is_open() && pc.is_open()).await;
    // Large enough that each is still in flight when the next is copied.
    let big = "x".repeat(4 << 20);
    for index in 0..5 {
        pc.copy(&format!("{index}{big}"));
    }
    eventually_within(BULK_WAIT, "the last copy arrives", || {
        mac.written()
            .last()
            .is_some_and(|text| text.as_deref().is_some_and(|text| text.starts_with('4')))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let last = mac.written().last().cloned().flatten().unwrap();
    assert!(
        last.starts_with('4'),
        "an older copy finished after the newest"
    );
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_too_large_to_share_stays_put() {
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    let (_fixture, _identity, _known, session, _incoming) = sharing_session(mac.clone(), &pc).await;
    eventually("both clipboards open", || mac.is_open() && pc.is_open()).await;
    pc.copy(&"x".repeat(MAX_CLIPBOARD_BYTES));
    eventually_within(BULK_WAIT, "the copy counts as too large", || {
        session.sharing.status().too_large == 1
    })
    .await;
    pc.copy("small");
    eventually("the next copy still goes", || {
        mac.written() == [Some("small".into())]
    })
    .await;
    pc.copy_too_large();
    eventually("a copy the platform found too large counts too", || {
        session.sharing.status().too_large == 2
    })
    .await;
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_made_twice_in_a_row_still_arrives() {
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    let (_fixture, _identity, _known, session, _incoming) = sharing_session(mac.clone(), &pc).await;
    eventually("both clipboards open", || mac.is_open() && pc.is_open()).await;
    // Large enough that the first is still in flight when the second cancels it.
    let big = "x".repeat(8 << 20);
    pc.copy(&big);
    pc.copy(&big);
    eventually_within(BULK_WAIT, "the copy arrives", || mac.written().len() == 1).await;
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_goes_when_sharing_stops_while_the_clipboard_opens() {
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    pc.0.slow.store(true, Ordering::Release);
    pc.copy("copied before connecting");
    let (_fixture, _identity, _known, session, _incoming) = sharing_session(mac.clone(), &pc).await;
    // The PC's clipboard takes 300 ms to open: stop sharing while it does.
    tokio::time::sleep(Duration::from_millis(100)).await;
    session.sharing.set(Sharing::NONE);
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(
        pc.0.open.load(Ordering::Acquire),
        0,
        "the clipboard was not closed"
    );
    assert!(mac.written().is_empty());
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_session_opens_more_than_one_stream() {
    use deskstream_proto::control::ClientOpening;
    let fixture = start_host(FakePlatform::default());
    let (client, _known) = paired(&fixture).await;
    let connection = transport::connect(
        &client,
        &fixture.address,
        Some(fixture.host_identity.fingerprint()),
    )
    .await
    .unwrap();
    let (mut send, _recv) = connection.open_bi().await.unwrap();
    let opening = ClientOpening::Presence {
        protocol: deskstream_proto::PROTOCOL_VERSION,
    };
    send.write_all(&deskstream_proto::control::encode_frame(&opening).unwrap())
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(300), connection.open_bi())
            .await
            .is_err(),
        "a connection watching presence opens one stream"
    );
    connection.close(0u32.into(), b"");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_sent_as_sharing_starts_waits_for_the_clipboard_to_open() {
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    mac.0.slow.store(true, Ordering::Release);
    pc.copy("sent at once");
    let (_fixture, _identity, _known, session, _incoming) = sharing_session(mac.clone(), &pc).await;
    eventually("the copy reaches the Mac once its clipboard opens", || {
        mac.written() == [Some("sent at once".into())]
    })
    .await;
    session.close();
}

/// Collects everything logged, at every level, from every thread.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_log_never_holds_what_was_copied() {
    let captured = Captured::default();
    let writer = captured.clone();
    // Global, so tasks on every thread log here; other tests running meanwhile log here too.
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .init();
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    pc.copy("PC-SECRET-7731");
    let (_fixture, _identity, _known, session, _incoming) = sharing_session(mac.clone(), &pc).await;
    eventually("the PC's copy arrives", || mac.written().len() == 1).await;
    mac.copy("MAC-SECRET-1188");
    eventually("the Mac's copy arrives", || pc.written().len() == 1).await;
    pc.copy(&format!(
        "PC-SECRET-LARGE{}",
        "x".repeat(MAX_CLIPBOARD_BYTES)
    ));
    eventually("the large copy is refused", || {
        session.sharing.status().too_large == 1
    })
    .await;
    // Files, by name and through where they are kept, with one asked for that is not on offer.
    let dir = tempfile::Builder::new()
        .prefix("DIR-SECRET")
        .tempdir()
        .unwrap();
    let file = dir.path().join("FILE-SECRET.txt");
    std::fs::write(&file, "contents").unwrap();
    mac.copy_files(&[&file]);
    eventually("the files reach the PC", || pc.remote_files().is_some()).await;
    let files = pc.remote_files().unwrap();
    assert_eq!(read_file(&files, 0, 0).await.unwrap(), b"contents");
    assert!(read_file(&files, 1, 0).await.is_err());
    session.close();
    let log = String::from_utf8_lossy(&captured.0.lock().unwrap()).into_owned();
    assert!(log.contains("clipboard received"), "the test saw the log");
    assert!(log.contains("file sent"), "the test saw the files' log");
    for secret in ["PC-SECRET", "MAC-SECRET", "DIR-SECRET", "FILE-SECRET"] {
        assert!(!log.contains(secret), "{secret} was logged");
    }
}

/// Waits for the stream to change to show `display`.
async fn shows(session: &client::ClientSession, display: DisplayId) -> StreamInfo {
    let mut stream = session.stream.clone();
    *tokio::time::timeout(WAIT, stream.wait_for(|info| info.display == display))
        .await
        .expect("the stream moves in time")
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_shows_the_display_asked_for_and_switches_between_them() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let options = SessionOptions {
        show: Some(Target::Display(LEFT)),
        ..options()
    };
    let (session, incoming) = open_session(&client, &known, options).await.unwrap();
    let mut frames = incoming.frames;
    let listed: Vec<DisplayId> = session
        .displays
        .borrow()
        .iter()
        .map(|display| display.id)
        .collect();
    assert_eq!(listed, [LEFT, MAIN], "listed left to right");
    assert_eq!(
        fixture.platform.views.lock().unwrap()[0].1.target,
        Some(Target::Display(LEFT))
    );
    assert_eq!(session.stream.borrow().display, LEFT);
    next_frame(&mut frames).await;

    session.input.show(Target::Display(MAIN));
    shows(&session, MAIN).await;
    tokio::time::timeout(WAIT, async {
        while !next_frame(&mut frames).await.keyframe {}
    })
    .await
    .expect("the other display starts with a keyframe");
    session
        .input
        .send(InputEvent::PointerMove { x: 300, y: 400 });
    tokio::time::timeout(WAIT, async {
        loop {
            let placed = fixture.platform.placed.lock().unwrap().clone();
            if placed.contains(&(MAIN, InputEvent::PointerMove { x: 300, y: 400 })) {
                break;
            }
            drop(placed);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("input lands on the display shown");

    session.input.show(Target::Display(LEFT));
    shows(&session, LEFT).await;
    assert!(session.refused.borrow().is_none());
}

/// Waits until input lands where `placed` says.
async fn placed_on(platform: &FakePlatform, display: DisplayId, event: InputEvent) {
    tokio::time::timeout(WAIT, async {
        while !platform.placed.lock().unwrap().contains(&(display, event)) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("input lands on the display its stream shows");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_streams_several_displays_at_once_each_with_its_own_input() {
    // Slow to stop, so a slot opened again right away would overlap its last stream.
    let fixture = start_host(FakePlatform {
        stopping: Duration::from_millis(300),
        ..FakePlatform::default()
    });
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut main_frames = incoming.frames;
    next_frame(&mut main_frames).await;

    let (left, mut left_frames) = session
        .open(1, Some(Target::Display(LEFT)), FIT)
        .await
        .unwrap();
    assert_eq!(left.info.borrow().display, LEFT);
    let first = next_frame(&mut left_frames).await;
    assert!(first.keyframe, "a stream starts with a keyframe");
    assert_eq!(
        first.number,
        first_frame(1),
        "each stream numbers its own frames"
    );
    next_frame(&mut main_frames).await;
    assert_eq!(session.stream.borrow().display, MAIN);

    let over_left = InputEvent::PointerMove { x: 10, y: 20 };
    let over_main = InputEvent::PointerMove { x: 30, y: 40 };
    // One at a time: a move queued behind another is superseded, whichever stream it was over.
    left.input.send(over_left);
    placed_on(&fixture.platform, LEFT, over_left).await;
    session.input.send(over_main);
    placed_on(&fixture.platform, MAIN, over_main).await;

    left.input.show(Target::Display(MAIN));
    let mut moved = left.info.clone();
    tokio::time::timeout(WAIT, moved.wait_for(|info| info.display == MAIN))
        .await
        .expect("the stream moves in time")
        .unwrap();
    assert_eq!(
        session.stream.borrow().display,
        MAIN,
        "the other stream stays"
    );

    drop(left);
    let ended =
        tokio::time::timeout(WAIT, async { while left_frames.recv().await.is_some() {} }).await;
    assert!(ended.is_ok(), "a dropped stream's frames end");
    next_frame(&mut main_frames).await;
    let (_reopened, mut reopened_frames) = session
        .open(1, Some(Target::Display(LEFT)), FIT)
        .await
        .expect("a slot opens again once closed");
    let first = next_frame(&mut reopened_frames).await;
    assert_eq!(
        (first.number, first.keyframe),
        (first_frame(2), true),
        "the new stream's frames come after any of the old one's"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn opening_streams_keeps_to_the_limits() {
    // Each stream would take more than the client's 150 Mbps, so two take most of the 400 Mbps
    // a session may, and the third gets what is left.
    let fixture = start_host(FakePlatform {
        bitrate: 190_000_000,
        unshowable: Some(LEFT),
        ..FakePlatform::default()
    });
    let (client, known) = paired(&fixture).await;
    let capped = SessionOptions {
        max_bitrate: Some(150_000_000),
        ..options()
    };
    let (session, incoming) = open_session(&client, &known, capped).await.unwrap();
    next_frame(&mut { incoming.frames }).await;

    let refused = |opened: Result<(client::ClientStream, Frames), String>| match opened {
        Ok(_) => panic!("opened"),
        Err(reason) => reason,
    };
    let reason = refused(session.open(4, None, FIT).await);
    assert!(reason.contains("streams 0 to 3"), "{reason}");
    let reason = refused(
        session
            .open(1, Some(Target::Display(DisplayId(99))), FIT)
            .await,
    );
    assert!(reason.contains("no display 99"), "{reason}");
    let reason = refused(session.open(1, Some(Target::Display(LEFT)), FIT).await);
    assert!(reason.contains("went away"), "{reason}");

    let _second = session.open(1, None, FIT).await.unwrap();
    let (third, _) = session.open(2, None, FIT).await.unwrap();
    assert_eq!(third.info.borrow().bitrate, 100_000_000);
    let reason = refused(session.open(3, None, FIT).await);
    assert!(reason.contains("take 400 of its 400 Mbps"), "{reason}");
    let asked: Vec<(Slot, Option<u32>)> = fixture
        .platform
        .views
        .lock()
        .unwrap()
        .iter()
        .map(|(slot, view)| (*slot, view.max_bitrate))
        .collect();
    assert_eq!(
        asked,
        [
            (0, Some(150_000_000)),
            (1, Some(150_000_000)),
            (1, Some(150_000_000)),
            (2, Some(100_000_000)),
        ],
        "the client's limit, or what the open streams leave, and nothing past it"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_whose_display_goes_closes_alone() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut main_frames = incoming.frames;
    let (left, mut left_frames) = session
        .open(1, Some(Target::Display(LEFT)), FIT)
        .await
        .unwrap();
    next_frame(&mut left_frames).await;
    fixture.platform.sinks.lock().unwrap()[1].display_gone(LEFT);
    let mut closed = left.closed.clone();
    let reason = tokio::time::timeout(WAIT, closed.wait_for(Option::is_some))
        .await
        .expect("the stream closes in time")
        .unwrap()
        .clone();
    assert!(reason.unwrap().contains("went away"));
    let ended =
        tokio::time::timeout(WAIT, async { while left_frames.recv().await.is_some() {} }).await;
    assert!(ended.is_ok(), "its frames end");
    next_frame(&mut main_frames).await;
    next_frame(&mut main_frames).await;

    // The slot opens again while the closed stream's handle lives on; dropping that handle
    // later leaves the new stream alone.
    let (again, mut again_frames) = session.open(1, None, FIT).await.unwrap();
    drop(left);
    tokio::time::sleep(Duration::from_millis(100)).await;
    for _ in 0..3 {
        next_frame(&mut again_frames).await;
    }
    assert!(again.closed.borrow().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_platform_can_move_a_session_to_the_main_display() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let options = SessionOptions {
        show: Some(Target::Display(LEFT)),
        ..options()
    };
    let (session, incoming) = open_session(&client, &known, options).await.unwrap();
    next_frame(&mut { incoming.frames }).await;
    assert_eq!(session.stream.borrow().display, LEFT);
    fixture.platform.sinks.lock().unwrap()[0]
        .control()
        .show_main();
    shows(&session, MAIN).await;
    assert!(session.refused.borrow().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_platform_can_restart_a_stream_to_apply_a_changed_limit() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    let format = session.stream.borrow().format;
    fixture.platform.sinks.lock().unwrap()[0].control().refit();
    tokio::time::timeout(WAIT, async {
        while fixture.platform.restarts.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the stream restarts");
    assert_eq!(*fixture.platform.restarts.lock().unwrap(), [(format, 1)]);
    let frame = tokio::time::timeout(WAIT, async {
        loop {
            let frame = next_frame(&mut frames).await;
            if frame.keyframe {
                return frame;
            }
        }
    })
    .await
    .expect("the restarted stream sends a keyframe");
    assert!(frame.keyframe);
    assert!(session.refused.borrow().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_display_the_host_does_not_list_is_refused() {
    let fixture = start_host(FakePlatform {
        unshowable: Some(LEFT),
        ..FakePlatform::default()
    });
    let (client, known) = paired(&fixture).await;
    let missing = DisplayId(99);
    let asking = SessionOptions {
        show: Some(Target::Display(missing)),
        ..options()
    };
    let error = open_session(&client, &known, asking).await.err().unwrap();
    assert!(
        matches!(&error, NetError::SessionRefused(reason) if reason.contains("no display 99")),
        "{error}"
    );
    assert!(
        fixture.platform.requests.lock().unwrap().is_empty(),
        "refused before any capture"
    );

    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    let mut refused = session.refused.clone();
    for display in [missing, LEFT] {
        refused.mark_unchanged();
        session.input.show(Target::Display(display));
        tokio::time::timeout(WAIT, refused.changed())
            .await
            .expect("the host says it could not")
            .unwrap();
        assert!(refused.borrow().is_some());
        assert_eq!(session.stream.borrow().display, MAIN, "the stream stays");
    }
    // Still streaming the display it had.
    next_frame(&mut frames).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn display_changes_reach_sessions_and_presence() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (mut watch, presence) = PresenceWatch::open(&client, &known).await.unwrap();
    assert_eq!(presence.displays.len(), 2);
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    next_frame(&mut { incoming.frames }).await;
    assert_eq!(next_streaming(&mut watch).await, Streaming::You);

    let mut fewer = fake_displays();
    fewer.retain(|display| display.id == MAIN);
    fixture.host.set_displays(fewer.clone());
    let mut displays = session.displays.clone();
    tokio::time::timeout(WAIT, displays.wait_for(|listed| *listed == fewer))
        .await
        .expect("the session hears of the change")
        .unwrap();
    let presence = tokio::time::timeout(WAIT, watch.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(presence.displays, fewer);
    assert_eq!(presence.streaming, Streaming::You);
}

/// A display for a 1440p monitor at 120 Hz, at two pixels per point.
const SIZED: VirtualMode = VirtualMode {
    width: 2560,
    height: 1440,
    refresh_hz: 120,
    hidpi: true,
};

/// Waits for the host to refuse the latest ask to show something.
async fn refused(session: &client::ClientSession, ask: Target) -> String {
    let mut refused = session.refused.clone();
    refused.mark_unchanged();
    session.input.show(ask);
    tokio::time::timeout(WAIT, refused.changed())
        .await
        .expect("the host says it could not")
        .unwrap();
    refused.borrow().clone().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_shows_a_display_made_for_it_within_the_limits() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (_watch, presence) = PresenceWatch::open(&client, &known).await.unwrap();
    assert!(presence.makes_displays);

    let huge = VirtualMode {
        width: 4096,
        ..SIZED
    };
    let asking = SessionOptions {
        show: Some(Target::Virtual(huge)),
        ..options()
    };
    let error = open_session(&client, &known, asking).await.err().unwrap();
    assert!(
        matches!(&error, NetError::SessionRefused(reason) if reason.contains("8192x2880")),
        "{error}"
    );
    assert!(fixture.platform.requests.lock().unwrap().is_empty());

    let asking = SessionOptions {
        show: Some(Target::Virtual(SIZED)),
        ..options()
    };
    let (session, incoming) = open_session(&client, &known, asking).await.unwrap();
    let mut frames = incoming.frames;
    assert!(session.makes_displays);
    assert_eq!(session.stream.borrow().display, MADE);
    assert_eq!(*fixture.platform.made.lock().unwrap(), [SIZED]);
    next_frame(&mut frames).await;

    let fast = VirtualMode {
        refresh_hz: 500,
        ..SIZED
    };
    let reason = refused(&session, Target::Virtual(fast)).await;
    assert!(reason.contains("not 500"), "{reason}");
    assert_eq!(session.stream.borrow().display, MADE, "the stream stays");

    session.input.show(Target::Display(MAIN));
    shows(&session, MAIN).await;
    let smaller = VirtualMode {
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        hidpi: false,
    };
    session.input.show(Target::Virtual(smaller));
    shows(&session, MADE).await;
    assert_eq!(*fixture.platform.made.lock().unwrap(), [SIZED, smaller]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_cannot_make_displays_refuses_them() {
    let fixture = start_host(FakePlatform {
        makes_displays: false,
        ..FakePlatform::default()
    });
    let (client, known) = paired(&fixture).await;
    let (_watch, presence) = PresenceWatch::open(&client, &known).await.unwrap();
    assert!(!presence.makes_displays);

    let asking = SessionOptions {
        show: Some(Target::Virtual(SIZED)),
        ..options()
    };
    let error = open_session(&client, &known, asking).await.err().unwrap();
    assert!(
        matches!(&error, NetError::SessionRefused(reason) if reason.contains("cannot make")),
        "{error}"
    );

    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    next_frame(&mut { incoming.frames }).await;
    assert!(!session.makes_displays);
    let reason = refused(&session, Target::Virtual(SIZED)).await;
    assert!(reason.contains("cannot make"), "{reason}");
    assert_eq!(session.stream.borrow().display, MAIN);
    assert!(fixture.platform.made.lock().unwrap().is_empty());
}

/// A file of `len` bytes, each saying where it is.
fn patterned(path: &std::path::Path, len: usize) -> Vec<u8> {
    let bytes: Vec<u8> = (0..len).map(|at| (at % 251) as u8).collect();
    std::fs::write(path, &bytes).unwrap();
    bytes
}

/// Reads the file at `index` of the copy `files` lists, from `offset`, as a paste does.
async fn read_file(
    files: &Arc<dyn RemoteFiles>,
    index: u32,
    offset: u64,
) -> std::io::Result<Vec<u8>> {
    let files = Arc::clone(files);
    on_a_thread(move || {
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut files.open(index, offset), &mut bytes).map(|_| bytes)
    })
    .await
}

/// Runs `work` on a thread outside the runtime, as Windows serves a paste.
async fn on_a_thread<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, result) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = done.send(work());
    });
    result.await.unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn files_copied_on_the_mac_are_read_on_the_pc_as_a_paste_asks() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("Trip");
    std::fs::create_dir(&folder).unwrap();
    std::fs::write(folder.join("notes.txt"), "hello").unwrap();
    let big = patterned(&dir.path().join("big.bin"), 20 << 20);
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    let (_fixture, _identity, _known, session, _incoming) = sharing_session(mac.clone(), &pc).await;
    eventually("both clipboards open", || mac.is_open() && pc.is_open()).await;

    mac.copy_files(&[&folder, &dir.path().join("big.bin")]);
    eventually("the list reaches the PC", || pc.written_items().len() == 1).await;
    let item = pc.written_items().remove(0);
    assert_eq!(item.text.as_deref(), Some("names"));
    let files = pc.remote_files().unwrap();
    let listed: Vec<(String, u64, bool)> = files
        .entries()
        .iter()
        .map(|entry| (entry.path.clone(), entry.size, entry.folder))
        .collect();
    assert_eq!(
        listed,
        [
            ("Trip".to_owned(), 0, true),
            ("Trip/notes.txt".to_owned(), 5, false),
            ("big.bin".to_owned(), 20 << 20, false),
        ]
    );

    assert_eq!(read_file(&files, 1, 0).await.unwrap(), b"hello");
    assert!(read_file(&files, 2, 0).await.unwrap() == big);
    assert!(read_file(&files, 2, 1000).await.unwrap() == big[1000..]);
    // A file written to while a paste reads it fails the paste before its last byte, even at
    // the same size.
    let path = dir.path().join("big.bin");
    let reading = Arc::clone(&files);
    let pasted = on_a_thread(move || {
        let mut reader = reading.open(2, 0);
        std::io::Read::read_exact(&mut reader, &mut [0]).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(std::time::SystemTime::now() + Duration::from_secs(60))
            .unwrap();
        std::io::Read::read_exact(&mut reader, &mut vec![0; (20 << 20) - 1])
    })
    .await;
    assert_eq!(pasted.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    // A folder, or past the end of the list or of a file, is no file to read.
    assert!(read_file(&files, 0, 0).await.is_err());
    assert!(read_file(&files, 3, 0).await.is_err());
    assert!(read_file(&files, 1, 6).await.is_err());

    std::fs::write(folder.join("notes.txt"), "changed since").unwrap();
    let changed = read_file(&files, 1, 0).await.unwrap_err();
    assert_eq!(changed.kind(), std::io::ErrorKind::NotFound);

    // Another file with the same name and size is another copy, though its list is the same,
    // and it takes the place of the one on offer.
    let (first, second) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut offers = Vec::new();
    for (count, dir, text) in [(2, &first, "first"), (3, &second, "other")] {
        std::fs::write(dir.path().join("a.txt"), text).unwrap();
        mac.copy_files(&[&dir.path().join("a.txt")]);
        eventually("the copy reaches the PC", || pc.written().len() == count).await;
        offers.push(pc.remote_files().unwrap());
    }
    assert_eq!(read_file(&offers[1], 0, 0).await.unwrap(), b"other");
    assert!(read_file(&offers[0], 0, 0).await.is_err());
    // A link put in a copied file's place is not followed, even to a file that looks the same.
    #[cfg(unix)]
    {
        let copied = second.path().join("a.txt");
        let lookalike = dir.path().join("SECRET.txt");
        std::fs::write(&lookalike, "fives").unwrap();
        let modified = std::fs::metadata(&copied).unwrap().modified().unwrap();
        std::fs::File::options()
            .write(true)
            .open(&lookalike)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        std::fs::remove_file(&copied).unwrap();
        std::os::unix::fs::symlink(&lookalike, &copied).unwrap();
        assert!(read_file(&offers[1], 0, 0).await.is_err());
    }
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paste_stops_for_good_when_sharing_stops() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.bin");
    patterned(&path, 20 << 20);
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    let (fixture, identity, _known, session, _incoming) = sharing_session(mac.clone(), &pc).await;
    // Each side in turn stops sharing and starts again at once, while a paste waits: too soon
    // for anything watching the setting to see it off.
    let toggles: [Box<dyn Fn(bool)>; 2] = [
        Box::new(|clipboard| {
            fixture
                .host
                .set_sharing(identity.fingerprint(), Sharing { clipboard })
                .unwrap();
        }),
        Box::new(|clipboard| session.sharing.set(Sharing { clipboard })),
    ];
    for toggle in &toggles {
        // A copy made while the last round's toggle still settles is not shared, or is shared and
        // then revoked, as on a real machine. So the Mac copies again if the PC does not have it
        // after a second or cannot paste it. Not sooner: a later copy takes the place of the one
        // pasted. A paste takes a byte, so the Mac sends what credit allows and waits for more.
        let pasted = async {
            loop {
                let before = pc.written().len();
                mac.copy_files(&[&path]);
                let arrived = async {
                    while pc.written().len() <= before {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                };
                if tokio::time::timeout(Duration::from_secs(1), arrived)
                    .await
                    .is_err()
                {
                    continue;
                }
                let files = pc.remote_files().unwrap();
                let started = on_a_thread(move || {
                    let mut reader = files.open(0, 0);
                    std::io::Read::read_exact(&mut reader, &mut [0]).map(|()| reader)
                })
                .await;
                if let Ok(reader) = started {
                    break reader;
                }
            }
        };
        let mut reader = tokio::time::timeout(BULK_WAIT, pasted)
            .await
            .expect("a paste starts in time");
        toggle(false);
        toggle(true);
        let rest = on_a_thread(move || {
            std::io::Read::read_exact(&mut reader, &mut vec![0; (20 << 20) - 1])
        })
        .await;
        assert!(rest.is_err(), "the file kept coming after sharing stopped");
    }
    session.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn pastes_that_stall_never_hold_up_the_video() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.bin");
    patterned(&path, 64 << 20);
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    let (_fixture, _identity, _known, session, incoming) = sharing_session(mac.clone(), &pc).await;
    let arrived = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&arrived);
    let mut frames = incoming.frames;
    tokio::spawn(async move {
        while frames.recv().await.is_some() {
            count.fetch_add(1, Ordering::AcqRel);
        }
    });
    eventually("both clipboards open", || mac.is_open() && pc.is_open()).await;
    mac.copy_files(&[&path]);
    eventually("the list reaches the PC", || pc.remote_files().is_some()).await;

    // As many pastes as may run at once each take a byte and stop, as a paste to a stalled
    // disk would. Without credit, each could fill its stream's window, and together the
    // connection's, which video needs. So could the credit of all those that wait for a turn.
    let files = pc.remote_files().unwrap();
    let readers = tokio::task::spawn_blocking(move || {
        let mut readers: Vec<_> = (0..MAX_TRANSFERS)
            .map(|_| {
                let mut reader = files.open(0, 0);
                std::io::Read::read_exact(&mut reader, &mut [0]).unwrap();
                reader
            })
            .collect();
        readers.extend((0..MAX_SMALL_FILES).map(|_| files.open(0, 0)));
        readers
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    // A busy machine can take seconds to work through what the pastes were sent, and video waits
    // behind it. Video without room never goes on while the pastes are held.
    let before = arrived.load(Ordering::Acquire);
    eventually_within(BULK_WAIT, "video goes on beside the pastes", || {
        arrived.load(Ordering::Acquire) > before + 50
    })
    .await;
    drop(readers);
    session.close();
}

/// A Mac host that keeps files the PC sends in `folder`, up to `largest` bytes at once, and a PC
/// session sharing with it.
async fn delivering_session(
    mac: FakeClipboard,
    pc: &FakeClipboard,
    folder: &std::path::Path,
    largest: u64,
) -> (Fixture, Identity, client::ClientSession, client::Incoming) {
    let fixture = start_host(FakePlatform {
        clipboard: mac.clone(),
        received: Some(ReceivedFiles {
            folder: folder.to_path_buf(),
            largest,
        }),
        ..FakePlatform::default()
    });
    let (identity, known) = paired(&fixture).await;
    let options = SessionOptions {
        clipboard: Some(pc.as_dyn()),
        ..options()
    };
    let (session, incoming) = open_session(&identity, &known, options).await.unwrap();
    eventually("both clipboards open", || mac.is_open() && pc.is_open()).await;
    (fixture, identity, session, incoming)
}

/// How sending files ended the `count`th time.
async fn files_sent(session: &client::ClientSession, count: u32) -> FilesOutcome {
    let mut status = session.sharing.watch();
    let ended = status.wait_for(|status| status.files_sent >= count);
    let status = tokio::time::timeout(BULK_WAIT, ended)
        .await
        .expect("sending files ends")
        .unwrap();
    status.last_sent.unwrap()
}

/// Sends `path`, and once the host has written some of it calls `cut`, then says how sending
/// ended and the host stopped writing. A loaded machine can let the whole file through before the
/// cut; it is then taken away, `uncut` undoes what `cut` did, and the file goes again.
async fn send_and_cut(
    host: &Host,
    session: &client::ClientSession,
    path: &std::path::Path,
    kept: &std::path::Path,
    sent: &mut u32,
    cut: impl Fn(),
    uncut: impl AsyncFn(),
) -> FilesOutcome {
    loop {
        session.sharing.send_files(vec![path.to_path_buf()]);
        *sent += 1;
        let count = *sent;
        let mut status = session.sharing.watch();
        let started = status.wait_for(|status| {
            status.files_sent >= count || status.sending.is_some_and(|sent| sent.done > 0)
        });
        tokio::time::timeout(BULK_WAIT, started)
            .await
            .expect("the files start arriving")
            .unwrap();
        cut();
        let outcome = files_sent(session, count).await;
        // The PC can decide first.
        eventually("the host stops receiving", || {
            let status = host.share_status();
            status.is_some_and(|status| status.receiving.is_none())
        })
        .await;
        if !kept.exists() {
            return outcome;
        }
        std::fs::remove_file(kept).unwrap();
        uncut().await;
    }
}

fn unfinished(folder: &std::path::Path) -> Vec<std::path::PathBuf> {
    match std::fs::read_dir(folder.join(".deskstream-partial")) {
        Ok(entries) => entries.map(|entry| entry.unwrap().path()).collect(),
        Err(_) => Vec::new(),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn files_sent_from_the_pc_are_kept_on_the_mac_and_put_on_its_clipboard() {
    let sent = tempfile::tempdir().unwrap();
    let trip = sent.path().join("Trip");
    std::fs::create_dir_all(trip.join("Day 1")).unwrap();
    let notes = trip.join("notes.txt");
    std::fs::write(&notes, "hello").unwrap();
    let then = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let file = std::fs::File::options().write(true).open(&notes).unwrap();
    file.set_modified(then).unwrap();
    let photo = patterned(&trip.join("Day 1/photo.jpg"), 3 << 20);
    std::fs::write(sent.path().join("empty.txt"), "").unwrap();
    let kept = tempfile::tempdir().unwrap();
    let folder = kept.path().join("deskstream");
    // A file by that name is already there, and stays.
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join("empty.txt"), "mine").unwrap();
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    let (_fixture, _identity, session, _incoming) =
        delivering_session(mac.clone(), &pc, &folder, 1 << 30).await;

    session
        .sharing
        .send_files(vec![trip, sent.path().join("empty.txt")]);
    let delivered = FilesOutcome::Delivered {
        files: 3,
        pasteable: true,
        left_out: 0,
    };
    assert_eq!(files_sent(&session, 1).await, delivered);
    assert_eq!(
        std::fs::read(folder.join("Trip/notes.txt")).unwrap(),
        b"hello"
    );
    let kept_notes = std::fs::metadata(folder.join("Trip/notes.txt")).unwrap();
    assert_eq!(kept_notes.modified().unwrap(), then);
    assert!(std::fs::read(folder.join("Trip/Day 1/photo.jpg")).unwrap() == photo);
    assert_eq!(std::fs::read(folder.join("empty.txt")).unwrap(), b"mine");
    assert_eq!(std::fs::read(folder.join("empty 2.txt")).unwrap(), b"");
    // A file is marked before it is linked into place, which keeps the mark.
    let marked = mac.0.marked.lock().unwrap().clone();
    let (parts, mut folders): (Vec<_>, Vec<_>) = marked
        .into_iter()
        .partition(|path| path.starts_with(folder.join(".deskstream-partial")));
    folders.sort();
    assert_eq!(folders, [folder.join("Trip"), folder.join("Trip/Day 1")]);
    assert_eq!(parts.len(), 3);
    // On the Mac's clipboard before the PC heard they were delivered.
    assert_eq!(
        mac.0.written_files.lock().unwrap()[0],
        [folder.join("Trip"), folder.join("empty 2.txt")]
    );
    assert!(unfinished(&folder).is_empty());
    assert_eq!(session.sharing.status().sending, None);
}

#[tokio::test(flavor = "multi_thread")]
async fn small_files_keep_their_order_and_contents_across_name_collisions() {
    let sent = tempfile::tempdir().unwrap();
    let kept = tempfile::tempdir().unwrap();
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    let (_fixture, _identity, session, _incoming) =
        delivering_session(mac.clone(), &pc, kept.path(), 1 << 30).await;
    // More than are asked for at once, then a folder with a name of theirs, and more in it.
    let mut paths = Vec::new();
    let mut expected = Vec::new();
    for i in 0..50 {
        let dir = sent.path().join(i.to_string());
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join(format!("note-{}.txt", i % 2));
        std::fs::write(&file, [i as u8; 4096]).unwrap();
        paths.push(file);
        expected.push(match i / 2 {
            0 => format!("note-{i}.txt"),
            n => format!("note-{} {}.txt", i % 2, n + 1),
        });
    }
    let folder = sent.path().join("note-0.txt");
    std::fs::create_dir(&folder).unwrap();
    for i in 0..50 {
        std::fs::write(folder.join(format!("{i:02}")), [i as u8; 100]).unwrap();
    }
    paths.insert(40, folder);
    expected.insert(40, "note-0.txt 2".to_owned());
    session.sharing.send_files(paths);
    assert_eq!(
        files_sent(&session, 1).await,
        FilesOutcome::Delivered {
            files: 100,
            pasteable: true,
            left_out: 0
        }
    );
    let written = mac.0.written_files.lock().unwrap()[0].clone();
    let expected: Vec<_> = expected.iter().map(|name| kept.path().join(name)).collect();
    assert_eq!(written, expected);
    let files = written.iter().filter(|path| path.is_file());
    for (index, path) in files.enumerate() {
        assert_eq!(std::fs::read(path).unwrap(), vec![index as u8; 4096]);
    }
    for i in 0..50 {
        let held = std::fs::read(expected[40].join(format!("{i:02}"))).unwrap();
        assert_eq!(held, [i as u8; 100]);
    }
    assert_eq!(mac.0.marked.lock().unwrap().len(), 101);
    assert!(unfinished(kept.path()).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_small_file_left_unfinished_continues_among_others_asked_for_ahead() {
    let sent = tempfile::tempdir().unwrap();
    let kept = tempfile::tempdir().unwrap();
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    let (_fixture, _identity, session, _incoming) =
        delivering_session(mac.clone(), &pc, kept.path(), 1 << 30).await;
    let paths: Vec<_> = (0..10)
        .map(|i| sent.path().join(format!("{i}.bin")))
        .collect();
    for path in &paths {
        patterned(path, 5000);
    }
    mac.0.marking_fails.store(true, Ordering::Release);
    session.sharing.send_files(vec![paths[4].clone()]);
    let failed = FilesOutcome::Refused(DeliveryRefusal::Failed);
    assert_eq!(files_sent(&session, 1).await, failed);
    // Cut short and changed, so what is kept shows it was continued rather than sent again.
    let part = unfinished(kept.path()).remove(0);
    std::fs::write(&part, [7; 1000]).unwrap();
    mac.0.marking_fails.store(false, Ordering::Release);

    session.sharing.send_files(paths.clone());
    let delivered = FilesOutcome::Delivered {
        files: 10,
        pasteable: true,
        left_out: 0,
    };
    assert_eq!(files_sent(&session, 2).await, delivered);
    for (index, path) in paths.iter().enumerate() {
        let mut expected = std::fs::read(path).unwrap();
        if index == 4 {
            expected[..1000].fill(7);
        }
        let held = std::fs::read(kept.path().join(path.file_name().unwrap())).unwrap();
        assert!(held == expected, "file {index}");
    }
    assert!(unfinished(kept.path()).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_waits_for_the_file_being_kept_and_leaves_no_other() {
    let sent = tempfile::tempdir().unwrap();
    let kept = tempfile::tempdir().unwrap();
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    let (fixture, _identity, session, _incoming) =
        delivering_session(mac.clone(), &pc, kept.path(), 1 << 30).await;
    let paths: Vec<_> = (0..50)
        .map(|i| sent.path().join(format!("{i:02}.txt")))
        .collect();
    for path in &paths {
        std::fs::write(path, "small").unwrap();
    }
    let receiving = || {
        let status = fixture.host.share_status();
        status.is_some_and(|status| status.receiving.is_some())
    };
    {
        let marking = Arc::clone(&mac.0);
        let (hold, held) = std::sync::mpsc::channel::<()>();
        // Held on a thread of its own, as the test waits meanwhile.
        let holding = std::thread::spawn(move || {
            let _marking = marking.marking.lock().unwrap();
            let _ = held.recv();
        });
        eventually("marking is held", || mac.0.marking.try_lock().is_err()).await;
        session.sharing.send_files(paths);
        eventually("the first file is being marked", || {
            mac.0.marking_begun.load(Ordering::Acquire) == 1
        })
        .await;
        session.sharing.cancel_files();
        assert_eq!(files_sent(&session, 1).await, FilesOutcome::Cancelled);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(receiving(), "the delivery ended before its last file did");
        drop(hold);
        holding.join().unwrap();
    }
    eventually("the Mac stops receiving", || !receiving()).await;
    assert!(unfinished(kept.path()).is_empty());
    let names: Vec<_> = std::fs::read_dir(kept.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name != ".deskstream-partial")
        .collect();
    assert_eq!(names, ["00.txt"], "the file being kept, whole");
    assert_eq!(std::fs::read(kept.path().join("00.txt")).unwrap(), b"small");
    assert_eq!(mac.0.marked.lock().unwrap().len(), 1);
}

/// A paired PC in session that speaks the protocol by hand, to see what the host asks of it and
/// answer as it likes.
struct PcByHand {
    connection: quinn::Connection,
    _control: (quinn::SendStream, quinn::RecvStream),
}

/// A file the host asked a [`PcByHand`] for.
struct Asked {
    index: u32,
    send: quinn::SendStream,
    recv: quinn::RecvStream,
}

impl Asked {
    /// Sends `bytes` once the host grants credit, as a PC does. Any sooner, and dropping the
    /// stream could stop the host as it grants it, which fails the file.
    async fn answer(mut self, bytes: &[u8]) {
        next_message::<u32>(&mut self.recv).await.unwrap();
        self.send.write_all(bytes).await.unwrap();
        self.send.finish().unwrap();
    }

    /// Waits for the host to want no more of it, or to have it whole.
    async fn settled(&self) -> Option<quinn::VarInt> {
        tokio::time::timeout(BULK_WAIT, self.send.stopped())
            .await
            .expect("the host lets go of a file it asked for")
            .unwrap()
    }
}

async fn send_frame<T: serde::Serialize>(send: &mut quinn::SendStream, message: &T) {
    let frame = deskstream_proto::control::encode_frame(message).unwrap();
    send.write_all(&frame).await.unwrap();
}

/// The next message on `recv`, or None when the other side ended or reset it.
async fn next_message<T: serde::de::DeserializeOwned>(recv: &mut quinn::RecvStream) -> Option<T> {
    let mut prefix = [0; 4];
    recv.read_exact(&mut prefix).await.ok()?;
    let mut body = vec![0; deskstream_proto::control::frame_len(prefix).unwrap()];
    recv.read_exact(&mut body).await.ok()?;
    Some(deskstream_proto::control::decode_body(&body).unwrap())
}

impl PcByHand {
    /// Starts a session in which the host may open `streams` transfer streams.
    async fn start(fixture: &Fixture, identity: &Identity, streams: u32) -> Self {
        use deskstream_proto::control::{ClientHello, ClientOpening, HostHello};
        let fingerprint = fixture.host_identity.fingerprint();
        let connection = transport::connect(identity, &fixture.address, Some(fingerprint))
            .await
            .unwrap();
        connection.set_max_concurrent_bi_streams(streams.into());
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        let hello = ClientHello {
            protocol: 19,
            formats: vec![VideoFormat::H264],
            fit: FIT,
            audio: ClientAudio::default(),
            sharing: Sharing { clipboard: true },
            show: None,
            make: Vec::new(),
            max_bitrate: None,
            requests: SessionRequests::default(),
        };
        send_frame(&mut send, &ClientOpening::Session(hello)).await;
        let reply = next_message::<HostHello>(&mut recv).await;
        assert!(matches!(reply, Some(HostHello::Accepted { .. })));
        let video = connection.clone();
        tokio::spawn(async move { while video.accept_uni().await.is_ok() {} });
        eventually("the host's clipboard opens", || {
            fixture.platform.clipboard.is_open()
        })
        .await;
        Self {
            connection,
            _control: (send, recv),
        }
    }

    /// Opens a transfer stream with `opening`, then `bytes`, and ends its half.
    async fn transfer(
        &self,
        opening: &TransferOpening,
        bytes: &[u8],
    ) -> (quinn::SendStream, quinn::RecvStream) {
        let (mut send, recv) = self.connection.open_bi().await.unwrap();
        send_frame(&mut send, opening).await;
        send.write_all(bytes).await.unwrap();
        send.finish().unwrap();
        (send, recv)
    }

    /// Asks the host to keep `entries`; it answers on what this returns.
    async fn deliver(&self, seq: u64, entries: &[FileEntry]) -> quinn::RecvStream {
        let list = postcard::to_stdvec(entries).unwrap();
        let len = list.len() as u32;
        let opening = TransferOpening::Delivery { seq, len };
        self.transfer(&opening, &list).await.1
    }

    /// Copies `entries`, and gives what a paste on the host reads them with.
    async fn copy(
        &self,
        host: &FakeClipboard,
        seq: u64,
        entries: Vec<FileEntry>,
    ) -> Arc<dyn RemoteFiles> {
        let item = ClipboardItem {
            files: Some(entries),
            ..ClipboardItem::default()
        };
        let item = postcard::to_stdvec(&item).unwrap();
        let len = item.len() as u32;
        self.transfer(&TransferOpening::Clipboard { seq, len }, &item)
            .await;
        eventually("the copy reaches the host", || {
            host.remote_files().is_some()
        })
        .await;
        host.remote_files().unwrap()
    }

    /// Every file the host asks for until it asks for no more.
    async fn asked(&self) -> Vec<Asked> {
        let mut asked = Vec::new();
        // The first may take a while on a busy machine.
        let mut quiet = WAIT;
        while let Ok(streams) = tokio::time::timeout(quiet, self.connection.accept_bi()).await {
            let (send, mut recv) = streams.unwrap();
            let opening = next_message::<TransferOpening>(&mut recv).await;
            let Some(TransferOpening::File { index, .. }) = opening else {
                panic!("expected a file to be asked for, not {opening:?}");
            };
            asked.push(Asked { index, send, recv });
            quiet = Duration::from_millis(300);
        }
        asked
    }
}

fn indices(asked: &[Asked]) -> Vec<u32> {
    let mut indices: Vec<u32> = asked.iter().map(|asked| asked.index).collect();
    indices.sort_unstable();
    indices
}

/// `count` files of `size` bytes.
fn files_listed(count: u32, size: u64) -> Vec<FileEntry> {
    (0..count)
        .map(|index| FileEntry {
            path: format!("{index:03}"),
            size,
            folder: false,
            modified: Some(u64::from(index)),
        })
        .collect()
}

/// A Mac that keeps what it is sent in `folder`, with a PC paired with it.
async fn keeping_host(folder: &std::path::Path) -> (Fixture, Identity) {
    let fixture = start_host(FakePlatform {
        received: Some(ReceivedFiles {
            folder: folder.to_path_buf(),
            largest: 1 << 30,
        }),
        ..FakePlatform::default()
    });
    let (identity, _) = paired(&fixture).await;
    (fixture, identity)
}

/// The last thing the host says of a delivery.
async fn last_reply(replies: &mut quinn::RecvStream) -> Option<DeliveryReply> {
    let mut last = None;
    while let Some(reply) = tokio::time::timeout(BULK_WAIT, next_message(replies))
        .await
        .expect("the delivery ends")
    {
        last = Some(reply);
    }
    last
}

#[tokio::test(flavor = "multi_thread")]
async fn a_delivery_asks_for_small_files_ahead_up_to_the_limit() {
    // A PC that allows any number, one as this version is, and one from before files were asked
    // for ahead.
    for (streams, at_once) in [
        (100, 1 + MAX_SMALL_FILES),
        (MAX_TRANSFER_STREAMS, 1 + MAX_SMALL_FILES),
        (4, 4),
    ] {
        let kept = tempfile::tempdir().unwrap();
        let (fixture, identity) = keeping_host(kept.path()).await;
        let pc = PcByHand::start(&fixture, &identity, streams).await;
        let mut replies = pc.deliver(1, &files_listed(60, 1000)).await;
        let mut asked = pc.asked().await;
        assert_eq!(asked.len(), at_once as usize);
        // Those that wait for a stream may overtake each other.
        if streams >= MAX_TRANSFER_STREAMS {
            assert_eq!(indices(&asked), Vec::from_iter(0..at_once));
        }
        // Answered last first, and each as soon as it is asked for after that.
        let answering = async {
            loop {
                while let Some(next) = asked.pop() {
                    let bytes = [next.index as u8; 1000];
                    next.answer(&bytes).await;
                }
                let (send, mut recv) = pc.connection.accept_bi().await.unwrap();
                let opening = next_message::<TransferOpening>(&mut recv).await;
                let Some(TransferOpening::File { index, .. }) = opening else {
                    panic!("expected a file to be asked for, not {opening:?}");
                };
                asked.push(Asked { index, send, recv });
            }
        };
        let last = tokio::select! {
            last = last_reply(&mut replies) => last,
            () = answering => None,
        };
        assert_eq!(last, Some(DeliveryReply::Delivered { pasteable: true }));
        let written = fixture.platform.clipboard.0.written_files.lock().unwrap()[0].clone();
        assert_eq!(written.len(), 60);
        for (index, path) in written.iter().enumerate() {
            assert_eq!(*path, kept.path().join(format!("{index:03}")));
            assert_eq!(std::fs::read(path).unwrap(), [index as u8; 1000]);
        }
        assert!(unfinished(kept.path()).is_empty());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_delivery_stops_every_file_it_asked_for() {
    let kept = tempfile::tempdir().unwrap();
    let (fixture, identity) = keeping_host(kept.path()).await;
    let pc = PcByHand::start(&fixture, &identity, MAX_TRANSFER_STREAMS).await;
    let mut replies = pc.deliver(1, &files_listed(60, 1000)).await;
    let mut asked = pc.asked().await;
    asked.sort_by_key(|asked| asked.index);
    // The first is kept, and the third waits for the second.
    let mut waiting = asked.split_off(1);
    asked.remove(0).answer(&[0; 1000]).await;
    waiting.remove(1).answer(&[2; 1000]).await;
    let first = kept.path().join("000");
    eventually("the first file is kept", || first.exists()).await;
    replies
        .stop((TransferCode::Cancelled as u32).into())
        .unwrap();
    for asked in waiting {
        assert!(asked.settled().await.is_some(), "file {}", asked.index);
    }
    eventually("nothing unfinished is left", || {
        unfinished(kept.path()).is_empty()
    })
    .await;
    assert!(!kept.path().join("001").exists());
    assert!(!kept.path().join("002").exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_list_out_of_order_or_a_file_longer_than_listed_is_refused() {
    let kept = tempfile::tempdir().unwrap();
    let (fixture, identity) = keeping_host(kept.path()).await;
    let pc = PcByHand::start(&fixture, &identity, MAX_TRANSFER_STREAMS).await;
    let refused = Some(DeliveryReply::Refused(DeliveryRefusal::Failed));

    // A file listed before its folder is noticed before any file is asked for.
    let mut entries = files_listed(3, 10);
    entries[2].path = "Trip/002".to_owned();
    entries.push(FileEntry {
        path: "Trip".to_owned(),
        size: 0,
        folder: true,
        modified: None,
    });
    let mut replies = pc.deliver(1, &entries).await;
    tokio::select! {
        last = last_reply(&mut replies) => assert_eq!(last, refused),
        _ = pc.connection.accept_bi() => panic!("a file was asked for"),
    }

    let mut replies = pc.deliver(2, &files_listed(3, 10)).await;
    let mut asked = pc.asked().await;
    let first = asked.iter().position(|asked| asked.index == 0).unwrap();
    // The host lets go of the others as soon as it refuses this one.
    asked.swap_remove(first).answer(&[0; 11]).await;
    assert_eq!(last_reply(&mut replies).await, refused);
    let names: Vec<_> = std::fs::read_dir(kept.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(names, [".deskstream-partial"]);
    assert!(unfinished(kept.path()).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paste_reads_ahead_only_in_order_while_it_reads_and_sharing_lasts() {
    let kept = tempfile::tempdir().unwrap();
    let (fixture, identity) = keeping_host(kept.path()).await;
    let pc = PcByHand::start(&fixture, &identity, 100).await;
    let mac = &fixture.platform.clipboard;
    let files = pc.copy(mac, 1, files_listed(100, 10)).await;

    let first = files.open(0, 0);
    let asked = pc.asked().await;
    assert_eq!(indices(&asked), Vec::from_iter(0..1 + MAX_SMALL_FILES));
    // A file from elsewhere in the list lets the others go, and says nothing of what follows it.
    let elsewhere = files.open(50, 0);
    for asked in asked.iter().filter(|asked| asked.index > 0) {
        assert!(asked.settled().await.is_some(), "file {}", asked.index);
    }
    assert_eq!(indices(&pc.asked().await), [50]);
    drop((first, elsewhere, asked));

    // Read on from there, it asks ahead again, and lets go once nothing is read.
    let next = files.open(51, 0);
    let asked = pc.asked().await;
    assert_eq!(indices(&asked), Vec::from_iter(51..52 + MAX_SMALL_FILES));
    for asked in asked.iter().filter(|asked| asked.index > 51) {
        assert!(asked.settled().await.is_some(), "file {}", asked.index);
    }
    drop((next, asked));

    // Files that came whole before sharing stopped do not paste after it.
    let reading = Arc::clone(&files);
    let read = tokio::spawn(async move { read_file(&reading, 52, 0).await });
    for mut asked in pc.asked().await {
        asked
            .send
            .write_all(&[asked.index as u8; 10])
            .await
            .unwrap();
        asked.send.finish().unwrap();
        assert_eq!(asked.settled().await, None);
    }
    assert_eq!(read.await.unwrap().unwrap(), [52; 10]);
    // Nor does the rest of one a paste is in the middle of.
    let reading = Arc::clone(&files);
    let mut begun = on_a_thread(move || {
        let mut reader = reading.open(53, 0);
        std::io::Read::read_exact(&mut reader, &mut [0]).unwrap();
        reader
    })
    .await;
    for clipboard in [false, true] {
        fixture
            .host
            .set_sharing(identity.fingerprint(), Sharing { clipboard })
            .unwrap();
    }
    let (rest, taken) = on_a_thread(move || {
        let mut taken = [0; 9];
        (std::io::Read::read(&mut begun, &mut taken), taken)
    })
    .await;
    assert!(rest.is_err());
    assert_eq!(taken, [0; 9], "bytes came after sharing stopped");
    assert!(read_file(&files, 54, 0).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn files_read_as_they_come_take_turns() {
    let kept = tempfile::tempdir().unwrap();
    let (fixture, identity) = keeping_host(kept.path()).await;
    let pc = PcByHand::start(&fixture, &identity, 100).await;
    let large = files_listed(10, u64::from(SMALL_FILE) + 1);
    let files = pc.copy(&fixture.platform.clipboard, 1, large).await;
    let mut readers: Vec<_> = (0..10).map(|index| files.open(index, 0)).collect();
    let mut asked = pc.asked().await;
    assert_eq!(asked.len(), MAX_TRANSFERS as usize);
    let ended = asked.pop().unwrap();
    drop(readers.remove(ended.index as usize));
    assert!(ended.settled().await.is_some());
    assert_eq!(pc.asked().await.len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paired_pc_gets_the_agreed_streams_and_bytes_and_no_more() {
    let dir = tempfile::tempdir().unwrap();
    let (large, small) = (dir.path().join("large"), dir.path().join("small"));
    patterned(&large, 1 << 20);
    let small_bytes = patterned(&small, SMALL_FILE as usize);
    let (fixture, identity) = keeping_host(dir.path()).await;
    let pc = PcByHand::start(&fixture, &identity, 100).await;
    fixture.platform.clipboard.copy_files(&[&large, &small]);
    let (_, mut recv) = pc.connection.accept_bi().await.unwrap();
    let copied = next_message::<TransferOpening>(&mut recv).await;
    let Some(TransferOpening::Clipboard { seq, .. }) = copied else {
        panic!("expected the host's copy, not {copied:?}");
    };
    let ask = async |index: u32, credit: u32| {
        let (mut send, recv) = pc.connection.open_bi().await.unwrap();
        let opening = TransferOpening::File {
            seq,
            index,
            offset: 0,
        };
        send_frame(&mut send, &opening).await;
        send_frame(&mut send, &credit).await;
        (send, recv)
    };
    let within = Duration::from_millis(500);

    // The host holds as many small files as fit the bytes agreed, here for want of credit, and
    // another waits until one is let go.
    let mut held = Vec::new();
    for _ in 0..MAX_SMALL_FILES {
        held.push(ask(1, 1000).await);
    }
    tokio::time::sleep(within).await;
    let (send, mut another) = ask(1, SMALL_FILE).await;
    let mut bytes = vec![0; SMALL_FILE as usize];
    let early = tokio::time::timeout(within, another.read_exact(&mut bytes[..1])).await;
    assert!(early.is_err(), "more small files than agreed are held");
    held.pop();
    let rest = tokio::time::timeout(BULK_WAIT, another.read_exact(&mut bytes)).await;
    rest.unwrap().unwrap();
    assert!(bytes == small_bytes);
    // Left open, it would count towards the streams below.
    drop((held, send, another));

    // It sends as many large files at once as before, however many are asked for.
    let (sending, mut waiting) = {
        let mut asked = Vec::new();
        for _ in 0..MAX_TRANSFERS + 4 {
            asked.push(ask(0, 1000).await);
        }
        let (mut sending, mut waiting) = (Vec::new(), Vec::new());
        for mut streams in asked {
            let mut bytes = [0; 1000];
            match tokio::time::timeout(within, streams.1.read_exact(&mut bytes)).await {
                Ok(read) => {
                    read.unwrap();
                    sending.push(streams);
                }
                Err(_) => waiting.push(streams),
            }
        }
        (sending, waiting)
    };

    assert_eq!((sending.len(), waiting.len()), (MAX_TRANSFERS as usize, 4));
    // Small files do not wait behind them.
    let (send, mut recv) = ask(1, SMALL_FILE).await;
    let bytes = tokio::time::timeout(BULK_WAIT, recv.read_to_end(1 << 20)).await;
    drop(send);
    assert!(bytes.unwrap().unwrap() == small_bytes);

    // Those waiting count towards what may be open. QUIC gives streams back an eighth at a time.
    let most = MAX_TRANSFER_STREAMS as usize;
    loop {
        let open = sending.len() + waiting.len();
        assert!(open <= most, "a PC has {open} streams open");
        // A busy host takes a while to let go of those from before.
        let enough = open >= most - most / 8;
        let wait = if enough { within } else { BULK_WAIT };
        match tokio::time::timeout(wait, ask(0, 1000)).await {
            Ok(streams) => waiting.push(streams),
            Err(_) if enough => break,
            Err(_) => panic!("a PC has only {open} streams open"),
        }
    }

    // Bytes the host does not read stop at the bytes agreed, not at what the streams could hold.
    let mut sent = 0;
    let junk = vec![0; 1 << 20];
    for (send, _) in &mut waiting {
        let before = sent;
        while let Ok(written) = tokio::time::timeout(within, send.write(&junk)).await {
            sent += written.unwrap();
        }
        if sent == before {
            break;
        }
    }
    let window = ((1 + MAX_TRANSFERS) * FILE_CREDIT + SMALL_FILES_BYTES) as usize;
    assert!(
        sent <= window && sent > window - (1 << 20),
        "{sent} bytes on the way"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_marking_stops_the_delivery_before_the_next_sibling() {
    let sent = tempfile::tempdir().unwrap();
    let kept = tempfile::tempdir().unwrap();
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    let (_fixture, _identity, session, _incoming) =
        delivering_session(mac.clone(), &pc, kept.path(), 1 << 30).await;
    let first = sent.path().join("first");
    let next = sent.path().join("next");
    std::fs::write(&first, "first").unwrap();
    std::fs::write(&next, "next").unwrap();
    mac.0.marking_fails.store(true, Ordering::Release);
    session.sharing.send_files(vec![first, next]);
    assert_eq!(
        files_sent(&session, 1).await,
        FilesOutcome::Refused(DeliveryRefusal::Failed)
    );
    assert!(!kept.path().join("first").exists());
    assert!(!kept.path().join("next").exists());
    assert!(mac.0.written_files.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn files_the_mac_cannot_or_does_not_take_are_refused_whole() {
    let sent = tempfile::tempdir().unwrap();
    let big = sent.path().join("big.bin");
    patterned(&big, 2 << 20);
    let small = sent.path().join("small.txt");
    std::fs::write(&small, "small").unwrap();
    let kept = tempfile::tempdir().unwrap();
    let folder = kept.path().join("deskstream");
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    let (_fixture, _identity, session, _incoming) =
        delivering_session(mac.clone(), &pc, &folder, 1 << 20).await;
    let mut sent_count = 0;
    let mut send = async |paths: Vec<std::path::PathBuf>| {
        session.sharing.send_files(paths);
        sent_count += 1;
        files_sent(&session, sent_count).await
    };

    let too_large = FilesOutcome::Refused(DeliveryRefusal::TooLarge);
    assert_eq!(send(vec![big.clone(), small.clone()]).await, too_large);
    mac.0.full.store(true, Ordering::Release);
    let no_space = FilesOutcome::Refused(DeliveryRefusal::NoSpace);
    assert_eq!(send(vec![small.clone()]).await, no_space);
    mac.0.full.store(false, Ordering::Release);
    assert_eq!(send(vec![]).await, FilesOutcome::NoFiles);
    assert_eq!(
        send(vec![sent.path().join("gone")]).await,
        FilesOutcome::Unreadable
    );
    session.sharing.set(Sharing::NONE);
    assert_eq!(send(vec![small.clone()]).await, FilesOutcome::NotShared);
    let kept: Vec<_> = std::fs::read_dir(&folder).into_iter().flatten().collect();
    assert!(kept.len() <= 1, "only the folder for unfinished files");
    assert!(mac.0.marked.lock().unwrap().is_empty());

    // A host that keeps no files refuses them.
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    let (_fixture, _identity, _known, session, _incoming) = sharing_session(mac.clone(), &pc).await;
    eventually("both clipboards open", || mac.is_open() && pc.is_open()).await;
    session.sharing.send_files(vec![small]);
    let not_taken = FilesOutcome::Refused(DeliveryRefusal::NotTaken);
    assert_eq!(files_sent(&session, 1).await, not_taken);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_leaves_nothing_and_a_cut_delivery_continues_where_it_stopped() {
    let sent = tempfile::tempdir().unwrap();
    let path = sent.path().join("big.bin");
    let big = patterned(&path, 16 << 20);
    let kept = tempfile::tempdir().unwrap();
    let folder = kept.path().join("deskstream");
    let (mac, pc) = (FakeClipboard::default(), FakeClipboard::default());
    let (fixture, identity, session, _incoming) =
        delivering_session(mac.clone(), &pc, &folder, 1 << 30).await;
    let (on, fingerprint) = (Sharing { clipboard: true }, identity.fingerprint());
    let shared = async |shared: bool| {
        let mut status = session.sharing.watch();
        let heard = status.wait_for(|status| status.shared().clipboard == shared);
        tokio::time::timeout(WAIT, heard).await.unwrap().unwrap();
    };
    let mut count = 0;
    let target = folder.join("big.bin");

    let cancel = || session.sharing.cancel_files();
    let cancelled = send_and_cut(
        &fixture.host,
        &session,
        &path,
        &target,
        &mut count,
        cancel,
        async || {},
    )
    .await;
    assert_eq!(cancelled, FilesOutcome::Cancelled);
    eventually("a cancel deletes what came", || {
        unfinished(&folder).is_empty()
    })
    .await;
    assert!(!target.exists());

    // Sharing stopping on the Mac cuts the next one, which keeps what came.
    let stop = || {
        fixture
            .host
            .set_sharing(fingerprint, Sharing::NONE)
            .unwrap();
    };
    let restart = async || {
        shared(false).await;
        fixture.host.set_sharing(fingerprint, on).unwrap();
        shared(true).await;
    };
    let cut = send_and_cut(
        &fixture.host,
        &session,
        &path,
        &target,
        &mut count,
        stop,
        restart,
    )
    .await;
    // Whichever the PC hears first: sharing stopping, or the Mac taking no more.
    let not_taken = FilesOutcome::Refused(DeliveryRefusal::NotTaken);
    assert!(
        cut == FilesOutcome::NotShared || cut == not_taken,
        "{cut:?}"
    );
    assert_eq!(unfinished(&folder).len(), 1);
    restart().await;

    // So does sharing stopping on the PC, which the Mac may hear of only by the PC's stop.
    let stop = || session.sharing.set(Sharing::NONE);
    // The Mac hears of it on the control stream, which a delivery does not wait for.
    let mac_shares = |shared: bool| {
        let host = &fixture.host;
        eventually("the Mac hears", move || {
            host.share_status()
                .is_some_and(|status| status.shared().clipboard == shared)
        })
    };
    let restart = async || {
        shared(false).await;
        mac_shares(false).await;
        session.sharing.set(on);
        shared(true).await;
        mac_shares(true).await;
    };
    let cut = send_and_cut(
        &fixture.host,
        &session,
        &path,
        &target,
        &mut count,
        stop,
        restart,
    )
    .await;
    assert_eq!(cut, FilesOutcome::NotShared);
    let part = unfinished(&folder);
    assert_eq!(part.len(), 1);
    let held = std::fs::metadata(&part[0]).unwrap().len();
    assert!(held > 0 && held < big.len() as u64, "{held} bytes kept");
    // Marks what came, so the file kept shows it was continued rather than sent again.
    let mut marked = std::fs::read(&part[0]).unwrap();
    marked[0] = !big[0];
    std::fs::write(&part[0], &marked).unwrap();

    restart().await;
    session.sharing.send_files(vec![path]);
    let delivered = FilesOutcome::Delivered {
        files: 1,
        pasteable: true,
        left_out: 0,
    };
    assert_eq!(files_sent(&session, count + 1).await, delivered);
    let kept = std::fs::read(&target).unwrap();
    assert_eq!(kept[0], !big[0]);
    assert!(kept[1..] == big[1..]);
    assert!(unfinished(&folder).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_makes_displays_as_it_starts_and_opens_on_the_first() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let small = VirtualMode {
        width: 1920,
        height: 1080,
        refresh_hz: 60,
        hidpi: false,
    };

    let asking = SessionOptions {
        make: vec![small; MAX_MADE_DISPLAYS + 1],
        ..options()
    };
    let error = open_session(&client, &known, asking).await.err().unwrap();
    assert!(
        matches!(&error, NetError::SessionRefused(reason) if reason.contains("at most 8")),
        "{error}"
    );
    let asking = SessionOptions {
        show: Some(Target::Virtual(SIZED)),
        make: vec![small; MAX_MADE_DISPLAYS],
        ..options()
    };
    let error = open_session(&client, &known, asking).await.err().unwrap();
    assert!(
        matches!(&error, NetError::SessionRefused(reason) if reason.contains("not 9")),
        "{error}"
    );
    let asking = SessionOptions {
        make: vec![
            small,
            VirtualMode {
                width: 4096,
                ..SIZED
            },
        ],
        ..options()
    };
    let error = open_session(&client, &known, asking).await.err().unwrap();
    assert!(
        matches!(&error, NetError::SessionRefused(reason) if reason.contains("8192x2880")),
        "{error}"
    );
    assert!(fixture.platform.requests.lock().unwrap().is_empty());

    let asking = SessionOptions {
        make: vec![SIZED, small],
        ..options()
    };
    let (session, incoming) = open_session(&client, &known, asking).await.unwrap();
    next_frame(&mut { incoming.frames }).await;
    let second = DisplayId(MADE.0 + 1);
    assert_eq!(all_made(&session, 2).await, [Some(MADE), Some(second)]);
    assert_eq!(session.stream.borrow().display, MADE);
    assert_eq!(*fixture.platform.made.lock().unwrap(), [SIZED, small]);
}

/// The displays made for a hello, once the host has said what became of `count`.
async fn all_made(session: &client::ClientSession, count: usize) -> Vec<Option<DisplayId>> {
    let mut made = session.made.clone();
    tokio::time::timeout(WAIT, made.wait_for(|made| made.len() >= count))
        .await
        .expect("the host answers each display asked for")
        .unwrap()
        .clone()
}

fn making(count: usize) -> SessionOptions {
    SessionOptions {
        make: vec![SIZED; count],
        ..options()
    }
}

/// The displays a hello asked for, by whether each was made.
fn numbered(made: &[bool]) -> Vec<Option<DisplayId>> {
    (MADE.0..)
        .zip(made)
        .map(|(id, made)| made.then_some(DisplayId(id)))
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_picture_comes_before_the_other_displays_are_made() {
    let (makes, answer) = Makes::answered();
    let fixture = start_host(FakePlatform {
        makes: makes.clone(),
        captures: Captures {
            first_after: Duration::from_millis(100),
            ..Captures::default()
        },
        ..FakePlatform::default()
    });
    let (client, known) = paired(&fixture).await;
    answer.send(true).unwrap();
    let (session, incoming) = open_session(&client, &known, making(3)).await.unwrap();
    let mut frames = incoming.frames;
    assert_eq!(*session.made.borrow(), numbered(&[true]));
    assert_eq!(session.stream.borrow().display, MADE);
    next_frame(&mut frames).await;

    // One at a time, in the order asked for, and each streams as soon as it is reported.
    for count in 2..=3 {
        makes.begins(count).await;
        assert_eq!(session.made.borrow().len(), count - 1);
        answer.send(true).unwrap();
        let made = all_made(&session, count).await;
        assert_eq!(made, numbered(&vec![true; count]));
        let slot = count as Slot - 1;
        let (stream, mut others) = session
            .open(slot, made[count - 1].map(Target::Display), FIT)
            .await
            .unwrap();
        next_frame(&mut others).await;
        // Closed by the time the next one opens.
        drop(stream);
    }
    assert_eq!(makes.before_picture.load(Ordering::Acquire), 1);
    next_frame(&mut frames).await;
    session.close();
    no_session(&fixture).await;
    assert_eq!(makes.there(), []);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_display_that_cannot_be_made_is_reported_in_its_place() {
    for (outcome, opens_on) in [
        ([true, false, true], MADE),
        ([false, true, true], DisplayId(MADE.0 + 1)),
        ([false, false, false], MAIN),
    ] {
        let (makes, answer) = Makes::answered();
        let fixture = start_host(FakePlatform {
            makes: makes.clone(),
            ..FakePlatform::default()
        });
        let (client, known) = paired(&fixture).await;
        for can in outcome {
            answer.send(can).unwrap();
        }
        let (session, incoming) = open_session(&client, &known, making(3)).await.unwrap();
        let mut frames = incoming.frames;
        assert_eq!(session.stream.borrow().display, opens_on);
        next_frame(&mut frames).await;
        assert_eq!(all_made(&session, 3).await, numbered(&outcome));
        next_frame(&mut frames).await;
        session.close();
        no_session(&fixture).await;
        assert_eq!(makes.there(), []);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_that_ends_while_displays_are_made_leaves_none() {
    let (makes, answer) = Makes::answered();
    let fixture = start_host(FakePlatform {
        makes: makes.clone(),
        ..FakePlatform::default()
    });
    let (client, known) = paired(&fixture).await;
    answer.send(true).unwrap();
    let (session, incoming) = open_session(&client, &known, making(3)).await.unwrap();
    next_frame(&mut { incoming.frames }).await;
    makes.begins(2).await;
    session.close();
    // The captures and what the client held do not wait for the display being made.
    fixture.platform.captures.left(0).await;
    wait_for(&fixture.platform, |inputs| {
        inputs.contains(&InputEvent::ReleaseAll)
    })
    .await;
    assert_eq!(makes.there(), [MADE]);
    answer.send(true).unwrap();
    no_session(&fixture).await;
    assert_eq!(makes.there(), []);
    assert_eq!(makes.begun(), 2, "the third is never made");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_taken_over_while_displays_are_made_leaves_none_to_the_next() {
    // Taken over before its first picture, and after.
    for before in [0, 1] {
        let (makes, answer) = Makes::answered();
        let fixture = start_host(FakePlatform {
            makes: makes.clone(),
            ..FakePlatform::default()
        });
        let (client, known) = paired(&fixture).await;
        for _ in 0..before {
            answer.send(true).unwrap();
        }
        let first = tokio::spawn({
            let (client, known) = (client.clone(), known.clone());
            async move { open_session(&client, &known, making(3)).await }
        });
        makes.begins(before + 1).await;
        let second = tokio::spawn(async move { open_session(&client, &known, making(1)).await });
        let ended = match first.await.unwrap() {
            Ok((session, _)) => session.closed().await,
            Err(error) => error,
        };
        assert!(
            matches!(ended, NetError::Closed(CloseCode::Replaced)),
            "{ended}"
        );
        assert_eq!(
            fixture.platform.requests.lock().unwrap().len(),
            1,
            "the second waits until the first has let go"
        );
        // The display being made for the first, then the second's own.
        answer.send(true).unwrap();
        answer.send(true).unwrap();
        let (session, incoming) = second.await.unwrap().unwrap();
        next_frame(&mut { incoming.frames }).await;
        assert_eq!(*session.made.borrow(), numbered(&[true]));
        assert_eq!(makes.there(), [MADE], "only the second's");
        assert_eq!(makes.begun(), before + 2);
        assert!(!fixture.platform.overlapped.load(Ordering::Acquire));
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_session_waits_only_for_the_displays_it_opens_on() {
    let small = VirtualMode {
        width: 1920,
        hidpi: false,
        ..SIZED
    };
    for (show, waits_for) in [
        (Target::Display(LEFT), 0),
        // Those before it too, so it keeps its place.
        (Target::Virtual(small), 2),
    ] {
        let (makes, answer) = Makes::answered();
        let fixture = start_host(FakePlatform {
            makes: makes.clone(),
            ..FakePlatform::default()
        });
        let (client, known) = paired(&fixture).await;
        for _ in 0..waits_for {
            answer.send(true).unwrap();
        }
        let asking = SessionOptions {
            show: Some(show),
            make: vec![SIZED, small, SIZED],
            ..options()
        };
        let (session, incoming) = open_session(&client, &known, asking).await.unwrap();
        assert_eq!(*session.made.borrow(), numbered(&vec![true; waits_for]));
        next_frame(&mut { incoming.frames }).await;
        for _ in waits_for..3 {
            answer.send(true).unwrap();
        }
        assert_eq!(all_made(&session, 3).await, numbered(&[true; 3]));
        assert_eq!(*makes.begun.lock().unwrap(), [SIZED, small, SIZED]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_capture_that_gives_no_picture_does_not_hold_up_the_other_displays() {
    let fixture = start_host(FakePlatform {
        captures: Captures {
            blank: true,
            ..Captures::default()
        },
        ..FakePlatform::default()
    });
    let (client, known) = paired(&fixture).await;
    let (session, _incoming) = open_session(&client, &known, making(2)).await.unwrap();
    assert_eq!(*session.made.borrow(), numbered(&[true]));
    assert_eq!(all_made(&session, 2).await, numbered(&[true; 2]));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_takes_no_later_displays_is_accepted_with_all_of_them() {
    use deskstream_proto::control::{
        ClientHello, ClientMessage, ClientOpening, ExtensibleClientHello, ExtensibleHostHello,
        ExtensibleOpening, HostHello, HostMessage, decode_body, decode_json_body, encode_frame,
        encode_json_body,
    };

    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let hello = ExtensibleClientHello {
        min_protocol: 19,
        max_protocol: 20,
        formats: vec![VideoFormat::H264],
        fit: FIT,
        audio: ClientAudio::default(),
        sharing: Sharing::NONE,
        show: None,
        make: vec![SIZED; 3],
        max_bitrate: None,
        requests: SessionRequests::default(),
        // As a client that can pause but predates displays made later.
        capabilities: vec!["pause".to_owned()],
    };
    let legacy: ClientHello = hello.clone().into_legacy(19);
    let current = encode_json_body(&ExtensibleOpening::Session(hello)).unwrap();
    for opening in [
        ClientOpening::Extensible(current),
        ClientOpening::Session(legacy),
    ] {
        let extensible = matches!(opening, ClientOpening::Extensible(_));
        let connection = transport::connect(&client, &known.address, Some(known.fingerprint))
            .await
            .unwrap();
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        send.write_all(&encode_frame(&opening).unwrap())
            .await
            .unwrap();
        let body = read_frame(&mut recv).await;
        let made = if extensible {
            match decode_json_body(&body).unwrap() {
                ExtensibleHostHello::Accepted { made, .. } => made,
                refused => panic!("{refused:?}"),
            }
        } else {
            match decode_body(&body).unwrap() {
                HostHello::Accepted { made, .. } => made,
                refused => panic!("{refused:?}"),
            }
        };
        assert_eq!(made, numbered(&[true; 3]));
        let ping = ClientMessage::Ping { client_us: 1 };
        send.write_all(&encode_frame(&ping).unwrap()).await.unwrap();
        loop {
            match decode_body(&read_frame(&mut recv).await).unwrap() {
                HostMessage::Pong { .. } => break,
                HostMessage::Made(made) => panic!("sent {made:?}, which it cannot decode"),
                _ => {}
            }
        }
        connection.close(0u32.into(), b"");
        no_session(&fixture).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_opens_on_a_display_made_at_the_start_before_the_host_lists_it() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let asking = SessionOptions {
        make: vec![SIZED, SIZED],
        ..options()
    };
    let (session, incoming) = open_session(&client, &known, asking).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    let second = all_made(&session, 2).await[1].unwrap();
    assert!(
        !session
            .displays
            .borrow()
            .iter()
            .any(|listed| listed.id == second),
        "the fake never lists the displays it makes"
    );
    let (stream, mut second_frames) = session
        .open(1, Some(Target::Display(second)), FIT)
        .await
        .unwrap();
    assert_eq!(stream.info.borrow().display, second);
    next_frame(&mut second_frames).await;
    stream.input.show(Target::Display(MADE));
    let mut shown = stream.info.clone();
    tokio::time::timeout(WAIT, shown.wait_for(|info| info.display == MADE))
        .await
        .expect("a switch to one reaches it too")
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_cannot_make_displays_starts_the_session_without_them() {
    let fixture = start_host(FakePlatform {
        makes_displays: false,
        ..FakePlatform::default()
    });
    let (client, known) = paired(&fixture).await;
    let asking = SessionOptions {
        make: vec![SIZED, SIZED],
        ..options()
    };
    let (session, incoming) = open_session(&client, &known, asking).await.unwrap();
    next_frame(&mut { incoming.frames }).await;
    assert!(!session.makes_displays);
    assert_eq!(*session.made.borrow(), [None, None]);
    assert_eq!(session.stream.borrow().display, MAIN);
    assert_eq!(
        fixture.platform.makes.begun(),
        0,
        "the platform is never asked"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_session_cannot_open_on_a_display_made_for_the_running_one() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (_running, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    let mut listed = fake_displays();
    listed.push(Display {
        id: MADE,
        name: "DeskStream for probe".into(),
        main: false,
        for_session: true,
        yours: false,
        ..listed[0].clone()
    });
    fixture.host.set_displays(listed);

    let asking = SessionOptions {
        show: Some(Target::Display(MADE)),
        ..options()
    };
    let error = open_session(&client, &known, asking).await.err().unwrap();
    assert!(
        matches!(&error, NetError::SessionRefused(reason) if reason.contains("made for the session running now")),
        "{error}"
    );
    next_frame(&mut frames).await;
    assert_eq!(
        fixture.platform.requests.lock().unwrap().len(),
        1,
        "the running session stays"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_removes_only_the_displays_made_for_it() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let options = SessionOptions {
        make: vec![SIZED],
        ..options()
    };
    let (session, incoming) = open_session(&client, &known, options).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    let mut listed = fake_displays();
    listed.push(Display {
        id: MADE,
        name: "DeskStream for Test PC".into(),
        main: false,
        for_session: true,
        ..listed[0].clone()
    });
    fixture.host.set_displays(listed);
    let mut displays = session.displays.clone();
    let displays = tokio::time::timeout(
        WAIT,
        displays.wait_for(|listed| listed.iter().any(|display| display.id == MADE)),
    )
    .await
    .unwrap()
    .unwrap()
    .clone();
    let yours: Vec<DisplayId> = displays
        .iter()
        .filter(|display| display.yours)
        .map(|display| display.id)
        .collect();
    assert_eq!(
        yours,
        [MADE],
        "only the display made for this client is its own"
    );

    session.input.remove(LEFT);
    let mut refused = session.remove_refused.clone();
    let (display, reason) = tokio::time::timeout(WAIT, refused.wait_for(Option::is_some))
        .await
        .unwrap()
        .unwrap()
        .clone()
        .unwrap();
    assert_eq!(display, LEFT);
    assert_eq!(reason, "display 7 was not made for this device");

    session.input.remove(MADE);
    tokio::time::timeout(WAIT, async {
        while fixture.platform.removed.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the host removes the display made for the client");
    assert_eq!(*fixture.platform.removed.lock().unwrap(), [MADE]);
    assert!(
        !refused.has_changed().unwrap(),
        "no refusal for its own display"
    );
}

/// The first frame of a capture started after the first `before`. Frames from before a pause can
/// still arrive after it, however late on a busy machine.
async fn first_since(frames: &mut Frames, before: u64) -> VideoFrame {
    loop {
        let frame = next_frame(frames).await;
        let index = u64::from_le_bytes(frame.data[..8].try_into().unwrap());
        if index >> 32 > before {
            assert!(frame.keyframe, "frame {} is no keyframe", frame.number);
            return frame;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_stream_stops_alone_and_goes_on_with_a_keyframe() {
    let platform = FakePlatform::default();
    let captures = platform.captures.clone();
    let fixture = start_host(platform);
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut main_frames = incoming.frames;
    next_frame(&mut main_frames).await;
    let (left, mut left_frames) = session
        .open(1, Some(Target::Display(LEFT)), FIT)
        .await
        .unwrap();
    next_frame(&mut left_frames).await;

    session.input.pause(true);
    captures.left(1).await;
    for _ in 0..20 {
        next_frame(&mut left_frames).await;
    }
    left.input.pause(true);
    captures.left(0).await;

    // Input still reaches the displays, and a request for a keyframe waits for the pause to end.
    let over_left = InputEvent::PointerMove { x: 10, y: 20 };
    left.input.request_keyframe();
    left.input.send(over_left);
    placed_on(&fixture.platform, LEFT, over_left).await;
    assert_eq!((captures.started(), captures.running()), (2, 0));

    left.input.pause(false);
    first_since(&mut left_frames, 2).await;
    assert_eq!(captures.running(), 1, "the other stays paused");
    session.input.pause(false);
    first_since(&mut main_frames, 3).await;
    assert_eq!(
        *captures.pauses.lock().unwrap(),
        [(0, true), (1, true), (1, false), (0, false)]
    );
    // One not open has nothing to pause, and the session carries on.
    left.input.pause(true);
    drop(left);
    next_frame(&mut main_frames).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_of_a_still_display_goes_on_with_its_picture() {
    let platform = FakePlatform {
        captures: Captures {
            still: true,
            ..Captures::default()
        },
        ..FakePlatform::default()
    };
    let captures = platform.captures.clone();
    let fixture = start_host(platform);
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    session.input.pause(true);
    captures.left(0).await;
    session.input.pause(false);
    first_since(&mut frames, 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_stream_goes_on_with_what_changed_meanwhile() {
    let platform = FakePlatform::default();
    let captures = platform.captures.clone();
    let fixture = start_host(platform);
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    session.input.pause(true);
    captures.left(0).await;

    session.input.show(Target::Display(LEFT));
    shows(&session, LEFT).await;
    session.input.video(vec![VideoFormat::H264], FIT);
    let mut stream = session.stream.clone();
    tokio::time::timeout(
        WAIT,
        stream.wait_for(|info| info.format == VideoFormat::H264),
    )
    .await
    .expect("the format changes in time")
    .unwrap();
    assert_eq!(captures.started(), 1, "neither ends the pause");
    session.input.pause(false);
    assert_eq!(first_since(&mut frames, 1).await.codec, Codec::H264);
    assert_eq!(session.stream.borrow().display, LEFT);

    // The display goes while nothing captures it, so only going on finds out.
    session.input.pause(true);
    captures.left(0).await;
    *captures.unplugged.lock().unwrap() = Some(LEFT);
    let only_main = fake_displays()
        .into_iter()
        .filter(|display| display.id != LEFT)
        .collect();
    fixture.host.set_displays(only_main);
    session.input.pause(false);
    shows(&session, MAIN).await;
    first_since(&mut frames, 2).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn going_on_again_and_again_makes_no_more_keyframes_than_asking_for_them() {
    // Still, so no frame is dropped on a busy machine, which would ask for more.
    let platform = FakePlatform {
        captures: Captures {
            still: true,
            ..Captures::default()
        },
        ..FakePlatform::default()
    };
    let captures = platform.captures.clone();
    let asked = || captures.asked.load(Ordering::Acquire);
    let fixture = start_host(platform);
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    let opening = asked();
    let started = std::time::Instant::now();
    for _ in 0..3 {
        session.input.pause(true);
        captures.left(0).await;
        let before = asked();
        for _ in 0..5 {
            session.input.pause(false);
            session.input.request_keyframe();
            session.input.pause(true);
        }
        session.input.pause(false);
        // Counted while paused, so going on is what asks for the next.
        eventually("the stream goes on", || asked() > before).await;
        let before = asked();
        session.input.request_keyframe();
        eventually("a keyframe is asked for", || asked() > before).await;
    }
    let asked = asked() - opening;
    let allowed = 1 + started.elapsed().as_millis() / 250;
    assert!(asked as u128 <= allowed, "{asked}, where {allowed} may go");
}

#[tokio::test(flavor = "multi_thread")]
async fn sound_goes_on_while_the_video_is_paused_and_the_next_session_starts_unpaused() {
    let platform = FakePlatform::default();
    let captures = platform.captures.clone();
    let fixture = start_host(platform);
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    session.input.pause(true);
    captures.left(0).await;
    let (stop, _) = play_sound(fixture.platform.sounds.lock().unwrap()[0].clone());
    let mut sound = incoming.sound;
    for _ in 0..20 {
        next_sound(&mut sound).await;
    }
    stop.store(true, Ordering::Release);
    session.close();
    no_session(&fixture).await;

    let (_session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    first_since(&mut frames, 1).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pausing_and_going_on_put_off_no_idle_timeout() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let options = SessionOptions {
        requests: SessionRequests {
            lock_when_ended: false,
            idle_timeout_secs: Some(1),
        },
        ..options()
    };
    let (session, _incoming) = open_session(&client, &known, options).await.unwrap();
    let ended = tokio::time::timeout(BULK_WAIT, async {
        let mut paused = false;
        loop {
            paused = !paused;
            session.input.pause(paused);
            tokio::select! {
                reason = session.closed() => break reason,
                () = tokio::time::sleep(Duration::from_millis(300)) => {}
            }
        }
    });
    let reason = ended.await.expect("the session ends in time");
    assert!(
        matches!(reason, NetError::Closed(CloseCode::Idle)),
        "{reason}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_host_that_can_pause_is_asked_to() {
    use deskstream_proto::control::{
        ClientMessage, ExtensibleHostHello, decode_body, encode_json_frame,
    };

    let host_identity = Identity::generate().unwrap();
    let endpoint =
        transport::host_endpoint(&host_identity, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let known = KnownHost {
        name: "Mac".into(),
        address: endpoint.local_addr().unwrap().to_string(),
        fingerprint: host_identity.fingerprint(),
    };
    let client = Identity::generate().unwrap();
    for capabilities in [vec![], vec!["pause".to_owned()]] {
        let pauses = !capabilities.is_empty();
        let host = async {
            let connection = next_connection(&endpoint).await;
            let (mut send, mut recv) = connection.accept_bi().await.unwrap();
            read_frame(&mut recv).await;
            let reply = ExtensibleHostHello::Accepted {
                protocol: deskstream_proto::PROTOCOL_VERSION,
                min_protocol: deskstream_proto::PROTOCOL_VERSION,
                max_protocol: deskstream_proto::PROTOCOL_VERSION,
                host_name: "Mac".into(),
                os: Os::MacOs,
                stream: StreamInfo {
                    format: VideoFormat::H264,
                    width: 1920,
                    height: 1080,
                    fps: 60,
                    display: MAIN,
                    bitrate: 16_000_000,
                },
                audio: HostAudio::default(),
                sharing: Sharing::NONE,
                displays: fake_displays(),
                makes_displays: false,
                made: Vec::new(),
                capabilities,
            };
            send.write_all(&encode_json_frame(&reply).unwrap())
                .await
                .unwrap();
            let mut asked = false;
            loop {
                match decode_body(&read_frame(&mut recv).await).unwrap() {
                    ClientMessage::Pause { .. } => asked = true,
                    ClientMessage::RequestKeyframe { .. } => return asked,
                    _ => {}
                }
            }
        };
        let session = async {
            let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
            session.input.pause(true);
            session.input.request_keyframe();
            (session, incoming)
        };
        let (asked, _session) = tokio::time::timeout(WAIT, async { tokio::join!(host, session) })
            .await
            .unwrap();
        assert_eq!(asked, pauses);
    }
}
