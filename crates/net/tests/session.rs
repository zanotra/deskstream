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
use macstream_net::{EncodedFrame, FrameSink, Frames, NetError, VideoFrame, pair, transport};
use macstream_proto::CloseCode;
use macstream_proto::control::{Codec, CursorImage, Machine, PairRefusal, StreamInfo, Streaming};
use macstream_proto::input::{InputEvent, MouseButton};

const WAIT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct FakePlatform {
    inputs: Arc<Mutex<Vec<InputEvent>>>,
    requests: Mutex<Vec<StreamRequest>>,
    refuse: Option<String>,
    /// Sessions running now, and whether a session ever started while another still ran.
    running: Arc<AtomicUsize>,
    overlapped: AtomicBool,
    sinks: Mutex<Vec<FrameSink>>,
    cursors: Mutex<Vec<CursorSink>>,
}

/// Stands in for a capture: a thread pushing numbered frames until the session drops.
struct FakeSession {
    info: StreamInfo,
    inputs: Arc<Mutex<Vec<InputEvent>>>,
    running: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
}

impl PlatformSession for FakeSession {
    fn info(&self) -> StreamInfo {
        self.info
    }

    fn input(&self, event: InputEvent) {
        self.inputs.lock().unwrap().push(event);
    }
}

impl Drop for FakeSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        // A real capture takes a while to stop; this makes a session that starts too early
        // overlap with it.
        std::thread::sleep(Duration::from_millis(100));
        self.inputs.lock().unwrap().push(InputEvent::ReleaseAll);
        self.running.fetch_sub(1, Ordering::AcqRel);
    }
}

impl HostPlatform for FakePlatform {
    fn start_session(
        &self,
        request: &StreamRequest,
        sink: FrameSink,
        cursor: CursorSink,
    ) -> Result<Box<dyn PlatformSession>, String> {
        self.requests.lock().unwrap().push(request.clone());
        self.cursors.lock().unwrap().push(cursor);
        if let Some(reason) = &self.refuse {
            return Err(reason.clone());
        }
        self.sinks.lock().unwrap().push(sink.clone());
        if self.running.fetch_add(1, Ordering::AcqRel) != 0 {
            self.overlapped.store(true, Ordering::Release);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut index = 0u64;
            while !stopped.load(Ordering::Acquire) && !sink.is_closed() {
                let keyframe = sink.take_keyframe_request();
                sink.push(EncodedFrame {
                    data: Bytes::from(index.to_le_bytes().to_vec()),
                    keyframe,
                    encode_us: 1_000,
                    encoded_at: std::time::Instant::now(),
                });
                index += 1;
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        Ok(Box::new(FakeSession {
            info: StreamInfo {
                codec: request.decoders[0],
                width: 640,
                height: 360,
                fps: 60,
            },
            inputs: Arc::clone(&self.inputs),
            running: Arc::clone(&self.running),
            stop,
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
        decoders: vec![Codec::Hevc, Codec::H264],
        max_width: 2560,
        max_height: 1440,
        max_fps: 120,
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
) -> macstream_net::Result<(client::ClientSession, Frames)> {
    client::connect(client, known).await?.start(options()).await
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
    let error = open_session(&stranger, &known).await.err().unwrap();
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
    let error = open_session(&client, &known).await.err().unwrap();
    assert!(matches!(error, NetError::Connection(_)), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn session_streams_frames_in_order_and_carries_input() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (session, mut frames) = open_session(&client, &known).await.unwrap();
    assert_eq!(session.host_name, "Test Mac");
    assert_eq!(session.stream.borrow().codec, Codec::Hevc);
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
    let (first, mut first_frames) = open_session(&client, &known).await.unwrap();
    next_frame(&mut first_frames).await;
    let (_second, mut second_frames) = open_session(&client, &known).await.unwrap();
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
    let error = open_session(&client, &known).await.err().unwrap();
    assert!(
        matches!(&error, NetError::SessionRefused(reason) if reason == "screen recording is not allowed"),
        "{error}"
    );
    no_session(&fixture).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn unpairing_ends_the_clients_session() {
    let fixture = start_host(FakePlatform::default());
    let (client, known) = paired(&fixture).await;
    let (session, mut frames) = open_session(&client, &known).await.unwrap();
    next_frame(&mut frames).await;
    assert!(fixture.host.unpair(client.fingerprint()).unwrap());
    let reason = tokio::time::timeout(WAIT, session.closed()).await.unwrap();
    assert!(
        matches!(reason, NetError::Closed(CloseCode::NotPaired)),
        "{reason}"
    );
    let error = open_session(&client, &known).await.err().unwrap();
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
    let (_session, mut frames) = open_session(&client, &known).await.unwrap();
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
    let (_session, mut frames) = open_session(&client, &known).await.unwrap();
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
    let (session, mut frames) = open_session(&client, &known).await.unwrap();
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
    let (session, mut frames) = open_session(&client, &known).await.unwrap();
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
    let (session, mut frames) = open_session(&client, &known).await.unwrap();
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

    let (session, mut frames) = open_session(&client, &known).await.unwrap();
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
