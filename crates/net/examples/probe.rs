//! A headless client for checking a host by hand: pair with it, then record what it streams.
//!
//!     cargo run -p macstream-net --example probe -- --dir <dir> pair <address> <pin>
//!     cargo run -p macstream-net --example probe -- --dir <dir> record <address> <frames> <out> [--format <id>] [--sound <wav>]
//!
//! The identity and known hosts live in `--dir`, so the probe never touches a real client's data.
//! `record` writes the Annex B stream as received, ready for ffprobe or a decoder test. With
//! `--sound` it also takes the host's sound through the client's own playout, read by a stand-in
//! device every 10 ms, writes what that device played as a WAV file and reports how long sound
//! took from the Mac's capture to the device.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use macstream_audio::{Playout, SAMPLE_RATE, SOUND_CHANNELS};
use macstream_net::client::{self, SessionOptions};
use macstream_net::identity::Identity;
use macstream_net::store::KnownHosts;
use macstream_proto::audio::ClientAudio;
use macstream_proto::control::VideoFormat;

const USAGE: &str = "usage: probe --dir <dir> pair <address> <pin>\n       probe --dir <dir> record <address> <frames> <out> [--format <id>] [--sound <wav>]";

#[tokio::main]
async fn main() -> ExitCode {
    match run(std::env::args().skip(1).collect()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("probe: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(mut args: Vec<String>) -> Result<(), String> {
    let formats = match take_option(&mut args, "--format") {
        Some(id) => vec![id.parse::<VideoFormat>()?],
        None => VideoFormat::ALL.to_vec(),
    };
    let sound = take_option(&mut args, "--sound").map(PathBuf::from);
    let dir = take_option(&mut args, "--dir").ok_or(USAGE)?;
    let dir = PathBuf::from(dir);
    let identity = Identity::load_or_create(&dir).map_err(|error| error.to_string())?;
    let mut known =
        KnownHosts::load(dir.join("known-hosts.json")).map_err(|error| error.to_string())?;
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["pair", address, pin] => {
            let pin: macstream_net::Pin = pin.parse().map_err(|error| format!("{error}"))?;
            let host = macstream_net::pair(&identity, address, "macstream probe", &pin)
                .await
                .map_err(|error| error.to_string())?;
            println!("paired with {} ({})", host.name, host.fingerprint.short());
            known.add(host).map_err(|error| error.to_string())
        }
        ["record", address, frames, out] => {
            let frames: usize = frames.parse().map_err(|_| "frames must be a number")?;
            let host = known
                .find(address)
                .map_err(|error| error.to_string())?
                .clone();
            record(
                &identity,
                &host,
                frames,
                &PathBuf::from(out),
                formats,
                sound,
            )
            .await
        }
        _ => Err(USAGE.to_owned()),
    }
}

fn take_option(args: &mut Vec<String>, name: &str) -> Option<String> {
    let at = args.iter().position(|arg| arg == name)?;
    let value = args.get(at + 1)?.clone();
    args.drain(at..=at + 1);
    Some(value)
}

async fn record(
    identity: &Identity,
    host: &macstream_net::store::KnownHost,
    count: usize,
    out: &PathBuf,
    formats: Vec<VideoFormat>,
    sound: Option<PathBuf>,
) -> Result<(), String> {
    let options = SessionOptions {
        formats,
        max_width: 3840,
        max_height: 2160,
        max_fps: 120,
        audio: ClientAudio {
            sound: sound.is_some(),
            microphone: false,
        },
        // Saves frames rather than decoding them.
        max_frame_bytes: None,
    };
    let started = Instant::now();
    let (session, incoming) = client::connect(identity, host)
        .await
        .map_err(|error| error.to_string())?
        .start(options)
        .await
        .map_err(|error| error.to_string())?;
    let mut frames = incoming.frames;
    if sound.is_some() && !session.audio.sound {
        return Err("the host sends no sound".to_owned());
    }
    let listening = sound
        .as_ref()
        .map(|_| listen(incoming.sound, Arc::clone(&session.clock)));
    let stream = *session.stream.borrow();
    println!(
        "session with {}: {} {}x{} at {} fps",
        session.host_name,
        stream.format.name(),
        stream.width,
        stream.height,
        stream.fps
    );
    let mut data = Vec::new();
    let mut sends = Vec::new();
    let mut keyframes = 0;
    while sends.len() < count {
        let frame = frames
            .recv()
            .await
            .ok_or("the session ended before enough frames arrived")?;
        if sends.is_empty() && !frame.keyframe {
            return Err("the first frame is not a keyframe".to_owned());
        }
        keyframes += usize::from(frame.keyframe);
        sends.push(frame.timing.sent_us);
        data.extend_from_slice(&frame.data);
    }
    let elapsed = started.elapsed();
    session.close();
    if let (Some((listener, played)), Some(path)) = (listening, &sound) {
        listener.abort();
        let played = played.lock().map_err(|_| "the listener panicked")?;
        report_sound(&played, path)?;
    }
    std::fs::write(out, &data)
        .map_err(|error| format!("cannot write {}: {error}", out.display()))?;
    let span = sends
        .last()
        .zip(sends.first())
        .map_or(0, |(last, first)| last.saturating_sub(*first));
    let interval_ms = span as f64 / 1000.0 / (sends.len().saturating_sub(1).max(1)) as f64;
    println!(
        "received {} frames ({} keyframes, {} bytes) in {:.2} s; mean send interval {:.2} ms",
        sends.len(),
        keyframes,
        data.len(),
        elapsed.as_secs_f64(),
        interval_ms
    );
    Ok(())
}

/// What the stand-in device played, and the playout that fed it.
struct Played {
    playout: Playout,
    samples: Vec<f32>,
}

const DEVICE_PERIOD: Duration = Duration::from_millis(10);

/// Feeds the host's sound to a playout as it arrives, and reads it out every 10 ms as a device
/// would.
fn listen(
    mut sound: tokio::sync::mpsc::Receiver<macstream_net::SoundPacket>,
    clock: Arc<macstream_net::SessionClock>,
) -> (tokio::task::JoinHandle<()>, Arc<Mutex<Played>>) {
    let playout = Playout::new(SOUND_CHANNELS, SAMPLE_RATE, SOUND_CHANNELS)
        .unwrap_or_else(|error| panic!("a playout at the stream's own rate: {error}"));
    let played = Arc::new(Mutex::new(Played {
        playout,
        samples: Vec::new(),
    }));
    let shared = Arc::clone(&played);
    let task = tokio::spawn(async move {
        let mut device = tokio::time::interval(DEVICE_PERIOD);
        let period = SAMPLE_RATE as usize / 100 * SOUND_CHANNELS;
        loop {
            tokio::select! {
                packet = sound.recv() => {
                    let Some(packet) = packet else { return };
                    let mut played = shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    played.playout.push(packet.seq, &packet.data, packet.captured_us, clock.now_us());
                }
                _ = device.tick() => {
                    let mut played = shared.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let mut out = vec![0.0; period];
                    played.playout.pull(&mut out, clock.now_us(), 0);
                    played.samples.extend_from_slice(&out);
                }
            }
        }
    });
    (task, played)
}

fn report_sound(played: &Played, path: &Path) -> Result<(), String> {
    let stats = played.playout.stats();
    let latency = played.playout.latency();
    let ms = |quantile: f64| latency.value_at_quantile(quantile) as f64 / 1e3;
    println!(
        "sound: {} packets, {} concealed, {} late, {} underruns, {} dropped; {:.0} ppm",
        stats.received, stats.concealed, stats.late, stats.underruns, stats.dropped, stats.skew_ppm
    );
    if latency.is_empty() {
        println!("sound: no latency measured; the clocks were never related");
    } else {
        println!(
            "sound from the Mac's capture to a device read: median {:.1} ms, p95 {:.1} ms, p99 {:.1} ms, max {:.1} ms",
            ms(0.5),
            ms(0.95),
            ms(0.99),
            latency.max() as f64 / 1e3
        );
    }
    write_wav(path, &played.samples)
}

/// A 32-bit float WAV of the stream's channels and rate.
fn write_wav(path: &Path, samples: &[f32]) -> Result<(), String> {
    let data_len = (samples.len() * 4) as u32;
    let channels = SOUND_CHANNELS as u16;
    let mut bytes = Vec::with_capacity(44 + samples.len() * 4);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    // IEEE float.
    bytes.extend_from_slice(&3u16.to_le_bytes());
    bytes.extend_from_slice(&channels.to_le_bytes());
    bytes.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    bytes.extend_from_slice(&(SAMPLE_RATE * u32::from(channels) * 4).to_le_bytes());
    bytes.extend_from_slice(&(channels * 4).to_le_bytes());
    bytes.extend_from_slice(&32u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    std::fs::write(path, bytes).map_err(|error| format!("cannot write {}: {error}", path.display()))
}
