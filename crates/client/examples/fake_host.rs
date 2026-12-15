//! A stand-in host for testing the client without a Mac: streams the pictures of an Annex B file
//! at a fixed rate, in a loop, and prints the input it receives.
//!
//! cargo run -p macstream-client --example fake_host -- <file> <width>x<height> [listen address]

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use macstream_client::annexb;
use macstream_client::cli::codec_from_extension;
use macstream_net::host::{Host, HostPlatform, PlatformSession, StreamRequest};
use macstream_net::identity::Identity;
use macstream_net::store::PairedClients;
use macstream_net::{CursorSink, EncodedFrame, FrameSink, transport};
use macstream_proto::control::{Codec, Machine, StreamInfo};
use macstream_proto::input::InputEvent;

const FPS: u32 = 60;

struct FilePlatform {
    units: Arc<Vec<(Bytes, bool)>>,
    codec: Codec,
    size: (u32, u32),
}

struct FileSession {
    info: StreamInfo,
    stop: Arc<AtomicBool>,
}

impl PlatformSession for FileSession {
    fn info(&self) -> StreamInfo {
        self.info
    }

    fn input(&self, event: InputEvent) {
        println!("input: {event:?}");
    }
}

impl Drop for FileSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl HostPlatform for FilePlatform {
    fn start_session(
        &self,
        request: &StreamRequest,
        sink: FrameSink,
        // The file's video has no pointer; the client shows none.
        _cursor: CursorSink,
    ) -> Result<Box<dyn PlatformSession>, String> {
        if !request.decoders.contains(&self.codec) {
            return Err(format!("the client cannot decode {}", self.codec.name()));
        }
        println!(
            "streaming to a client that shows up to {}x{} at {} fps",
            request.max_width, request.max_height, request.max_fps
        );
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let units = Arc::clone(&self.units);
        std::thread::spawn(move || {
            let started = Instant::now();
            let mut index = 0usize;
            let mut sent = 0u64;
            while !stopped.load(Ordering::Acquire) && !sink.is_closed() {
                // A file cannot make a keyframe on request, so skip ahead to its next one.
                if sink.take_keyframe_request() {
                    while !units[index].1 {
                        index = (index + 1) % units.len();
                    }
                }
                let (data, keyframe) = &units[index];
                sink.push(EncodedFrame {
                    data: data.clone(),
                    keyframe: *keyframe,
                    // A file takes no time to capture or encode.
                    encode_us: 0,
                    encoded_at: Instant::now(),
                });
                index = (index + 1) % units.len();
                sent += 1;
                let due = started + Duration::from_secs_f64(sent as f64 / f64::from(FPS));
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
            }
            println!("stream stopped after {sent} frames");
        });
        Ok(Box::new(FileSession {
            info: StreamInfo {
                codec: self.codec,
                width: self.size.0,
                height: self.size.1,
                fps: FPS,
            },
            stop,
        }))
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let mut args = std::env::args().skip(1);
    let usage = "usage: fake_host <file> <width>x<height> [listen address]";
    let file = PathBuf::from(args.next().context(usage)?);
    let size: macstream_client::cli::Size = args
        .next()
        .context(usage)?
        .parse()
        .map_err(anyhow::Error::msg)?;
    let listen: SocketAddr = match args.next() {
        Some(address) => address.parse().context("listen address is not IP:port")?,
        None => transport::default_listen_addr(),
    };
    let codec = codec_from_extension(&file).context("name the file .h265 or .h264")?;
    let bytes =
        std::fs::read(&file).with_context(|| format!("could not read {}", file.display()))?;
    let units: Vec<(Bytes, bool)> = annexb::access_units(&bytes, codec)
        .into_iter()
        .map(|unit| (Bytes::copy_from_slice(unit.data), unit.keyframe))
        .collect();
    anyhow::ensure!(
        units.first().is_some_and(|unit| unit.1),
        "the file must start with a keyframe"
    );

    let dir = tempfile_dir()?;
    let identity = Identity::load_or_create(&dir)?;
    let clients = PairedClients::load(dir.join("clients.json"))?;
    let platform = Arc::new(FilePlatform {
        units: Arc::new(units),
        codec,
        size: (size.width, size.height),
    });
    let host = Host::new(
        "Fake Mac".into(),
        Some(Machine::Compact),
        clients,
        platform,
        tokio::runtime::Handle::current(),
    );
    let endpoint = transport::host_endpoint(&identity, listen)?;
    println!(
        "listening on {}; pairing PIN {}",
        endpoint.local_addr()?,
        host.open_pairing()
    );
    let mut status = host.status();
    tokio::spawn(async move {
        while status.changed().await.is_ok() {
            println!("status: {:?}", *status.borrow());
        }
    });
    host.serve(endpoint).await;
    Ok(())
}

/// The fake host keeps its identity and paired clients for its own lifetime only.
fn tempfile_dir() -> Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("macstream-fake-host-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}
