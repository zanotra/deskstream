//! A host on loopback with a fake platform behind it, and a client paired with it.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use deskstream_client::View;
use deskstream_client::data::Data;
use deskstream_client::session::{self, Gpu, Network, Opened, Screen};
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
const HEARD: Duration = Duration::from_secs(4);

/// Starts a session once `start` lets it.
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
pub struct Fixture {
    runtime: tokio::runtime::Runtime,
    host: Host,
    known: KnownHost,
    data: Data,
    _dir: tempfile::TempDir,
}

impl Fixture {
    pub fn new(start: fn() -> Result<(), String>) -> Self {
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

    /// Opens a session on `network`.
    pub fn open<G: Gpu>(&self, network: &Network) -> Result<Opened<G::Drawing>> {
        let settings = self.data.settings().unwrap();
        session::open::<G>(
            &self.data,
            &self.known,
            network,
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

    /// Waits for the host to be in session, which it says a moment after it accepts.
    pub fn started(&self) {
        self.in_session(true);
    }

    /// Waits for the host to have no session.
    pub fn ended(&self) {
        self.in_session(false);
    }

    fn in_session(&self, wanted: bool) {
        let mut status = self.host.status();
        let reached = status.wait_for(|status| status.session.is_some() == wanted);
        self.runtime.block_on(async {
            tokio::time::timeout(HEARD, reached)
                .await
                .unwrap_or_else(|_| {
                    panic!("waited too long for the host to be in session: {wanted}")
                })
                .unwrap();
        });
    }
}
