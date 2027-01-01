//! A headless client for checking a host by hand: pair with it, then record what it streams.
//!
//!     cargo run -p deskstream-net --example probe -- --dir <dir> pair <address> <pin>
//!     cargo run -p deskstream-net --example probe -- --dir <dir> displays <address>
//!     cargo run -p deskstream-net --example probe -- --dir <dir> record <address> <frames> [out] [--format <id>] [--fit <width>x<height>@<fps>] [--display <id or shape>] [--show <id or shape>] [--make <shape>]... [--open <id, shape or made>]... [--sound <wav>] [--microphone] [--seconds <n>] [--pause <n>]
//!
//! `displays` lists the host's displays by id. `record --display` streams that display instead of
//! the main one, and `--show` switches to another halfway through the frames, reporting how long
//! the host took from the ask to the new display's first keyframe. Either takes a shape such as
//! `1280x720@120,hidpi` instead of an id, for a display the host makes for the session. Each
//! `--make` asks the host to make a display of that shape as the session starts. Each `--open`
//! streams another display at the same time, in streams 1, 2 and 3, written to `<out>.1` and so
//! on, and reports each stream's host capture and encode times and longest gap between frames.
//! `--open made` streams the next display made for `--make` that no stream shows yet, once it is made.
//! Omit the output path to time delivery without retaining or saving the video.
//! The identity and known hosts live in `--dir`, so the probe never touches a real client's data.
//! `record` with an output path writes Annex B as received, ready for ffprobe or a decoder test, and stops
//! after `<frames>`, or after `--seconds` when the screen is too still to send that many. With
//! `--sound` it also takes the host's sound through the client's own playout, read by a stand-in
//! device every 10 ms, writes what that device played as a WAV file and reports how long sound
//! took from the Mac's capture to the device. With `--microphone` it sends a 660 Hz tone as its
//! microphone, captured as a 44.1 kHz stereo device would, for the host to play.
//! `--pause` pauses the main stream for that many seconds, one second in, as a hidden window does,
//! and reports what came meanwhile and how long the picture took to come back.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use deskstream_audio::{
    Capture, MICROPHONE_BITRATE, MICROPHONE_CHANNELS, Playout, SAMPLE_RATE, SOUND_CHANNELS,
};
use deskstream_net::client::{self, SessionOptions};
use deskstream_net::identity::Identity;
use deskstream_net::presence::PresenceWatch;
use deskstream_net::store::KnownHosts;
use deskstream_net::transport::SessionEndpoint;
use deskstream_proto::audio::ClientAudio;
use deskstream_proto::control::{
    DisplayId, Fit, MAX_STREAMS, SessionRequests, Slot, StreamInfo, Target, VideoFormat,
    VirtualMode,
};
use deskstream_proto::share::Sharing;

const USAGE: &str = "usage: probe --dir <dir> pair <address> <pin>\n       probe --dir <dir> displays <address>\n       probe --dir <dir> record <address> <frames> [out] [--format <id>] [--fit <width>x<height>@<fps>] [--display <id or shape>] [--show <id or shape>] [--make <shape>]... [--open <id, shape or made>]... [--sound <wav>] [--microphone] [--seconds <n>] [--pause <n>]";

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
    let fit = take_option(&mut args, "--fit")
        .map(|text| parse_fit(&text))
        .transpose()?
        .unwrap_or(FIT);
    let microphone = take_flag(&mut args, "--microphone");
    let seconds = take_seconds(&mut args, "--seconds")?;
    let pause = take_seconds(&mut args, "--pause")?;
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
    let mut also = Vec::new();
    while let Some(display) = take_option(&mut args, "--open") {
        also.push(match display.as_str() {
            "made" => None,
            _ => Some(target(display)?),
        });
    }
    let displays = Displays {
        first: take_option(&mut args, "--display")
            .map(target)
            .transpose()?,
        then: take_option(&mut args, "--show").map(target).transpose()?,
        make,
        also,
    };
    let dir = take_option(&mut args, "--dir").ok_or(USAGE)?;
    let dir = PathBuf::from(dir);
    let identity = Identity::load_or_create(&dir).map_err(|error| error.to_string())?;
    let mut known =
        KnownHosts::load(dir.join("known-hosts.json")).map_err(|error| error.to_string())?;
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["pair", address, pin] => {
            let pin: deskstream_net::Pin = pin.parse().map_err(|error| format!("{error}"))?;
            let host = deskstream_net::pair(&identity, address, "DeskStream probe", None, &pin)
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
        ["record", address, frames, ref out @ ..] if out.len() <= 1 => {
            let frames: usize = frames.parse().map_err(|_| "frames must be a number")?;
            let host = known
                .find(address)
                .map_err(|error| error.to_string())?
                .clone();
            let audio = Audio { sound, microphone };
            let until = Until {
                frames,
                seconds,
                pause,
            };
            let out = out.first().map(PathBuf::from);
            record(
                &identity,
                &host,
                until,
                out,
                (formats, fit),
                displays,
                audio,
            )
            .await
        }
        _ => Err(USAGE.to_owned()),
    }
}

/// `<width>x<height>@<fps>`, stream 0's fit as a video mode would ask for it.
fn parse_fit(text: &str) -> Result<Fit, String> {
    let wrong = || format!("{text:?} is not <width>x<height>@<fps>");
    let (size, fps) = text.split_once('@').ok_or_else(wrong)?;
    let (width, height) = size.split_once('x').ok_or_else(wrong)?;
    let number = |text: &str| text.parse::<u32>().map_err(|_| wrong());
    Ok(Fit {
        max_width: number(width)?,
        max_height: number(height)?,
        max_fps: number(fps)?,
        max_frame_bytes: None,
    })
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

fn take_seconds(args: &mut Vec<String>, name: &str) -> Result<Option<Duration>, String> {
    take_option(args, name)
        .map(|seconds| {
            seconds
                .parse()
                .map(Duration::from_secs)
                .map_err(|_| format!("{name} must be a number of seconds"))
        })
        .transpose()
}

/// Pauses stream 0 for `pause` once it has run for a second, and waits for its next keyframe.
async fn pause_for(
    pause: Duration,
    session: &client::ClientSession,
    frames: &mut deskstream_net::Frames,
    main: &mut Recording,
    started: Instant,
) -> Result<(), String> {
    let ended = "the session ended around the pause";
    let mut read_for = async |time: Duration| {
        let begun = tokio::time::Instant::now();
        let (before, mut last) = (main.bytes, Duration::ZERO);
        let mut came = 0;
        while let Ok(next) = tokio::time::timeout_at(begun + time, frames.recv()).await {
            main.add(&next.ok_or(ended)?, started, &session.clock)?;
            came += 1;
            last = begun.elapsed();
        }
        let megabytes = (main.bytes - before) as f64 / 1e6;
        Ok::<_, String>(format!(
            "{came} frames, {megabytes:.2} MB, the last after {:.0} ms",
            last.as_secs_f64() * 1000.0
        ))
    };
    println!(
        "in the second before the pause: {}",
        read_for(Duration::from_secs(1)).await?
    );
    session.input.pause(true);
    println!("in the {pause:?} paused: {}", read_for(pause).await?);
    session.input.pause(false);
    let resumed = Instant::now();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let next = tokio::time::timeout_at(deadline, frames.recv()).await;
        let frame = next.map_err(|_| "no keyframe came within 10 s of resuming")?;
        let frame = frame.ok_or(ended)?;
        main.add(&frame, started, &session.clock)?;
        if frame.keyframe {
            println!(
                "the first keyframe came {:.0} ms after resuming",
                resumed.elapsed().as_secs_f64() * 1000.0
            );
            return Ok(());
        }
    }
}

/// Says when the host reported each display asked for with `--make`, or that it made none.
async fn report_made(
    mut made: tokio::sync::watch::Receiver<Vec<Option<DisplayId>>>,
    make: Vec<VirtualMode>,
    started: Instant,
) {
    let mut reported = 0;
    while reported < make.len() {
        let after = started.elapsed().as_millis();
        let now = made.borrow_and_update().clone();
        for (made, mode) in now.iter().zip(&make).skip(reported) {
            match made {
                Some(id) => println!("made display {} of {mode} after {after} ms", id.0),
                None => println!("no display of {mode}, said after {after} ms"),
            }
        }
        reported = now.len();
        if reported < make.len() && made.changed().await.is_err() {
            return;
        }
    }
}

/// Waits for a display made of the `asked` that is not among `shown`.
async fn next_made(
    session: &client::ClientSession,
    asked: usize,
    shown: &[DisplayId],
) -> Result<DisplayId, String> {
    let mut made = session.made.clone();
    let unshown = |made: &[Option<DisplayId>]| {
        made.iter()
            .flatten()
            .copied()
            .find(|id| !shown.contains(id))
    };
    let made = made
        .wait_for(|made| made.len() >= asked || unshown(made).is_some())
        .await
        .map_err(|_| "the session ended before the displays were made")?;
    unshown(&made).ok_or_else(|| "--open made names more displays than were made".to_owned())
}

async fn record(
    identity: &Identity,
    host: &deskstream_net::store::KnownHost,
    until: Until,
    out: Option<PathBuf>,
    (formats, fit): (Vec<VideoFormat>, Fit),
    displays: Displays,
    Audio { sound, microphone }: Audio,
) -> Result<(), String> {
    if displays.also.len() >= MAX_STREAMS {
        return Err(format!("a session streams at most {MAX_STREAMS} displays"));
    }
    let options = SessionOptions {
        formats,
        fit,
        audio: ClientAudio {
            sound: sound.is_some(),
            microphone,
        },
        sharing: Sharing::NONE,
        clipboard: None,
        show: displays.first,
        make: displays.make.clone(),
        max_bitrate: None,
        requests: SessionRequests::default(),
        raw_wheel: false,
    };
    let endpoint = SessionEndpoint::default();
    let started = Instant::now();
    let (session, incoming) = client::connect(&endpoint, identity, host, None)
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
    tokio::spawn(report_made(
        session.made.clone(),
        displays.make.clone(),
        started,
    ));
    let mut shown = vec![first_display];
    let mut others = Vec::new();
    for (slot, target) in (1..).zip(&displays.also) {
        let target = match target {
            Some(target) => *target,
            None => {
                let made = next_made(&session, displays.make.len(), &shown).await?;
                shown.push(made);
                Target::Display(made)
            }
        };
        let (stream, frames) = session
            .open(slot, Some(target), FIT)
            .await
            .map_err(|reason| format!("could not open stream {slot}: {reason}"))?;
        print_stream(slot, &stream.info.borrow());
        let (stop, stopped) = tokio::sync::watch::channel(false);
        let recording = tokio::spawn(record_alongside(
            frames,
            stopped,
            started,
            Arc::clone(&session.clock),
            out.as_ref()
                .map(|path| PathBuf::from(format!("{}.{slot}", path.display()))),
        ));
        others.push((slot, stream, stop, recording));
    }
    // When the switch was asked for, and when the other display's first keyframe came.
    let mut switch: Option<(Instant, Option<Duration>)> = None;
    let mut main = Recording::new(out);
    let deadline = until
        .seconds
        .map(|seconds| tokio::time::Instant::now() + seconds);
    if let Some(pause) = until.pause {
        pause_for(pause, &session, &mut frames, &mut main, started).await?;
    }
    while main.sends.len() < until.frames {
        let next = match deadline {
            Some(deadline) => match tokio::time::timeout_at(deadline, frames.recv()).await {
                Ok(next) => next,
                Err(_) => break,
            },
            None => frames.recv().await,
        };
        let frame = next.ok_or("the session ended before enough frames arrived")?;
        main.add(&frame, started, &session.clock)?;
        if let Some(target) = displays.then {
            match &mut switch {
                None if main.sends.len() >= until.frames / 2 => {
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
    let mut recorded = Vec::new();
    for (slot, stream, stop, recording) in others {
        let _ = stop.send(true);
        let other = recording
            .await
            .map_err(|_| format!("recording stream {slot} panicked"))??;
        let closed = stream.closed.borrow().clone();
        if let Some(reason) = closed {
            println!("stream {slot} closed: {reason}");
        }
        recorded.push((slot, other));
    }
    if let Some(speaking) = speaking {
        speaking.abort();
    }
    endpoint.close().await;
    if let (Some((listener, played)), Some(path)) = (listening, &sound) {
        listener.abort();
        let played = played.lock().map_err(|_| "the listener panicked")?;
        report_sound(&played, path)?;
    }
    main.write()?;
    main.report(0, elapsed);
    for (slot, other) in recorded {
        other.write()?;
        other.report(slot, elapsed);
    }
    Ok(())
}

/// Stream 0's window, and every other's: saving frames rather than decoding them, it has no
/// limit on their size.
const FIT: Fit = Fit {
    max_width: 3840,
    max_height: 2160,
    max_fps: 120,
    max_frame_bytes: None,
};

fn print_stream(slot: Slot, stream: &StreamInfo) {
    println!(
        "stream {slot}: {} {}x{} at {} fps of display {}, {} Mbps",
        stream.format.name(),
        stream.width,
        stream.height,
        stream.fps,
        stream.display.0,
        stream.bitrate / 1_000_000
    );
}

/// Records a stream other than 0 until `stop`.
async fn record_alongside(
    mut frames: deskstream_net::Frames,
    mut stop: tokio::sync::watch::Receiver<bool>,
    started: Instant,
    clock: Arc<deskstream_net::SessionClock>,
    out: Option<PathBuf>,
) -> Result<Recording, String> {
    let mut recording = Recording::new(out);
    loop {
        tokio::select! {
            next = frames.recv() => match next {
                Some(frame) => recording.add(&frame, started, &clock)?,
                None => return Ok(recording),
            },
            _ = stop.wait_for(|stop| *stop) => return Ok(recording),
        }
    }
}

/// What one stream sent.
#[derive(Default)]
struct Recording {
    output: Option<(PathBuf, Vec<u8>)>,
    bytes: u64,
    sends: Vec<u64>,
    transport_us: Vec<i64>,
    last_frame: Duration,
    last_number: Option<u64>,
    skipped: u64,
    encode_us: Vec<u32>,
    queue_us: Vec<u32>,
    first_frame: Option<Duration>,
    host_dropped: u32,
    keyframes: usize,
}

impl Recording {
    fn new(out: Option<PathBuf>) -> Self {
        Self {
            output: out.map(|path| (path, Vec::new())),
            ..Self::default()
        }
    }

    fn add(
        &mut self,
        frame: &deskstream_net::VideoFrame,
        started: Instant,
        clock: &deskstream_net::SessionClock,
    ) -> Result<(), String> {
        if self.sends.is_empty() && !frame.keyframe {
            return Err("the first frame is not a keyframe".to_owned());
        }
        self.last_frame = started.elapsed();
        self.first_frame.get_or_insert(self.last_frame);
        if let Some(last) = self.last_number.replace(frame.number) {
            self.skipped += frame.number.saturating_sub(last.saturating_add(1));
        }
        if let Some(sent) = clock.from_host(frame.timing.sent_us) {
            self.transport_us
                .push(frame.timing.received_us as i64 - sent);
        }
        self.keyframes += usize::from(frame.keyframe);
        self.sends.push(frame.timing.sent_us);
        // Negative when encoding finished before the screen showed the frame; counted as 0, as
        // the client's capture+encode stage does.
        self.encode_us
            .push(frame.timing.encode_us.max(0).unsigned_abs());
        self.queue_us.push(frame.timing.queue_us);
        self.host_dropped = frame.timing.host_dropped;
        self.bytes += frame.data.len() as u64;
        if let Some((_, data)) = &mut self.output {
            data.extend_from_slice(&frame.data);
        }
        Ok(())
    }

    fn write(&self) -> Result<(), String> {
        if let Some((out, data)) = &self.output {
            std::fs::write(out, data)
                .map_err(|error| format!("cannot write {}: {error}", out.display()))?;
        }
        Ok(())
    }

    fn report(self, slot: Slot, elapsed: Duration) {
        let span = self
            .sends
            .last()
            .zip(self.sends.first())
            .map_or(0, |(last, first)| last.saturating_sub(*first));
        let interval_ms = span as f64 / 1000.0 / (self.sends.len().saturating_sub(1).max(1)) as f64;
        println!(
            "stream {slot}: received {} frames ({} keyframes, {} bytes) in {:.2} s; mean send interval {:.2} ms",
            self.sends.len(),
            self.keyframes,
            self.bytes,
            elapsed.as_secs_f64(),
            interval_ms
        );
        // A picture that stood still while the host restarted the stream or changed its rate.
        let gaps = self
            .sends
            .windows(2)
            .map(|pair| (pair[1].saturating_sub(pair[0]), pair[0]));
        if let (Some((gap, from)), Some(first)) = (gaps.max(), self.sends.first()) {
            println!(
                "stream {slot}: longest gap between frames {:.1} ms, {:.2} s after its first",
                gap as f64 / 1000.0,
                from.saturating_sub(*first) as f64 / 1e6
            );
        }
        if let Some(first) = self.first_frame {
            let seconds = (self.last_frame - first).as_secs_f64();
            if seconds > 0.0 {
                println!(
                    "stream {slot}: {:.2} fps between first and last frame, {} frames skipped between receipts",
                    (self.sends.len() - 1) as f64 / seconds,
                    self.skipped
                );
            }
            if !self.transport_us.is_empty() {
                println!(
                    "stream {slot}: send to receipt ({} samples) {}",
                    self.transport_us.len(),
                    percentiles(self.transport_us)
                );
            }
            println!(
                "stream {slot}: first frame {:.0} ms after connecting; host capture+encode {}; host queue {}; host dropped {}",
                first.as_secs_f64() * 1000.0,
                percentiles(self.encode_us),
                percentiles(self.queue_us),
                self.host_dropped,
            );
        }
    }
}

/// Frame timings in milliseconds, keeping signed clock offsets visible.
fn percentiles<T: Ord + Copy + Into<i64>>(mut micros: Vec<T>) -> String {
    micros.sort_unstable();
    let at = |fraction: f64| {
        let index = ((micros.len() - 1) as f64 * fraction).round() as usize;
        micros[index].into() as f64 / 1000.0
    };
    format!(
        "median {:.2} ms, p95 {:.2} ms, p99 {:.2} ms, max {:.2} ms",
        at(0.5),
        at(0.95),
        at(0.99),
        at(1.0)
    )
}

/// Which displays `record` shows: the first from the start, the other halfway.
struct Displays {
    first: Option<Target>,
    then: Option<Target>,
    /// Displays for the host to make as the session starts.
    make: Vec<VirtualMode>,
    /// Displays to stream at the same time, in streams 1 and up; None for the next made display
    /// no stream shows.
    also: Vec<Option<Target>>,
}

/// When `record` stops.
struct Until {
    frames: usize,
    seconds: Option<Duration>,
    /// How long to pause the main stream.
    pause: Option<Duration>,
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
fn speak(sender: deskstream_net::MicrophoneSender) -> tokio::task::JoinHandle<()> {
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
    mut sound: tokio::sync::mpsc::Receiver<deskstream_net::SoundPacket>,
    clock: Arc<deskstream_net::SessionClock>,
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
                    played.playout.push(packet.seq, packet.data, packet.captured_us, now_us);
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
