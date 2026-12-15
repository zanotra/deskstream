//! Host and client over real QUIC on loopback, with a fake platform standing in for capture,
//! encoding and input injection.

// Helpers here unwrap too: a panic in a test is its failure report.
#![allow(clippy::unwrap_used)]

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use macstream_net::CursorSink;
use macstream_net::client::{self, SessionOptions};
use macstream_net::host::{Host, HostPlatform, PlatformSession, StreamRequest};
use macstream_net::identity::{Fingerprint, Identity};
use macstream_net::presence::PresenceWatch;
use macstream_net::store::{KnownHost, PairedClients};
use macstream_net::{
    AudioSink, EncodedAudio, EncodedFrame, FrameSink, Frames, MicrophonePacket, NetError,
    SoundPacket, VideoFrame, pair, transport,
};
use macstream_proto::CloseCode;
use macstream_proto::audio::{ClientAudio, HostAudio};
use macstream_proto::control::{
    Codec, CursorImage, Machine, PairRefusal, StreamInfo, Streaming, VideoFormat,
};
use macstream_proto::input::{InputEvent, MouseButton};
use tokio::sync::mpsc;

const WAIT: Duration = Duration::from_secs(5);

struct FakePlatform {
    inputs: Arc<Mutex<Vec<InputEvent>>>,
    requests: Mutex<Vec<StreamRequest>>,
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
    /// Every restart asked for, in order.
    restarts: Arc<Mutex<Vec<(VideoFormat, u32)>>>,
    /// Sessions running now, and whether a session ever started while another still ran.
    running: Arc<AtomicUsize>,
    overlapped: AtomicBool,
    sinks: Mutex<Vec<FrameSink>>,
    cursors: Mutex<Vec<CursorSink>>,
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
            running: Arc::default(),
            overlapped: AtomicBool::default(),
            sinks: Mutex::default(),
            cursors: Mutex::default(),
        }
    }
}

const FAKE_SIZE: (u32, u32) = (640, 360);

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
    ) -> Self {
        sink.begin_stream(FAKE_SIZE.0, FAKE_SIZE.1);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut index = 0u64;
            while !stopped.load(Ordering::Acquire) && !sink.is_closed() {
                let keyframe = sink.take_keyframe_request();
                let mut data = index.to_le_bytes().to_vec();
                if keyframe && let Some(bytes) = keyframe_bytes {
                    data.resize(bytes(format, divisor), 0);
                }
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
    stream: Mutex<(StreamInfo, Option<FakeEncoder>)>,
    sink: FrameSink,
    keyframe_bytes: Option<fn(VideoFormat, u32) -> usize>,
    restarts: Arc<Mutex<Vec<(VideoFormat, u32)>>>,
    audio: HostAudio,
    inputs: Arc<Mutex<Vec<InputEvent>>>,
    microphone: Arc<Mutex<Vec<MicrophonePacket>>>,
    running: Arc<AtomicUsize>,
}

impl PlatformSession for FakeSession {
    fn info(&self) -> StreamInfo {
        self.stream.lock().unwrap().0
    }

    fn audio(&self) -> HostAudio {
        self.audio
    }

    fn input(&self, event: InputEvent) {
        self.inputs.lock().unwrap().push(event);
    }

    fn microphone(&self, packet: MicrophonePacket) {
        self.microphone.lock().unwrap().push(packet);
    }

    fn restart(&self, format: VideoFormat, bitrate_divisor: u32) -> Result<StreamInfo, String> {
        self.restarts
            .lock()
            .unwrap()
            .push((format, bitrate_divisor));
        let mut stream = self.stream.lock().unwrap();
        if let Some(encoder) = stream.1.take() {
            encoder.finish();
        }
        stream.0.format = format;
        stream.1 = Some(FakeEncoder::start(
            self.sink.clone(),
            format,
            bitrate_divisor,
            self.keyframe_bytes,
        ));
        Ok(stream.0)
    }
}

impl Drop for FakeSession {
    fn drop(&mut self) {
        if let Some(encoder) = self.stream.get_mut().unwrap().1.take() {
            encoder.stop.store(true, Ordering::Release);
        }
        // A real capture takes a while to stop; this makes a session that starts too early
        // overlap with it.
        std::thread::sleep(Duration::from_millis(100));
        self.inputs.lock().unwrap().push(InputEvent::ReleaseAll);
        self.running.fetch_sub(1, Ordering::AcqRel);
    }
}

impl HostPlatform for FakePlatform {
    fn formats(&self) -> Vec<VideoFormat> {
        self.encodes.clone().unwrap_or(VideoFormat::ALL.to_vec())
    }

    fn start_session(
        &self,
        request: &StreamRequest,
        sink: FrameSink,
        cursor: CursorSink,
        sound: AudioSink,
    ) -> Result<Box<dyn PlatformSession>, String> {
        self.requests.lock().unwrap().push(request.clone());
        self.cursors.lock().unwrap().push(cursor);
        self.sounds.lock().unwrap().push(sound);
        if let Some(reason) = &self.refuse {
            return Err(reason.clone());
        }
        self.sinks.lock().unwrap().push(sink.clone());
        if self.running.fetch_add(1, Ordering::AcqRel) != 0 {
            self.overlapped.store(true, Ordering::Release);
        }
        let format = self.starts.unwrap_or(request.formats[0]);
        let encoder = FakeEncoder::start(sink.clone(), format, 1, self.keyframe_bytes);
        let info = StreamInfo {
            format,
            width: FAKE_SIZE.0,
            height: FAKE_SIZE.1,
            fps: 60,
        };
        Ok(Box::new(FakeSession {
            stream: Mutex::new((info, Some(encoder))),
            sink,
            keyframe_bytes: self.keyframe_bytes,
            restarts: Arc::clone(&self.restarts),
            // Claims everything it can, as a careless platform might; the host narrows it.
            audio: self.audio,
            inputs: Arc::clone(&self.inputs),
            microphone: Arc::clone(&self.microphone),
            running: Arc::clone(&self.running),
        }))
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
    let dir = tempfile::tempdir().unwrap();
    let host_identity = Identity::generate().unwrap();
    let clients = PairedClients::load(dir.path().join("clients.json")).unwrap();
    let platform = Arc::new(platform);
    let host = Host::new(
        "Test Mac".into(),
        Some(Machine::Laptop),
        clients,
        Arc::clone(&platform) as Arc<dyn HostPlatform>,
        tokio::runtime::Handle::current(),
    );
    let endpoint =
        transport::host_endpoint(&host_identity, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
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

fn options() -> SessionOptions {
    SessionOptions {
        formats: VideoFormat::ALL.to_vec(),
        max_width: 2560,
        max_height: 1440,
        max_fps: 120,
        audio: ClientAudio {
            sound: true,
            microphone: true,
        },
        max_frame_bytes: None,
    }
}

async fn paired(fixture: &Fixture) -> (Identity, KnownHost) {
    let client = Identity::generate().unwrap();
    let pin = fixture.host.open_pairing();
    let known = pair(&client, &fixture.address, "Test PC", &pin)
        .await
        .unwrap();
    (client, known)
}

async fn open_session(
    client: &Identity,
    known: &KnownHost,
    options: client::SessionOptions,
) -> macstream_net::Result<(client::ClientSession, client::Incoming)> {
    client::connect(client, known).await?.start(options).await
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
    assert_eq!(known.name, "Test Mac");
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
async fn wrong_pins_are_refused_and_close_pairing() {
    let fixture = start_host(FakePlatform::default());
    let client = Identity::generate().unwrap();
    let pin = fixture.host.open_pairing();
    let wrong: macstream_net::Pin = if pin.to_string() == "000 000" {
        "000001".parse().unwrap()
    } else {
        "000000".parse().unwrap()
    };
    for attempt in 1..=macstream_net::MAX_PIN_FAILURES {
        let error = pair(&client, &fixture.address, "Test PC", &wrong)
            .await
            .unwrap_err();
        let expected = if attempt < macstream_net::MAX_PIN_FAILURES {
            PairRefusal::WrongPin
        } else {
            PairRefusal::TooManyAttempts
        };
        assert!(
            matches!(error, NetError::PairingRefused(refusal) if refusal == expected),
            "attempt {attempt}: {error}"
        );
    }
    let error = pair(&client, &fixture.address, "Test PC", &pin)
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
        name: "Test Mac".into(),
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
    assert_eq!(session.host_name, "Test Mac");
    assert_eq!(session.stream.borrow().format, VideoFormat::HevcMain444_10);
    let request = fixture.platform.requests.lock().unwrap()[0].clone();
    assert_eq!(
        (request.max_width, request.max_height, request.max_fps),
        (2560, 1440, 120)
    );

    let first = next_frame(&mut frames).await;
    assert!(first.keyframe, "a session starts with a keyframe");
    assert_eq!(first.number, 0);
    let mut last = first.number;
    for _ in 0..20 {
        let frame = next_frame(&mut frames).await;
        assert_eq!(frame.number, last + 1, "frames arrive in sequence");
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
) -> (Result<VideoFormat, NetError>, Vec<StreamRequest>) {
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
        max_frame_bytes: Some(16_000),
        ..options()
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
async fn unpairing_ends_the_clients_session() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    assert!(fixture.host.unpair(client.fingerprint()).unwrap());
    let reason = tokio::time::timeout(WAIT, session.closed()).await.unwrap();
    assert!(
        matches!(reason, NetError::Closed(CloseCode::NotPaired)),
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
    let closed = tokio::time::timeout(WAIT, crowded.closed()).await.unwrap();
    let busy = quinn::VarInt::from_u32(CloseCode::Busy as u32);
    assert!(
        matches!(&closed, quinn::ConnectionError::ApplicationClosed(close) if close.error_code == busy),
        "{closed}"
    );
    let (_session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    assert!(next_frame(&mut frames).await.keyframe);
    drop(idle);
}

#[tokio::test(flavor = "multi_thread")]
async fn names_from_the_network_are_cleaned_where_they_arrive() {
    let fixture = start_host(FakePlatform::default());
    let client = Identity::generate().unwrap();
    let pin = fixture.host.open_pairing();
    pair(&client, &fixture.address, "PC\u{1b}]0;owned\u{7}", &pin)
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
async fn a_capture_that_stops_ends_the_session() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (session, incoming) = open_session(&client, &known, options()).await.unwrap();
    let mut frames = incoming.frames;
    next_frame(&mut frames).await;
    fixture.platform.sinks.lock().unwrap()[0].capture_stopped();
    let reason = tokio::time::timeout(WAIT, session.closed()).await.unwrap();
    assert!(
        matches!(reason, NetError::Closed(CloseCode::CaptureStopped)),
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
    let (mut watch, presence) = PresenceWatch::open(&client, &known).await.unwrap();
    let (mut other_watch, _) = PresenceWatch::open(&other, &other_known).await.unwrap();
    assert_eq!(presence.host_name, "Test Mac");
    assert_eq!(presence.streaming, Streaming::Nobody);
    assert_eq!(presence.machine, Some(Machine::Laptop));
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
    let stranger = Identity::generate().unwrap();
    let error = PresenceWatch::open(&stranger, &known).await.err().unwrap();
    assert!(
        matches!(error, NetError::Closed(CloseCode::NotPaired)),
        "{error}"
    );

    let (mut watch, _) = PresenceWatch::open(&client, &known).await.unwrap();
    assert!(fixture.host.unpair(client.fingerprint()).unwrap());
    let error = tokio::time::timeout(WAIT, watch.changed())
        .await
        .unwrap()
        .err()
        .unwrap();
    assert!(
        matches!(error, NetError::Closed(CloseCode::NotPaired)),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn presence_reports_an_unanswered_address() {
    let client = Identity::generate().unwrap();
    // Nothing listens here, so the handshake waits out the idle timeout.
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let known = KnownHost {
        name: "Gone Mac".into(),
        address: silent.local_addr().unwrap().to_string(),
        fingerprint: Fingerprint([4; 32]),
    };
    let error = PresenceWatch::open(&client, &known).await.err().unwrap();
    assert!(error.is_unanswered(), "{error}");
}

/// Pushes a packet into `sink` every 5 ms, each captured 5 ms before it is pushed, until the
/// returned flag is set.
fn play_sound(sink: AudioSink) -> Arc<AtomicBool> {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = Arc::clone(&stop);
    std::thread::spawn(move || {
        while !stopped.load(Ordering::Acquire) && !sink.is_closed() {
            sink.push(EncodedAudio {
                data: Bytes::from_static(&[1, 2, 3]),
                captured_at: std::time::Instant::now() - Duration::from_millis(5),
            });
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    stop
}

async fn next_sound(sound: &mut mpsc::Receiver<SoundPacket>) -> SoundPacket {
    tokio::time::timeout(WAIT, sound.recv())
        .await
        .expect("sound in time")
        .expect("sound in the session")
}

/// Whether any sound arrives within a while.
async fn silent(sound: &mut mpsc::Receiver<SoundPacket>) -> bool {
    tokio::time::timeout(Duration::from_millis(300), sound.recv())
        .await
        .is_err()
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
    let stop = play_sound(sink);

    let first = next_sound(&mut sound).await;
    let mut last = first.seq;
    for _ in 0..10 {
        let packet = next_sound(&mut sound).await;
        assert!(packet.seq > last, "loopback keeps packets in order");
        assert_eq!(&packet.data[..], [1, 2, 3]);
        last = packet.seq;
    }
    // Once a pong relates the clocks, each packet says when it was captured on the client's.
    let packet = tokio::time::timeout(WAIT, async {
        loop {
            let packet = next_sound(&mut sound).await;
            if packet.captured_us.is_some() {
                return packet;
            }
        }
    })
    .await
    .expect("related clocks in time");
    let age = session.clock.now_us() as i64 - packet.captured_us.unwrap();
    assert!(
        (0..100_000).contains(&age),
        "captured {age} µs before it arrived"
    );

    session.input.set_sound(false);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut last = packet.seq;
    while let Ok(packet) = sound.try_recv() {
        last = packet.seq;
    }
    assert!(silent(&mut sound).await, "no sound while muted");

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
