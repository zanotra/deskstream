//! Opening a session with a host on loopback: what the device thread makes meanwhile, and what
//! becomes of the session when that fails.

// Helpers here unwrap too: a panic in a test is its failure report.
#![allow(clippy::unwrap_used)]

use std::net::SocketAddr;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use deskstream_client::View;
use deskstream_client::data::Data;
use deskstream_client::decoding::Decoding;
use deskstream_client::session::{self, Gpu, Opened, Screen};
use deskstream_client::stats::Startup;
use deskstream_net::host::{
    Host, HostPlatform, PlatformSession, PlatformStream, SessionRequest, View as Wanted,
};
use deskstream_net::identity::Identity;
use deskstream_net::store::{KnownHost, PairedClients};
use deskstream_net::{
    AudioSink, Clipboard, CursorSink, FrameSink, MicrophonePacket, ReceivedFiles, pair, transport,
};
use deskstream_proto::audio::{ClientAudio, HostAudio};
use deskstream_proto::control::{
    DisplayId, Fit, Machine, Os, Slot, StreamInfo, Target, VideoFormat,
};
use deskstream_proto::input::InputEvent;

/// Shorter than the 8 s after which a host gives up on a client that went without a word.
const WAIT: Duration = Duration::from_secs(5);

/// Something one thread waits for another to reach.
struct Gate {
    reached: Mutex<bool>,
    changed: Condvar,
}

impl Gate {
    const fn new() -> Self {
        Self {
            reached: Mutex::new(false),
            changed: Condvar::new(),
        }
    }

    fn reach(&self) {
        *self.reached.lock().unwrap() = true;
        self.changed.notify_all();
    }

    /// Whether it was reached in time.
    fn wait(&self) -> bool {
        let reached = self.reached.lock().unwrap();
        *self
            .changed
            .wait_timeout_while(reached, WAIT, |reached| !*reached)
            .unwrap()
            .0
    }
}

/// Decodes HEVC, on a GPU without a device.
fn decodes(gpu: String, screen: (u32, u32)) -> Decoding {
    Decoding {
        gpu,
        screen,
        formats: vec![(VideoFormat::HevcMain, None)],
    }
}

/// A host that starts a session once `start` lets it.
struct FakeHost {
    start: fn() -> Result<(), String>,
}

struct FakeSession;

/// Holds its sink as a capture would, and sends nothing.
struct FakeStream {
    _sink: FrameSink,
}

impl HostPlatform for FakeHost {
    fn formats(&self) -> Vec<VideoFormat> {
        vec![VideoFormat::HevcMain]
    }

    fn makes_displays(&self) -> bool {
        false
    }

    fn start_session(
        &self,
        _: &SessionRequest,
        _: CursorSink,
        _: AudioSink,
    ) -> Result<Box<dyn PlatformSession>, String> {
        (self.start)()?;
        Ok(Box::new(FakeSession))
    }

    fn clipboard(&self) -> Option<Arc<dyn Clipboard>> {
        None
    }

    fn lock_screen(&self) -> Result<(), String> {
        Ok(())
    }

    fn received_files(&self) -> Option<ReceivedFiles> {
        None
    }
}

impl PlatformSession for FakeSession {
    fn audio(&self) -> HostAudio {
        HostAudio::default()
    }

    fn input(&self, _: Slot, _: InputEvent) {}

    fn microphone(&self, _: MicrophonePacket) {}

    fn made(&self) -> Vec<Option<DisplayId>> {
        Vec::new()
    }

    fn open(
        &self,
        _: Slot,
        _: &Wanted,
        sink: FrameSink,
    ) -> Result<Box<dyn PlatformStream>, String> {
        sink.begin_stream(1920, 1080);
        Ok(Box::new(FakeStream { _sink: sink }))
    }
}

impl PlatformStream for FakeStream {
    fn info(&self) -> StreamInfo {
        StreamInfo {
            format: VideoFormat::HevcMain,
            width: 1920,
            height: 1080,
            fps: 60,
            display: DisplayId(1),
            bitrate: 20_000_000,
        }
    }

    fn restart(&self, _: VideoFormat, _: Fit, _: u32) -> Result<StreamInfo, String> {
        Ok(self.info())
    }

    fn show(&self, _: Target) -> Result<StreamInfo, String> {
        Ok(self.info())
    }

    fn set_paused(&self, _: bool) {}
}

/// A client paired with a host on loopback.
struct Fixture {
    runtime: tokio::runtime::Runtime,
    host: Host,
    known: KnownHost,
    data: Data,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new(start: fn() -> Result<(), String>) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let data = Data::open(Some(dir.path().join("client"))).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (host, known) = runtime.block_on(async {
            let host = Host::new(
                "Test PC".into(),
                Os::Windows,
                Some(Machine::Tower),
                PairedClients::load(dir.path().join("clients.json")).unwrap(),
                Arc::new(FakeHost { start }),
                tokio::runtime::Handle::current(),
            );
            let listen = SocketAddr::from(([127, 0, 0, 1], 0));
            let endpoint =
                transport::host_endpoint(&Identity::generate().unwrap(), listen).unwrap();
            let address = endpoint.local_addr().unwrap().to_string();
            let serving = host.clone();
            tokio::spawn(async move { serving.serve(endpoint).await });
            let pin = host.open_pairing();
            let identity = data.identity().unwrap();
            let known = pair(&identity, &address, "Test Mac", None, &pin)
                .await
                .unwrap();
            (host, known)
        });
        Self {
            runtime,
            host,
            known,
            data,
            _dir: dir,
        }
    }

    fn open<G: Gpu>(&self) -> Result<Opened<G::Drawing>> {
        let settings = self.data.settings().unwrap();
        session::open::<G>(
            &self.data,
            &self.known,
            &self.runtime,
            &View {
                settings: settings.for_device(self.known.fingerprint),
                close_after: None,
                end_with_stdin: false,
                max_frame_bytes: None,
                show: None,
            },
            Screen {
                width: 1920,
                height: 1080,
                refresh: 60,
            },
            Vec::new(),
            Startup::new(Instant::now()),
            || ClientAudio {
                sound: false,
                microphone: false,
            },
            None,
        )
    }

    /// Waits for the host to have no session.
    fn ended(&self) {
        let mut status = self.host.status();
        self.runtime.block_on(async {
            tokio::time::timeout(WAIT, status.wait_for(|status| status.session.is_none()))
                .await
                .expect("the host's session ends")
                .unwrap();
        });
    }
}

#[test]
fn what_draws_is_made_after_the_hello_and_before_the_host_accepts() {
    static ASKED: Gate = Gate::new();
    static MADE: Gate = Gate::new();

    struct Waiting;
    impl Gpu for Waiting {
        type Device = ();
        type Drawing = &'static str;

        fn identity() -> Result<String> {
            Ok("gpu".into())
        }

        fn device() -> Result<()> {
            Ok(())
        }

        fn measure((): &(), gpu: String, screen: (u32, u32)) -> Result<Decoding> {
            Ok(decodes(gpu, screen))
        }

        fn drawing((): ()) -> Result<&'static str> {
            anyhow::ensure!(ASKED.wait(), "a first session's hello waited for this");
            MADE.reach();
            Ok("made")
        }
    }

    let fixture = Fixture::new(|| {
        ASKED.reach();
        if MADE.wait() {
            Ok(())
        } else {
            Err("making what draws waited for the host to accept".into())
        }
    });
    let opened = fixture.open::<Waiting>().unwrap();
    assert_eq!(opened.drawing, "made");
}

/// Its device cannot draw, as when the shaders do not compile.
struct Undrawable;

impl Gpu for Undrawable {
    type Device = ();
    type Drawing = ();

    fn identity() -> Result<String> {
        Ok("gpu".into())
    }

    fn device() -> Result<()> {
        Ok(())
    }

    fn measure((): &(), gpu: String, screen: (u32, u32)) -> Result<Decoding> {
        Ok(decodes(gpu, screen))
    }

    fn drawing((): ()) -> Result<()> {
        anyhow::bail!("the shaders did not compile")
    }
}

#[test]
fn shaders_that_do_not_compile_end_the_session_and_say_why() {
    let fixture = Fixture::new(|| Ok(()));
    let error = fixture.open::<Undrawable>().err().unwrap();
    assert_eq!(format!("{error:#}"), "the shaders did not compile");
    fixture.ended();
}

#[test]
fn a_refusal_is_told_even_when_the_shaders_fail_too() {
    let fixture = Fixture::new(|| Err("the screen is locked".into()));
    let error = format!("{:#}", fixture.open::<Undrawable>().err().unwrap());
    assert!(error.contains("the screen is locked"), "{error}");
    assert!(!error.contains("shaders"), "{error}");
}
