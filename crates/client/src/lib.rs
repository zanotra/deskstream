//! The macstream client: pairs with a Mac running the host, then shows its screen in a window and
//! sends keyboard and mouse back. Sessions run on Windows; pairing and the host list work anywhere.

pub mod annexb;
pub mod cli;
pub mod data;
pub mod decoding;
pub mod displays;
pub mod fidelity;
pub mod geometry;
pub mod held;
pub mod keymap;
pub mod periods;
pub mod pointer;
pub mod sharing;
pub mod stats;
#[cfg(windows)]
mod win;

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use macstream_net::presence::PresenceWatch;
use macstream_net::store::{KnownHost, KnownHosts, LookupError};
use macstream_proto::control::{Display, DisplayId, StreamInfo, VideoFormat};
use serde::{Deserialize, Serialize};

use crate::cli::{Cli, Command};
use crate::data::Data;
use crate::stats::Summary;

/// How to show a session.
pub struct View {
    /// Start with the stats overlay showing.
    pub stats: bool,
    /// End the session after this long, as a benchmark does.
    pub close_after: Option<Duration>,
    /// Ask for this format only, instead of every one this PC can show.
    pub format: Option<VideoFormat>,
    /// Report this frame limit instead of the decoder's.
    pub max_frame_bytes: Option<u32>,
    /// The host's display to show, or None for its main one.
    pub display: Option<DisplayId>,
}

pub struct Ended {
    /// Why the session ended, when the user did not end it.
    pub reason: Option<String>,
    /// Where the frames' time went; None when the render thread crashed.
    pub summary: Option<Summary>,
    /// The window closed because `View::close_after` ran out, not because someone closed it.
    pub timed_out: bool,
    /// The last stream the host sent: codec, size and frame rate.
    pub stream: StreamInfo,
}

/// How a session ended. `macstream connect --report` prints it, or why the session failed, as one
/// line of JSON (`Result<Report, String>`) for the launcher.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// Why the session ended, when the user did not end it.
    pub reason: Option<String>,
    /// The last stream the host sent.
    pub stream: StreamInfo,
    /// Where the frames' time went, as text for the log.
    pub summary: Option<String>,
}

impl Report {
    fn of(ended: &Result<Ended>) -> Result<Self, String> {
        match ended {
            Ok(ended) => Ok(Self {
                reason: ended.reason.clone(),
                stream: ended.stream,
                summary: ended.summary.as_ref().map(ToString::to_string),
            }),
            Err(error) => Err(format!("{error:#}")),
        }
    }
}

pub fn run(cli: Cli) -> Result<()> {
    let data = Data::open(cli.data_dir)?;
    match cli.command {
        Command::Pair { address, pin } => pair(&data, &address, &pin),
        Command::Hosts => {
            let hosts = data.known_hosts()?;
            if hosts.list().is_empty() {
                println!("No paired hosts. Pair with: macstream pair <address> <pin>");
            }
            for host in hosts.list() {
                println!(
                    "{}  {}  {}",
                    host.name,
                    host.address,
                    host.fingerprint.short()
                );
            }
            Ok(())
        }
        Command::Sound { state } => {
            let mut settings = data.audio()?;
            if let Some(state) = state {
                settings.sound = state == cli::OnOff::On;
                data.set_audio(&settings)?;
            }
            println!(
                "Sessions {} the Mac's sound.",
                if settings.sound {
                    "play"
                } else {
                    "do not play"
                }
            );
            Ok(())
        }
        Command::Microphone { state } => {
            let mut settings = data.audio()?;
            if let Some(state) = state {
                settings.microphone = state == cli::OnOff::On;
                data.set_audio(&settings)?;
            }
            println!(
                "Sessions {} this PC's microphone to the Mac.",
                if settings.microphone {
                    "send"
                } else {
                    "do not send"
                }
            );
            Ok(())
        }
        Command::Clipboard { host, state } => {
            let mut hosts = data.known_hosts()?;
            let known = find_host(&hosts, &host)?;
            if let Some(state) = state {
                let sharing = macstream_proto::share::Sharing {
                    clipboard: state == cli::OnOff::On,
                };
                // Found in these same records, so it is there to set.
                hosts.set_sharing(known.fingerprint, sharing)?;
            }
            let shared = find_host(&hosts, &host)?.share_clipboard;
            println!(
                "Sessions with {} {} the clipboard.",
                known.name,
                if shared { "share" } else { "do not share" }
            );
            Ok(())
        }
        Command::Displays { host } => {
            let known = known_host(&data, &host)?;
            let displays = host_displays(&data, &known)?;
            if displays.is_empty() {
                println!("{} lists no displays.", known.name);
            }
            for (at, display) in displays.iter().enumerate() {
                println!(
                    "{}  {}  {}x{} at {} Hz{}",
                    at + 1,
                    display.name,
                    display.pixels.0,
                    display.pixels.1,
                    display.refresh_hz,
                    if display.main { ", main" } else { "" }
                );
            }
            Ok(())
        }
        Command::Connect {
            host,
            stats,
            format,
            report,
            display,
        } => {
            let ended = known_host(&data, &host).and_then(|known| {
                let display = display
                    .map(|choice| pick_display(&data, &known, &choice))
                    .transpose()?;
                session(
                    &data,
                    known,
                    View {
                        stats,
                        close_after: None,
                        format,
                        max_frame_bytes: None,
                        display,
                    },
                )
            });
            if report {
                println!("{}", serde_json::to_string(&Report::of(&ended))?);
                return Ok(());
            }
            let ended = ended?;
            if let Some(summary) = &ended.summary {
                eprint!("{summary}");
            }
            match ended.reason {
                Some(reason) => anyhow::bail!("the session ended: {reason}"),
                None => Ok(()),
            }
        }
        Command::Bench {
            host,
            seconds,
            json,
            format,
            display,
            max_frame_bytes,
        } => {
            let known = known_host(&data, &host)?;
            let display = display
                .map(|choice| pick_display(&data, &known, &choice))
                .transpose()?;
            let ended = session(
                &data,
                known,
                View {
                    stats: false,
                    close_after: Some(Duration::from_secs(seconds.into())),
                    format,
                    max_frame_bytes,
                    display,
                },
            )?;
            let summary = ended
                .summary
                .context("the benchmark lost its timings when drawing failed")?;
            print!("{summary}");
            if let Some(reason) = ended.reason {
                anyhow::bail!("the session ended early: {reason}");
            }
            // A report from a run someone cut short would not compare with full ones.
            anyhow::ensure!(
                ended.timed_out,
                "the window was closed before the benchmark's {seconds} seconds were up"
            );
            if let Some(path) = json {
                write_json(&path, &summary)?;
            }
            Ok(())
        }
        Command::DecodeTest {
            file,
            codec,
            reference,
        } => {
            let codec = match codec {
                Some(codec) => codec.into(),
                None => cli::codec_from_extension(&file)
                    .with_context(|| format!("say the codec of {} with --codec", file.display()))?,
            };
            decode_test(&file, codec, reference.as_deref())
        }
    }
}

fn known_host(data: &Data, host: &str) -> Result<KnownHost> {
    find_host(&data.known_hosts()?, host)
}

fn find_host(hosts: &KnownHosts, host: &str) -> Result<KnownHost> {
    match hosts.find(host) {
        Ok(known) => Ok(known.clone()),
        Err(error @ LookupError::NotFound(_)) => {
            anyhow::bail!("{error}; pair with: macstream pair {host} <pin>")
        }
        Err(error) => Err(error.into()),
    }
}

/// The displays `host` lists, asked for without starting a session.
fn host_displays(data: &Data, host: &KnownHost) -> Result<Vec<Display>> {
    let identity = data.identity()?;
    let (_watch, presence) = runtime()?
        .block_on(PresenceWatch::open(&identity, host))
        .with_context(|| format!("could not ask {} for its displays", host.name))?;
    Ok(presence.displays)
}

/// The display of `host` that `choice` names, looked up before the session starts so the host
/// starts its capture on it.
fn pick_display(data: &Data, host: &KnownHost, choice: &displays::Choice) -> Result<DisplayId> {
    let listed = host_displays(data, host)?;
    displays::pick(&listed, choice).map_err(anyhow::Error::msg)
}

fn write_json(path: &Path, summary: &Summary) -> Result<()> {
    let text = serde_json::to_string_pretty(summary).context("could not encode the report")?;
    std::fs::write(path, text + "\n").with_context(|| format!("could not write {}", path.display()))
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("macstream-net")
        .enable_all()
        .build()
        .context("could not start the network runtime")
}

fn pair(data: &Data, address: &str, pin: &[String]) -> Result<()> {
    // The Mac shows the PIN with a space, which a shell splits into two arguments.
    let pin: macstream_net::Pin = pin
        .concat()
        .parse()
        .context("the PIN is the six digits the Mac shows under \"Pair a Device\"")?;
    let identity = data.identity()?;
    let host = runtime()?
        .block_on(macstream_net::pair(
            &identity,
            address,
            &data::client_name(),
            &pin,
        ))
        .with_context(|| format!("could not pair with {address}"))?;
    data.known_hosts()?.add(host.clone())?;
    println!("Paired with {} ({}).", host.name, host.fingerprint.short());
    println!("Connect with: macstream connect {address}");
    Ok(())
}

/// Shows a session with `host` until it ends, on the calling thread, which runs the window's
/// message loop.
#[cfg(windows)]
fn session(data: &Data, host: KnownHost, view: View) -> Result<Ended> {
    win::connect(data, host, runtime()?, view)
}

#[cfg(not(windows))]
fn session(_data: &Data, _host: KnownHost, _view: View) -> Result<Ended> {
    anyhow::bail!("sessions run on Windows; this build can only pair and list hosts")
}

#[cfg(windows)]
fn decode_test(
    file: &Path,
    codec: macstream_proto::control::Codec,
    reference: Option<&Path>,
) -> Result<()> {
    win::decode_test(file, codec, reference)
}

#[cfg(not(windows))]
fn decode_test(
    _file: &Path,
    _codec: macstream_proto::control::Codec,
    _reference: Option<&Path>,
) -> Result<()> {
    anyhow::bail!("decoding runs on Windows")
}
