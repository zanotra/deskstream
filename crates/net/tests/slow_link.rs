//! A session over a link that carries less than its video: real QUIC through a relay that takes
//! its time over every packet, with a fake encoder that fills its bitrate.

// Helpers here unwrap too: a panic in a test is its failure report.
#![allow(clippy::unwrap_used)]

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use deskstream_net::client::{self, SessionOptions};
use deskstream_net::host::{
    Host, HostPlatform, PlatformSession, PlatformStream, SessionRequest, View,
};
use deskstream_net::identity::Identity;
use deskstream_net::store::PairedClients;
use deskstream_net::{
    AudioSink, Clipboard, CursorSink, EncodedFrame, FrameSink, MicrophonePacket, ReceivedFiles,
    pair, transport,
};
use deskstream_proto::audio::{ClientAudio, HostAudio};
use deskstream_proto::control::{
    Display, DisplayBounds, DisplayId, Fit, Os, SessionRequests, Slot, StreamInfo, Target,
    VideoFormat,
};
use deskstream_proto::input::InputEvent;
use deskstream_proto::share::Sharing;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

const DISPLAY: DisplayId = DisplayId(1);
const FORMAT: VideoFormat = VideoFormat::HevcMain;
const FPS: u32 = 50;
/// Bits a second.
const VIDEO: u32 = 40_000_000;
const LINK: f64 = 16e6;
/// The most the relay holds back before it drops packets, as a router does.
const BUFFER: Duration = Duration::from_millis(60);
const KEYFRAME_BYTES: usize = 200_000;

/// Every frame is a busy one, and starts with when it was made.
struct BusyScreen {
    epoch: Instant,
    sink: Arc<Mutex<Option<FrameSink>>>,
}

impl HostPlatform for BusyScreen {
    fn formats(&self) -> Vec<VideoFormat> {
        vec![FORMAT]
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
        Ok(Box::new(Self {
            epoch: self.epoch,
            sink: Arc::clone(&self.sink),
        }))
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

impl PlatformSession for BusyScreen {
    fn audio(&self) -> HostAudio {
        HostAudio::default()
    }

    fn input(&self, _: Slot, _: InputEvent) {}

    fn microphone(&self, _: MicrophonePacket) {}

    fn made(&self) -> Vec<Option<DisplayId>> {
        Vec::new()
    }

    fn open(&self, _: Slot, _: &View, sink: FrameSink) -> Result<Box<dyn PlatformStream>, String> {
        *self.sink.lock().unwrap() = Some(sink.clone());
        sink.begin_stream(1920, 1080);
        let stop = Arc::new(AtomicBool::new(false));
        let (stopped, epoch) = (Arc::clone(&stop), self.epoch);
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Acquire) && !sink.is_closed() {
                let keyframe = sink.take_keyframe_request();
                let bytes = if keyframe {
                    KEYFRAME_BYTES
                } else {
                    (sink.bitrate(VIDEO) / FPS / 8) as usize
                };
                let mut data = vec![0; bytes];
                data[..8].copy_from_slice(&(epoch.elapsed().as_micros() as u64).to_le_bytes());
                sink.push(EncodedFrame {
                    codec: FORMAT.codec(),
                    data: Bytes::from(data),
                    keyframe,
                    encode_us: 0,
                    encoded_at: Instant::now(),
                });
                std::thread::sleep(Duration::from_secs(1) / FPS);
            }
        });
        Ok(Box::new(BusyStream(stop)))
    }
}

struct BusyStream(Arc<AtomicBool>);

impl PlatformStream for BusyStream {
    fn info(&self) -> StreamInfo {
        StreamInfo {
            format: FORMAT,
            width: 1920,
            height: 1080,
            fps: FPS,
            display: DISPLAY,
            bitrate: VIDEO,
        }
    }

    fn restart(&self, _: VideoFormat, _: Fit, _: u32) -> Result<StreamInfo, String> {
        Err("this encoder never restarts".into())
    }

    fn show(&self, _: Target) -> Result<StreamInfo, String> {
        Err("there is no other display".into())
    }
}

impl Drop for BusyStream {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Passes a client's packets on to `host`, and the host's back at [`LINK`]. Returns where the
/// client connects.
async fn slow_link(host: SocketAddr) -> SocketAddr {
    let near = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
    let far = Arc::new(UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap());
    far.connect(host).await.unwrap();
    let address = near.local_addr().unwrap();
    let (client, mut known) = tokio::sync::watch::channel(None);
    let (carry, mut carried) = mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
    let (from_client, to_host) = (Arc::clone(&near), Arc::clone(&far));
    // Each ends with the test's runtime. A socket error here only loses a packet, as links do.
    tokio::spawn(async move {
        let mut packet = [0; 65_536];
        loop {
            if let Ok((len, from)) = from_client.recv_from(&mut packet).await {
                client.send_replace(Some(from));
                let _ = to_host.send(&packet[..len]).await;
            }
        }
    });
    tokio::spawn(async move {
        let mut packet = [0; 65_536];
        let mut free = tokio::time::Instant::now();
        loop {
            if let Ok(len) = far.recv(&mut packet).await {
                let now = tokio::time::Instant::now();
                free = free.max(now);
                if free - now < BUFFER {
                    free += Duration::from_secs_f64(len as f64 * 8.0 / LINK);
                    let _ = carry.send((free, packet[..len].to_vec()));
                }
            }
        }
    });
    tokio::spawn(async move {
        while let Some((due, packet)) = carried.recv().await {
            tokio::time::sleep_until(due).await;
            let client = known.wait_for(Option::is_some).await.unwrap().unwrap();
            let _ = near.send_to(&packet, client).await;
        }
    });
    address
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_slower_than_the_video_keeps_the_picture_current() {
    let dir = tempfile::tempdir().unwrap();
    let identity = Identity::generate().unwrap();
    let epoch = Instant::now();
    let sink = Arc::<Mutex<Option<FrameSink>>>::default();
    let host = Host::new(
        "Host".into(),
        Os::MacOs,
        None,
        PairedClients::load(dir.path().join("clients.json")).unwrap(),
        Arc::new(BusyScreen {
            epoch,
            sink: Arc::clone(&sink),
        }),
        tokio::runtime::Handle::current(),
    );
    host.set_displays(vec![Display {
        id: DISPLAY,
        name: "Built-in".into(),
        bounds: DisplayBounds {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        },
        pixels: (1920, 1080),
        refresh_hz: 60,
        main: true,
        for_session: false,
        yours: false,
    }]);
    let endpoint =
        transport::host_endpoint(&identity, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
    let address = endpoint.local_addr().unwrap();
    let serving = host.clone();
    tokio::spawn(async move { serving.serve(endpoint).await });

    let me = Identity::generate().unwrap();
    let pin = host.open_pairing();
    let mut known = pair(&me, &address.to_string(), "Host", None, &pin)
        .await
        .unwrap();
    known.address = slow_link(address).await.to_string();
    let options = SessionOptions {
        formats: vec![FORMAT],
        fit: Fit {
            max_width: 1920,
            max_height: 1080,
            max_fps: FPS,
            max_frame_bytes: None,
        },
        audio: ClientAudio {
            sound: false,
            microphone: false,
        },
        sharing: Sharing { clipboard: false },
        clipboard: None,
        show: None,
        make: Vec::new(),
        max_bitrate: None,
        requests: SessionRequests::default(),
    };
    let connecting = client::connect(&me, &known, None).await.unwrap();
    let (_session, incoming) = connecting.start(options).await.unwrap();
    let mut frames = incoming.frames;

    let started = Instant::now();
    let mut ages = Vec::new();
    while started.elapsed() < Duration::from_secs(6) {
        let next = tokio::time::timeout(Duration::from_secs(3), frames.recv());
        let frame = next.await.expect("a frame in time").expect("open session");
        let made = u64::from_le_bytes(frame.data[..8].try_into().unwrap());
        let age = epoch.elapsed() - Duration::from_micros(made);
        // The opening keyframe and the first moments fill the link before anything is known of it.
        if started.elapsed() > Duration::from_secs(3) {
            ages.push(age);
        }
    }
    ages.sort();
    let (typical, oldest) = (ages[ages.len() / 2], ages[ages.len() - 1]);
    let bitrate = sink.lock().unwrap().as_ref().unwrap().bitrate(VIDEO);
    let summary = format!(
        "{} frames in 3 s, {typical:?} old, at most {oldest:?}, at {bitrate} bits a second",
        ages.len()
    );
    println!("{summary}");
    // On an idle machine frames are about 20 ms old. This runs in real time, so a busy one adds to
    // that. Without the age limit they are about 1.8 s old, and with nothing held back none come.
    assert!(typical < Duration::from_secs(1), "{summary}");
    assert!(oldest < Duration::from_secs(2), "{summary}");
    assert!(ages.len() > 50, "{summary}");
    assert!(bitrate < VIDEO / 2, "{summary}");
}
