//! A headless client for checking a host by hand: pair with it, then record what it streams.
//!
//!     cargo run -p macstream-net --example probe -- --dir <dir> pair <address> <pin>
//!     cargo run -p macstream-net --example probe -- --dir <dir> displays <address>
//!     cargo run -p macstream-net --example probe -- --dir <dir> record <address> <frames> <out> [--format <id>] [--display <id or shape>] [--show <id or shape>] [--make <shape>]... [--sound <wav>] [--microphone] [--seconds <n>]
//!
//! `displays` lists the host's displays by id. `record --display` streams that display instead of
//! the main one, and `--show` switches to another halfway through the frames, reporting how long
//! the host took from the ask to the new display's first keyframe. Either takes a shape such as
//! `1280x720@120,hidpi` instead of an id, for a display the host makes for the session. Each
//! `--make` asks the host to make a display of that shape as the session starts.
//! The identity and known hosts live in `--dir`, so the probe never touches a real client's data.
//! `record` writes the Annex B stream as received, ready for ffprobe or a decoder test, and stops
//! after `<frames>`, or after `--seconds` when the screen is too still to send that many. With
//! `--sound` it also takes the host's sound through the client's own playout, read by a stand-in
//! device every 10 ms, writes what that device played as a WAV file and reports how long sound
//! took from the Mac's capture to the device. With `--microphone` it sends a 660 Hz tone as its
//! microphone, captured as a 44.1 kHz stereo device would, for the host to play.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use macstream_audio::{
    Capture, MICROPHONE_BITRATE, MICROPHONE_CHANNELS, Playout, SAMPLE_RATE, SOUND_CHANNELS,
};
use macstream_net::client::{self, SessionOptions};
use macstream_net::identity::Identity;
use macstream_net::presence::PresenceWatch;
use macstream_net::store::KnownHosts;
use macstream_proto::audio::ClientAudio;
use macstream_proto::control::{DisplayId, SessionRequests, Target, VideoFormat, VirtualMode};
use macstream_proto::share::Sharing;

const USAGE: &str = "usage: probe --dir <dir> pair <address> <pin>\n       probe --dir <dir> displays <address>\n       probe --dir <dir> record <address> <frames> <out> [--format <id>] [--display <id or shape>] [--show <id or shape>] [--make <shape>]... [--sound <wav>] [--microphone] [--seconds <n>]";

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
    let microphone = take_flag(&mut args, "--microphone");
    let seconds = take_option(&mut args, "--seconds")
        .map(|seconds| {
            seconds
                .parse::<u64>()
                .map_err(|_| "seconds must be a number")
        })
        .transpose()?
        .map(Duration::from_secs);
    let sound = take_option(&mut args, "--sound").map(PathBuf::from);
    let target = |text: String| match text.parse::<u32>() {
        Ok(id) => Ok(Target::Display(DisplayId(id))),
        Err(_) => text
            .parse::<VirtualMode>()
            .map(Target::Virtual)
            .map_err(|_| {
                format!(
                    "{text:?} is neither an id `displays` lists nor a shape like 1280x720@120,hidpi"
                )
            }),
    };
    let mut make = Vec::new();
    while let Some(shape) = take_option(&mut args, "--make") {
        make.push(shape.parse::<VirtualMode>()?);
    }
    let displays = Displays {
        first: take_option(&mut args, "--display")
            .map(target)
            .transpose()?,
        then: take_option(&mut args, "--show").map(target).transpose()?,
        make,
    };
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
        ["displays", address] => {
            let host = known.find(address).map_err(|error| error.to_string())?;
            let (_watch, presence) = PresenceWatch::open(&identity, host)
                .await
                .map_err(|error| error.to_string())?;
            for display in presence.displays {
                println!(
                    "{:>10}  {}  {}x{} pixels at {} Hz, at ({}, {}) sized {}x{}{}",
                    display.id.0,
                    display.name,
                    display.pixels.0,
                    display.pixels.1,
                    display.refresh_hz,
                    display.bounds.x,
                    display.bounds.y,
                    display.bounds.width,
                    display.bounds.height,
                    if display.main { ", main" } else { "" }
                );
            }
            let makes = if presence.makes_displays {
                "can"
            } else {
                "cannot"
            };
            println!("the host {makes} make a display for a session");
            Ok(())
        }
        ["record", address, frames, out] => {
            let frames: usize = frames.parse().map_err(|_| "frames must be a number")?;
            let host = known
                .find(address)
                .map_err(|error| error.to_string())?
                .clone();
            let audio = Audio { sound, microphone };
            let until = Until { frames, seconds };
            let out = PathBuf::from(out);
            record(&identity, &host, until, &out, formats, displays, audio).await
        }
        _ => Err(USAGE.to_owned()),
    }
}

fn take_flag(args: &mut Vec<String>, flag: &str) -> bool {
    let before = args.len();
    args.retain(|arg| arg != flag);
    args.len() != before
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
    until: Until,
    out: &PathBuf,
    formats: Vec<VideoFormat>,
    displays: Displays,
    Audio { sound, microphone }: Audio,
) -> Result<(), String> {
    let options = SessionOptions {
        formats,
        max_width: 3840,
        max_height: 2160,
        max_fps: 120,
        audio: ClientAudio {
            sound: sound.is_some(),
            microphone,
        },
        // Saves frames rather than decoding them.
        max_frame_bytes: None,
        sharing: Sharing::NONE,
        clipboard: None,
        show: displays.first,
        make: displays.make.clone(),
        max_bitrate: None,
        requests: SessionRequests::default(),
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
    if microphone && session.microphone.is_none() {
        return Err("the host takes no microphone".to_owned());
    }
    let listening = sound
        .as_ref()
        .map(|_| listen(incoming.sound, Arc::clone(&session.clock)));
    let speaking = session.microphone.clone().map(speak);
    let stream = *session.stream.borrow();
    let first_display = stream.display;
    println!(
        "session with {}: {} {}x{} at {} fps of display {}",
        session.host_name,
        stream.format.name(),
        stream.width,
        stream.height,
        stream.fps,
        stream.display.0
    );
    if !displays.make.is_empty() {
        let made: Vec<String> = session
            .made
            .iter()
            .zip(&displays.make)
            .map(|(made, mode)| {
                made.map_or_else(
                    || format!("{mode}: not made"),
                    |id| format!("{mode}: {}", id.0),
                )
            })
            .collect();
        println!("made {}", made.join(", "));
    }
    // When the switch was asked for, and when the other display's first keyframe came.
    let mut switch: Option<(Instant, Option<Duration>)> = None;
    let mut data = Vec::new();
    let mut sends = Vec::new();
    let mut encode_us = Vec::new();
    let mut queue_us = Vec::new();
    let mut first_frame = None;
    let mut host_dropped = 0;
    let mut keyframes = 0;
    let deadline = until
        .seconds
        .map(|seconds| tokio::time::Instant::now() + seconds);
    while sends.len() < until.frames {
        let next = match deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, frames.recv()).await {
                Ok(next) => next,
                Err(_) => break,
            },
            None => frames.recv().await,
        };
        let frame = next.ok_or("the session ended before enough frames arrived")?;
        if sends.is_empty() && !frame.keyframe {
            return Err("the first frame is not a keyframe".to_owned());
        }
        first_frame.get_or_insert_with(|| started.elapsed());
        keyframes += usize::from(frame.keyframe);
        sends.push(frame.timing.sent_us);
        // Negative when encoding finished before the screen showed the frame; counted as 0, as
        // the client's capture+encode stage does.
        encode_us.push(frame.timing.encode_us.max(0).unsigned_abs());
        queue_us.push(frame.timing.queue_us);
        host_dropped = frame.timing.host_dropped;
        data.extend_from_slice(&frame.data);
        if let Some(target) = displays.then {
            match &mut switch {
                None if sends.len() >= until.frames / 2 => {
                    session.input.show(target);
                    switch = Some((Instant::now(), None));
                }
                // The first keyframe after the ask. Frames of the old display can still be in
                // flight but are rarely keyframes, and the new stream's notice can come after its
                // first frame, so whether it switched is told apart below.
                Some((asked, arrived @ None)) if frame.keyframe => {
                    *arrived = Some(asked.elapsed());
                }
                _ => {}
            }
        }
    }
    if let Some((_, arrived)) = switch {
        let stream = *session.stream.borrow();
        let arrived = arrived.map_or("no keyframe came".to_owned(), |took| {
            format!(
                "the first keyframe came {:.0} ms after asking",
                took.as_secs_f64() * 1000.0
            )
        });
        let wanted = match displays.then {
            Some(Target::Display(id)) => format!("display {}", id.0),
            Some(Target::Virtual(mode)) => format!("a display made {mode}"),
            None => unreachable!("a switch is only asked for with --show"),
        };
        let outcome = if stream.display == first_display {
            "still on"
        } else {
            "now on"
        };
        let refused = session.refused.borrow().clone();
        println!(
            "asked for {wanted}; {outcome} display {}: {}x{}; {arrived}{}",
            stream.display.0,
            stream.width,
            stream.height,
            refused.map_or(String::new(), |reason| format!("; refused: {reason}"))
        );
    }
    let elapsed = started.elapsed();
    if let Some(speaking) = speaking {
        speaking.abort();
    }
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
    if let Some(first) = first_frame {
        println!(
            "first frame {:.0} ms after connecting; host capture+encode {}; host queue {}; host dropped {host_dropped}",
            first.as_secs_f64() * 1000.0,
            percentiles(encode_us),
            percentiles(queue_us),
        );
    }
    Ok(())
}

/// The median, 95th percentile and largest of microsecond times, in milliseconds.
fn percentiles(mut micros: Vec<u32>) -> String {
    micros.sort_unstable();
    let at = |fraction: f64| {
        let index = ((micros.len() - 1) as f64 * fraction).round() as usize;
        f64::from(micros[index]) / 1000.0
    };
    format!(
        "median {:.2} ms, p95 {:.2} ms, max {:.2} ms",
        at(0.5),
        at(0.95),
        at(1.0)
    )
}

/// Which displays `record` shows: the first from the start, the other halfway.
struct Displays {
    first: Option<Target>,
    then: Option<Target>,
    /// Displays for the host to make as the session starts.
    make: Vec<VirtualMode>,
}

/// When `record` stops.
struct Until {
    frames: usize,
    seconds: Option<Duration>,
}

/// What `record` does with audio.
struct Audio {
    /// Where to write the host's sound.
    sound: Option<PathBuf>,
    microphone: bool,
}

/// The rate of the stand-in microphone, which the client resamples as it would a real one.
const MICROPHONE_RATE: u32 = 44_100;

/// Sends a 660 Hz tone as the microphone, 10 ms at a time as a device would capture it.
fn speak(sender: macstream_net::MicrophoneSender) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut capture = Capture::new(MICROPHONE_RATE, 2, MICROPHONE_CHANNELS, MICROPHONE_BITRATE)
            .unwrap_or_else(|error| panic!("a capture at a common rate: {error}"));
        let mut device = tokio::time::interval(DEVICE_PERIOD);
        let block = MICROPHONE_RATE as usize / 100;
        let mut phase = 0.0f64;
        let mut samples = Vec::with_capacity(block * 2);
        loop {
            device.tick().await;
            samples.clear();
            for _ in 0..block {
                let value = (phase * std::f64::consts::TAU).sin() as f32 * 0.25;
                samples.extend_from_slice(&[value, value]);
                phase = (phase + 660.0 / f64::from(MICROPHONE_RATE)).fract();
            }
            // A device hands over a block once its last sample is in, so the first came a
            // block earlier.
            let captured_at = Instant::now() - DEVICE_PERIOD;
            if let Err(error) = capture.push(&samples, captured_at, |data, at| {
                sender.send(data, at);
            }) {
                eprintln!("probe: the microphone stopped: {error}");
                return;
            }
        }
    })
}

/// What the stand-in device played, and the playout that fed it.
struct Played {
    playout: Playout,
    samples: Vec<f32>,
    /// How long after its capture each packet arrived, in microseconds, which splits the
    /// latency into the sender's and network's part and the playout's.
    arrivals_us: Vec<i64>,
    /// Packets that arrived within a millisecond of the one before: the sender's blocks.
    bursts: Vec<usize>,
    last_arrival_us: Option<u64>,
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
        arrivals_us: Vec::new(),
        bursts: Vec::new(),
        last_arrival_us: None,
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
                    let now_us = clock.now_us();
                    played.playout.push(packet.seq, &packet.data, packet.captured_us, now_us);
                    if let Some(captured_us) = packet.captured_us {
                        played.arrivals_us.push(now_us as i64 - captured_us);
                    }
                    match played.last_arrival_us {
                        Some(last) if now_us < last + 1_000 => {
                            if let Some(burst) = played.bursts.last_mut() {
                                *burst += 1;
                            }
                        }
                        _ => played.bursts.push(1),
                    }
                    played.last_arrival_us = Some(now_us);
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
        "sound: {} packets, {} concealed, {} late, {} underruns, {} ms dropped; {:.0} ppm",
        stats.received,
        stats.concealed,
        stats.late,
        stats.underruns,
        stats.dropped_us / 1_000,
        stats.skew_ppm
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
    let mut arrivals = played.arrivals_us.clone();
    arrivals.sort_unstable();
    let mut bursts = played.bursts.clone();
    bursts.sort_unstable();
    if let (Some(arrival), Some(burst)) = (
        arrivals.get(arrivals.len() / 2),
        bursts.get(bursts.len() / 2),
    ) {
        println!(
            "sound arrived a median {:.1} ms after its capture (p95 {:.1} ms), in bursts of {burst} packets (largest {})",
            *arrival as f64 / 1e3,
            arrivals[arrivals.len() * 95 / 100] as f64 / 1e3,
            bursts.last().unwrap_or(burst)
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
