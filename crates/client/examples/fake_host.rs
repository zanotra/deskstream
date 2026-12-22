//! A stand-in host for testing the client without a Mac: streams the pictures of an Annex B file
//! at a fixed rate, in a loop, with a 440 Hz tone as its sound, and prints the input it receives.
//! It lists two displays, both showing the file, and makes a third on asking, so switching
//! between them, and streaming several at once, can be tried.
//! It plays the client's microphone to a stand-in device read every 10 ms, and says when the
//! session ends how late the microphone played and what pitch it heard.
//!
//! cargo run -p deskstream-client --example fake_host -- <file> <width>x<height>[@fps] [listen address] [format]
//!
//! The format, such as hevc-444-10, is what the file holds; HEVC 4:2:0 or H.264 when left out.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use bytes::Bytes;
use deskstream_audio::{
    Encoder, FRAME_SAMPLES, MICROPHONE_CHANNELS, Playout, SAMPLE_RATE, SOUND_BITRATE,
    SOUND_CHANNELS,
};
use deskstream_client::annexb;
use deskstream_client::cli::codec_from_extension;
use deskstream_net::host::{
    Host, HostPlatform, PlatformSession, PlatformStream, SessionRequest, View,
};
use deskstream_net::identity::Identity;
use deskstream_net::store::PairedClients;
use deskstream_net::{
    AudioSink, CursorSink, EncodedAudio, EncodedFrame, FrameSink, MicrophonePacket, transport,
};
use deskstream_proto::audio::HostAudio;
use deskstream_proto::control::{
    Codec, Display, DisplayBounds, DisplayId, Fit, Machine, Os, Slot, StreamInfo, Target,
    VideoFormat,
};
use deskstream_proto::input::InputEvent;

const DEFAULT_FPS: u32 = 60;
const BITRATE: u32 = 20_000_000;
/// The display a session asks to be made shows the file too, under this id it never lists.
const MADE: DisplayId = DisplayId(100);

struct FilePlatform {
    units: Arc<Vec<(Bytes, bool)>>,
    format: VideoFormat,
    size: (u32, u32),
    fps: u32,
}

struct FileSession {
    units: Arc<Vec<(Bytes, bool)>>,
    format: VideoFormat,
    size: (u32, u32),
    fps: u32,
    audio: HostAudio,
    stop: Arc<AtomicBool>,
    microphone: Option<Arc<Speaker>>,
    made: Vec<Option<DisplayId>>,
}

impl PlatformSession for FileSession {
    fn audio(&self) -> HostAudio {
        self.audio
    }

    fn input(&self, slot: Slot, event: InputEvent) {
        println!("input to stream {slot}: {event:?}");
    }

    fn microphone(&self, packet: MicrophonePacket) {
        if let Some(speaker) = &self.microphone {
            speaker.push(packet);
        }
    }

    fn made(&self) -> Vec<Option<DisplayId>> {
        self.made.clone()
    }

    fn open(
        &self,
        slot: Slot,
        view: &View,
        sink: FrameSink,
    ) -> Result<Box<dyn PlatformStream>, String> {
        println!(
            "stream {slot} to a window of up to {}x{} at {} fps",
            view.fit.max_width, view.fit.max_height, view.fit.max_fps
        );
        let display = match view.target {
            Some(target) => shown(target),
            // The main display, or the first made, as the host would.
            None if self.made.is_empty() => DisplayId(1),
            None => MADE,
        };
        let stop = Arc::new(AtomicBool::new(false));
        stream_file(
            Arc::clone(&self.units),
            self.format.codec(),
            self.size,
            self.fps,
            sink.clone(),
            Arc::clone(&stop),
        );
        Ok(Box::new(FileStream {
            slot,
            info: Mutex::new(StreamInfo {
                format: self.format,
                width: self.size.0,
                height: self.size.1,
                fps: self.fps,
                display,
                // As an encoder of the file's size would aim for, within the stream's limit.
                bitrate: view.max_bitrate.map_or(BITRATE, |most| most.min(BITRATE)),
            }),
            sink,
            stop,
        }))
    }
}

/// The display a target shows: one made stands for MADE, which the file shows whatever is asked.
fn shown(target: Target) -> DisplayId {
    match target {
        Target::Display(display) => display,
        Target::Virtual(mode) => {
            println!("making a display {mode}");
            MADE
        }
    }
}

struct FileStream {
    slot: Slot,
    info: Mutex<StreamInfo>,
    sink: FrameSink,
    stop: Arc<AtomicBool>,
}

impl PlatformStream for FileStream {
    fn info(&self) -> StreamInfo {
        *self.info()
    }

    fn restart(&self, _: VideoFormat, _: Fit, _: u32) -> Result<StreamInfo, String> {
        Err("a file cannot be encoded again".to_owned())
    }

    fn show(&self, target: Target) -> Result<StreamInfo, String> {
        let display = shown(target);
        println!("stream {} shows display {}", self.slot, display.0);
        let mut info = self.info();
        info.display = display;
        self.sink.request_keyframe();
        Ok(*info)
    }

    /// The file plays on, as a screen would, and the sink takes none of it.
    fn set_paused(&self, paused: bool) {
        let state = if paused { "paused" } else { "resumed" };
        println!("stream {} {state}", self.slot);
    }
}

impl FileStream {
    fn info(&self) -> MutexGuard<'_, StreamInfo> {
        self.info
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl Drop for FileStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

/// Sends the file's pictures into `sink` at the requested rate, in a loop, until `stop`.
fn stream_file(
    units: Arc<Vec<(Bytes, bool)>>,
    codec: Codec,
    size: (u32, u32),
    fps: u32,
    sink: FrameSink,
    stop: Arc<AtomicBool>,
) {
    sink.begin_stream(size.0, size.1);
    std::thread::spawn(move || {
        let started = Instant::now();
        let mut index = 0usize;
        let mut sent = 0u64;
        while !stop.load(Ordering::Acquire) && !sink.is_closed() {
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
            let due = started + Duration::from_secs_f64(sent as f64 / f64::from(fps));
            std::thread::sleep(due.saturating_duration_since(Instant::now()));
        }
        println!("stream stopped after {sent} frames");
    });
}

/// Two displays side by side, the file's size each.
fn displays(size: (u32, u32), fps: u32) -> Vec<Display> {
    let display = |id, name: &str, x, main| Display {
        id: DisplayId(id),
        name: name.to_owned(),
        bounds: DisplayBounds {
            x,
            y: 0,
            width: size.0,
            height: size.1,
        },
        pixels: size,
        refresh_hz: fps,
        main,
        for_session: false,
        yours: false,
    };
    vec![
        display(1, "File", 0, true),
        display(2, "File again", size.0 as i32, false),
    ]
}

impl Drop for FileSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(speaker) = &self.microphone {
            speaker.report();
        }
    }
}

/// A stand-in for the Mac's BlackHole device, playing the microphone at 48 kHz mono.
struct Speaker {
    epoch: Instant,
    played: Mutex<(Playout, Vec<f32>)>,
}

impl Speaker {
    fn start(stop: Arc<AtomicBool>) -> Result<Arc<Self>, String> {
        let playout = Playout::new(MICROPHONE_CHANNELS, SAMPLE_RATE, MICROPHONE_CHANNELS)
            .map_err(|error| error.to_string())?;
        let speaker = Arc::new(Self {
            epoch: Instant::now(),
            played: Mutex::new((playout, Vec::new())),
        });
        let device = Arc::clone(&speaker);
        std::thread::spawn(move || {
            let mut reads = 0u64;
            while !stop.load(Ordering::Acquire) {
                let mut block = vec![0.0; FRAME_SAMPLES];
                let mut played = device.played();
                played.0.pull(&mut block, device.now_us(), 0);
                played.1.extend_from_slice(&block);
                drop(played);
                reads += 1;
                let due = device.epoch + Duration::from_millis(reads * 10);
                std::thread::sleep(due.saturating_duration_since(Instant::now()));
            }
        });
        Ok(speaker)
    }

    fn played(&self) -> MutexGuard<'_, (Playout, Vec<f32>)> {
        self.played
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn now_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    fn push(&self, packet: MicrophonePacket) {
        let captured_us = packet.captured_us_after(self.epoch);
        let now_us = self.now_us();
        self.played()
            .0
            .push(packet.seq, packet.data, Some(captured_us), now_us);
    }

    fn report(&self) {
        let played = self.played();
        let (playout, samples) = &*played;
        let stats = playout.stats();
        let latency = playout.latency();
        let ms = |quantile: f64| latency.value_at_quantile(quantile) as f64 / 1e3;
        println!(
            "microphone: {} packets, {} concealed, {} late, {} underruns; from the PC's capture to a device read: median {:.1} ms, p95 {:.1} ms, max {:.1} ms",
            stats.received,
            stats.concealed,
            stats.late,
            stats.underruns,
            ms(0.5),
            ms(0.95),
            latency.max() as f64 / 1e3
        );
        // The pitch over the last five seconds, from upward zero crossings.
        let tail = &samples[samples.len().saturating_sub(5 * SAMPLE_RATE as usize)..];
        let crossings = tail
            .windows(2)
            .filter(|pair| pair[0] < 0.0 && pair[1] >= 0.0)
            .count();
        let peak = tail
            .iter()
            .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        println!(
            "microphone: the last {:.1} s played at {:.1} Hz, peak {peak:.3}",
            tail.len() as f64 / f64::from(SAMPLE_RATE),
            crossings as f64 * f64::from(SAMPLE_RATE) / tail.len().max(1) as f64
        );
    }
}

impl HostPlatform for FilePlatform {
    fn formats(&self) -> Vec<VideoFormat> {
        vec![self.format]
    }

    // A file has no clipboard to share.
    fn clipboard(&self) -> Option<Arc<dyn deskstream_net::Clipboard>> {
        None
    }

    fn lock_screen(&self) -> Result<(), String> {
        println!("locking the screen, as the client asked");
        Ok(())
    }

    fn makes_displays(&self) -> bool {
        true
    }

    fn received_files(&self) -> Option<deskstream_net::ReceivedFiles> {
        None
    }

    fn start_session(
        &self,
        request: &SessionRequest,
        // The file's video has no pointer; the client shows none.
        _cursor: CursorSink,
        sound: AudioSink,
    ) -> Result<Box<dyn PlatformSession>, String> {
        let stop = Arc::new(AtomicBool::new(false));
        if request.audio.sound {
            play_tone(sound, Arc::clone(&stop))?;
        }
        let microphone = request
            .audio
            .microphone
            .then(|| Speaker::start(Arc::clone(&stop)))
            .transpose()?;
        for mode in &request.make {
            println!("making a display {mode}");
        }
        Ok(Box::new(FileSession {
            units: Arc::clone(&self.units),
            format: self.format,
            size: self.size,
            fps: self.fps,
            audio: HostAudio {
                sound: request.audio.sound,
                microphone: microphone.is_some(),
            },
            stop,
            microphone,
            made: vec![Some(MADE); request.make.len()],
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
    use tracing_subscriber::filter::{LevelFilter, Targets};
    use tracing_subscriber::prelude::*;
    let filter = std::env::var("RUST_LOG")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .and_then(|s| s.parse::<Targets>().ok())
        .unwrap_or_else(|| Targets::new().with_default(LevelFilter::INFO));
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer())
        .init();
    let mut args = std::env::args().skip(1);
    let usage = "usage: fake_host <file> <width>x<height>[@fps] [listen address] [format]";
    let file = PathBuf::from(args.next().context(usage)?);
    let mode = args.next().context(usage)?;
    let (size, fps) = match mode.split_once('@') {
        None => (mode.as_str(), DEFAULT_FPS),
        Some((size, rate)) => (size, rate.parse::<u32>().context("invalid frame rate")?),
    };
    anyhow::ensure!(
        (1..=1000).contains(&fps),
        "frame rate must be 1 to 1000 fps"
    );
    let size: deskstream_client::cli::Size = size.parse().map_err(anyhow::Error::msg)?;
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
    let bytes = Bytes::from(bytes);
    let units: Vec<(Bytes, bool)> = annexb::access_units(&bytes, codec)
        .into_iter()
        .map(|unit| (bytes.slice_ref(unit.data), unit.keyframe))
        .collect();
    anyhow::ensure!(
        units.first().is_some_and(|unit| unit.1),
        "the file must start with a keyframe"
    );

    let dir = tempfile::tempdir()?;
    let identity = Identity::load_or_create(dir.path())?;
    let clients = PairedClients::load(dir.path().join("clients.json"))?;
    let platform = Arc::new(FilePlatform {
        units: Arc::new(units),
        format,
        size: (size.width, size.height),
        fps,
    });
    let host = Host::new(
        "Fake Mac".into(),
        Os::MacOs,
        Some(Machine::Compact),
        clients,
        platform,
        tokio::runtime::Handle::current(),
    );
    host.set_displays(displays((size.width, size.height), fps));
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
