//! A headless client for checking a host by hand: pair with it, then record what it streams.
//!
//!     cargo run -p macstream-net --example probe -- --dir <dir> pair <address> <pin>
//!     cargo run -p macstream-net --example probe -- --dir <dir> record <address> <frames> <out> [--h264]
//!
//! The identity and known hosts live in `--dir`, so the probe never touches a real client's data.
//! `record` writes the Annex B stream as received, ready for ffprobe or a decoder test.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use macstream_net::client::{self, SessionOptions};
use macstream_net::identity::Identity;
use macstream_net::store::KnownHosts;
use macstream_proto::control::Codec;

const USAGE: &str = "usage: probe --dir <dir> pair <address> <pin>\n       probe --dir <dir> record <address> <frames> <out> [--h264]";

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
    let h264 = take_flag(&mut args, "--h264");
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
            record(&identity, &host, frames, &PathBuf::from(out), h264).await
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
    count: usize,
    out: &PathBuf,
    h264: bool,
) -> Result<(), String> {
    let options = SessionOptions {
        decoders: if h264 {
            vec![Codec::H264]
        } else {
            vec![Codec::Hevc, Codec::H264]
        },
        max_width: 3840,
        max_height: 2160,
        max_fps: 120,
    };
    let started = Instant::now();
    let (session, mut frames) = client::connect(identity, host)
        .await
        .map_err(|error| error.to_string())?
        .start(options)
        .await
        .map_err(|error| error.to_string())?;
    let stream = *session.stream.borrow();
    println!(
        "session with {}: {} {}x{} at {} fps",
        session.host_name,
        stream.codec.name(),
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
