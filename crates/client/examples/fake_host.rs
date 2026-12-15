//! A stand-in host for testing the client without a Mac: streams the pictures of an Annex B file
//! at a fixed rate, in a loop, with a 440 Hz tone as its sound, and prints the input it receives
//! and how much microphone arrives.
//!
//! cargo run -p macstream-client --example fake_host -- <file> <width>x<height> [listen address] [format]
//!
//! The format, such as hevc-444-10, is what the file holds; HEVC 4:2:0 or H.264 when left out.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use macstream_audio::{Encoder, FRAME_SAMPLES, SAMPLE_RATE, SOUND_BITRATE, SOUND_CHANNELS};
use macstream_client::annexb;
use macstream_client::cli::codec_from_extension;
use macstream_net::host::{Host, HostPlatform, PlatformSession, StreamRequest};
use macstream_net::identity::Identity;
use macstream_net::store::PairedClients;
use macstream_net::{
    AudioSink, CursorSink, EncodedAudio, EncodedFrame, FrameSink, MicrophonePacket, transport,
};
use macstream_proto::audio::HostAudio;
use macstream_proto::control::{Codec, Machine, StreamInfo, VideoFormat};
use macstream_proto::input::InputEvent;

const FPS: u32 = 60;

struct FilePlatform {
    units: Arc<Vec<(Bytes, bool)>>,
    format: VideoFormat,
    size: (u32, u32),
}

struct FileSession {
    info: StreamInfo,
    audio: HostAudio,
    stop: Arc<AtomicBool>,
    microphone: AtomicU64,
}

impl PlatformSession for FileSession {
    fn info(&self) -> StreamInfo {
        self.info
    }

    fn audio(&self) -> HostAudio {
        self.audio
    }

    fn input(&self, event: InputEvent) {
        println!("input: {event:?}");
    }

    fn microphone(&self, packet: MicrophonePacket) {
        let count = self.microphone.fetch_add(1, Ordering::Relaxed) + 1;
        if count.is_multiple_of(500) {
            println!(
                "microphone: {count} packets, the last {} bytes",
                packet.data.len()
            );
        }
    }

    fn restart(&self, _: VideoFormat, _: u32) -> Result<StreamInfo, String> {
        Err("a file cannot be encoded again".to_owned())
    }
}

impl Drop for FileSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

impl HostPlatform for FilePlatform {
    fn formats(&self) -> Vec<VideoFormat> {
        vec![self.format]
    }

    fn start_session(
        &self,
        request: &StreamRequest,
        sink: FrameSink,
        // The file's video has no pointer; the client shows none.
        _cursor: CursorSink,
        sound: AudioSink,
    ) -> Result<Box<dyn PlatformSession>, String> {
        println!(
            "streaming to a client that shows up to {}x{} at {} fps",
            request.max_width, request.max_height, request.max_fps
        );
        sink.begin_stream(self.size.0, self.size.1);
        let codec = self.format.codec();
        let stop = Arc::new(AtomicBool::new(false));
        if request.audio.sound {
            play_tone(sound, Arc::clone(&stop))?;
        }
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
                    codec,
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
                format: self.format,
                width: self.size.0,
                height: self.size.1,
                fps: FPS,
            },
            audio: HostAudio {
                sound: request.audio.sound,
                microphone: request.audio.microphone,
            },
            stop,
            microphone: AtomicU64::new(0),
        }))
    }
}

/// Sends a 440 Hz tone, a packet at a time on the packet's own schedule, as a capture would.
fn play_tone(sink: AudioSink, stop: Arc<AtomicBool>) -> Result<(), String> {
    let mut encoder =
        Encoder::new(SOUND_CHANNELS, SOUND_BITRATE).map_err(|error| error.to_string())?;
    std::thread::spawn(move || {
        let started = Instant::now();
        let mut phase = 0.0f64;
        let mut block = Vec::with_capacity(FRAME_SAMPLES * SOUND_CHANNELS);
        let mut sent = 0u64;
        while !stop.load(Ordering::Acquire) && !sink.is_closed() {
            block.clear();
            for _ in 0..FRAME_SAMPLES {
                let value = (phase * std::f64::consts::TAU).sin() as f32 * 0.25;
                block.extend_from_slice(&[value; SOUND_CHANNELS]);
                phase = (phase + 440.0 / f64::from(SAMPLE_RATE)).fract();
            }
            let captured_at = Instant::now();
            let encoded = encoder.push(&block, captured_at, |data, captured_at| {
                sink.push(EncodedAudio {
                    data: Bytes::copy_from_slice(data),
                    captured_at,
                });
            });
            if let Err(error) = encoded {
                println!("tone stopped: {error}");
                return;
            }
            sent += 1;
            let due = started + Duration::from_millis(sent * 10);
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
    });
    Ok(())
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
    let usage = "usage: fake_host <file> <width>x<height> [listen address] [format]";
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
    let format = match args.next() {
        Some(id) => id.parse::<VideoFormat>().map_err(anyhow::Error::msg)?,
        None if codec == Codec::Hevc => VideoFormat::HevcMain,
        None => VideoFormat::H264,
    };
    anyhow::ensure!(
        format.codec() == codec,
        "{} is not {}",
        file.display(),
        format.name()
    );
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
        format,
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
