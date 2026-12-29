//! The DeskStream client: pairs with a computer running the host, then shows its screen in a
//! window and sends keyboard and mouse back. Sessions run on Windows and macOS; pairing and the
//! host list work anywhere.

pub mod annexb;
pub mod cli;
pub mod data;
pub mod decode_test;
pub mod decoding;
pub mod displays;
pub mod fidelity;
pub mod geometry;
mod held;
pub mod keymap;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
pub mod main_thread;
pub mod menu;
pub mod overlay;
pub mod periods;
pub mod places;
pub mod pointer;
// Used by the Mac's display; tested everywhere.
#[cfg(any(target_os = "macos", test))]
mod refresh;
pub mod render;
pub mod session;
pub mod settings;
pub mod sharing;
pub mod sound;
pub mod stats;
pub mod stop;
pub mod text;
pub mod wheel;
#[cfg(windows)]
mod win;
pub mod window;
pub mod windows;
pub mod yuv;

#[cfg(target_os = "macos")]
use mac as platform;
#[cfg(any(windows, target_os = "macos"))]
pub use platform::sound_devices;
#[cfg(windows)]
use win as platform;

#[cfg(not(any(windows, target_os = "macos")))]
pub fn sound_devices() -> Result<(settings::DeviceList, settings::DeviceList)> {
    Ok((Vec::new(), Vec::new()))
}

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use deskstream_net::presence::{PresenceEndpoint, PresenceWatch};
use deskstream_net::store::{KnownHost, LookupError};
use deskstream_proto::control::{Presence, StreamInfo};
use serde::{Deserialize, Serialize};

use crate::cli::{Cli, Command};
use crate::data::Data;
use crate::settings::{Format, SessionSettings, Settings};
use crate::stats::Summary;

/// How to show a session.
pub struct View {
    /// The settings for the device, with this run's overrides.
    pub settings: SessionSettings,
    /// End the session after this long, as a benchmark does.
    pub close_after: Option<Duration>,
    /// End the session as its Disconnect shortcut does once standard input closes.
    pub end_with_stdin: bool,
    /// Report this frame limit instead of the decoder's.
    pub max_frame_bytes: Option<u32>,
    /// What to show of the host, or None for its main display.
    pub show: Option<displays::Wanted>,
    /// Open the windows where they were left, and remember where they are this time.
    pub remember_windows: bool,
}

#[cfg(any(windows, target_os = "macos"))]
impl View {
    fn places(&self, data: &Data, host: deskstream_net::identity::Fingerprint) -> places::Places {
        if self.remember_windows {
            places::Places::of(data, host)
        } else {
            places::Places::default()
        }
    }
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

/// How a session ended. `deskstream connect --report` prints it, or why the session failed, as one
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
                println!("No paired hosts. Pair with: deskstream pair <address> <pin>");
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
            let settings = change(&data, state, |settings, on| settings.sound.play = on)?;
            println!(
                "Sessions {} the device's sound.",
                if settings.sound.play {
                    "play"
                } else {
                    "do not play"
                }
            );
            Ok(())
        }
        Command::Microphone { state } => {
            let settings = change(&data, state, |settings, on| settings.sound.microphone = on)?;
            println!(
                "Sessions {} this computer's microphone to the device.",
                if settings.sound.microphone {
                    "send"
                } else {
                    "do not send"
                }
            );
            Ok(())
        }
        Command::Clipboard { state } => {
            let settings = change(&data, state, |settings, on| settings.sharing.clipboard = on)?;
            println!(
                "Sessions {} the clipboard.",
                if settings.sharing.clipboard {
                    "share"
                } else {
                    "do not share"
                }
            );
            Ok(())
        }
        Command::Displays { host } => {
            let known = known_host(&data, &host)?;
            let presence = host_presence(&data, &known)?;
            if presence.displays.is_empty() {
                println!("{} lists no displays.", known.name);
            }
            for (at, display) in presence.displays.iter().enumerate() {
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
            if presence.makes_displays {
                println!("It can also make a display for a session: --display virtual.");
            }
            Ok(())
        }
        Command::Settings => {
            // Every value, defaults included, where the file holds only what was ever set.
            println!("{}", data.settings_path().display());
            println!("{}", serde_json::to_string_pretty(&data.settings()?)?);
            Ok(())
        }
        Command::Connect {
            host,
            stats,
            format,
            report,
            end_with_stdin,
            display,
        } => {
            let ended = known_host(&data, &host).and_then(|known| {
                let show = display
                    .map(|choice| pick_display(&data, &known, &choice))
                    .transpose()?;
                let mut settings = data.settings()?.for_device(known.fingerprint);
                settings.overlay.at_start |= stats;
                if let Some(format) = format {
                    settings.format = Format::Only(format);
                }
                session(
                    &data,
                    known,
                    View {
                        settings,
                        close_after: None,
                        end_with_stdin,
                        max_frame_bytes: None,
                        show,
                        remember_windows: true,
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
            fps,
            display_sync,
        } => {
            let known = known_host(&data, &host)?;
            let show = display
                .map(|choice| pick_display(&data, &known, &choice))
                .transpose()?;
            // The defaults rather than the person's settings, so runs on any PC compare, but
            // never sharing a clipboard the person keeps to this PC.
            let mut settings = Settings::default().for_device(known.fingerprint);
            settings.sharing = data.settings()?.for_device(known.fingerprint).sharing;
            if let Some(format) = format {
                settings.format = Format::Only(format);
            }
            if let Some(fps) = fps {
                settings.frame_rate = settings::FrameRate::Limit(fps);
            }
            let requested_fps = settings.max_fps(settings.mode, u32::MAX);
            settings.vsync = display_sync;
            let ended = session(
                &data,
                known,
                View {
                    settings,
                    close_after: Some(Duration::from_secs(seconds.into())),
                    end_with_stdin: false,
                    max_frame_bytes,
                    show,
                    // Runs compare only when each window is the same.
                    remember_windows: false,
                },
            )?;
            report_bench(ended, seconds, requested_fps, display_sync, json.as_deref())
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

/// Turns one setting on or off when `state` says to, and returns the settings as they are then.
fn change(
    data: &Data,
    state: Option<cli::OnOff>,
    set: impl FnOnce(&mut Settings, bool),
) -> Result<Settings> {
    let mut settings = data.settings()?;
    if let Some(state) = state {
        set(&mut settings, state == cli::OnOff::On);
        data.set_settings(&settings)?;
    }
    Ok(settings)
}

fn known_host(data: &Data, host: &str) -> Result<KnownHost> {
    match data.known_hosts()?.find(host) {
        Ok(known) => Ok(known.clone()),
        Err(error @ LookupError::NotFound(_)) => {
            anyhow::bail!("{error}; pair with: deskstream pair {host} <pin>")
        }
        Err(error) => Err(error.into()),
    }
}

/// What `host` says of itself, its displays among it, asked for without starting a session.
fn host_presence(data: &Data, host: &KnownHost) -> Result<Presence> {
    let identity = data.identity()?;
    let endpoint = PresenceEndpoint::collecting(data.tokens());
    let (_watch, presence) = runtime()?
        .block_on(PresenceWatch::open_on(&endpoint, &identity, host))
        .with_context(|| format!("could not ask {} for its displays", host.name))?;
    Ok(presence)
}

/// What of `host` `choice` names, looked up before the session starts so the host starts its
/// capture on it.
fn pick_display(
    data: &Data,
    host: &KnownHost,
    choice: &displays::Choice,
) -> Result<displays::Wanted> {
    let presence = host_presence(data, host)?;
    displays::pick(&presence.displays, presence.makes_displays, choice).map_err(anyhow::Error::msg)
}

/// A benchmark's saved report: the summary, and why the run ended early when it did, so a run cut
/// short never passes for a full one.
#[derive(Serialize)]
struct BenchReport<'a> {
    requested_fps: u32,
    display_sync: bool,
    /// Why the run ended before its time; None when it ran all of it.
    ended_early: Option<&'a str>,
    #[serde(flatten)]
    summary: &'a Summary,
}

/// Prints and saves what a benchmark measured, however it ended, then fails if it ended early.
fn report_bench(
    ended: Ended,
    seconds: u32,
    requested_fps: u32,
    display_sync: bool,
    json: Option<&Path>,
) -> Result<()> {
    let summary = ended
        .summary
        .context("the benchmark lost its timings when drawing failed")?;
    // Printing fails when stdout is gone, as after a hangup; the saved report must not depend on it.
    let printed = write!(std::io::stdout(), "{summary}").context("could not print the report");
    let ended_early = match ended.reason {
        Some(reason) => Some(reason),
        None if ended.timed_out => None,
        None => Some("the window was closed".to_owned()),
    };
    if let Some(path) = json {
        write_json(
            path,
            &BenchReport {
                requested_fps,
                display_sync,
                ended_early: ended_early.as_deref(),
                summary: &summary,
            },
        )?;
    }
    match ended_early {
        Some(why) => anyhow::bail!("the benchmark ended before its {seconds} seconds: {why}"),
        None => printed,
    }
}

fn write_json(path: &Path, report: &BenchReport) -> Result<()> {
    let text = serde_json::to_string_pretty(report).context("could not encode the report")?;
    std::fs::write(path, text + "\n").with_context(|| format!("could not write {}", path.display()))
}

/// Raises the calling thread's scheduling priority for interactive streaming work:
/// `QOS_CLASS_USER_INTERACTIVE` on macOS so Apple Silicon keeps packet and render threads on
/// performance cores, and `THREAD_PRIORITY_ABOVE_NORMAL` on Windows so background workloads do
/// not preempt video frames.
pub(crate) fn raise_thread_priority() {
    #[cfg(target_os = "macos")]
    {
        unsafe extern "C" {
            fn pthread_set_qos_class_self_np(
                qos_class: u32,
                relative_priority: std::ffi::c_int,
            ) -> std::ffi::c_int;
        }
        // SAFETY: QOS_CLASS_USER_INTERACTIVE with relative priority 0 is valid on macOS.
        let status =
            unsafe { pthread_set_qos_class_self_np(dispatch2::DispatchQoS::UserInteractive.0, 0) };
        if status != 0 {
            tracing::debug!(status, "could not raise client thread QoS class");
        }
    }
    #[cfg(windows)]
    {
        use ::windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
        };
        // SAFETY: GetCurrentThread returns a pseudo-handle valid for the calling thread.
        if let Err(error) =
            unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) }
        {
            tracing::debug!(%error, "could not raise client thread priority");
        }
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("deskstream-net")
        .on_thread_start(raise_thread_priority)
        .enable_all()
        .build()
        .context("could not start the network runtime")
}

/// "this PC" or "this Mac", for messages about the computer the client runs on.
pub fn this_computer() -> &'static str {
    if cfg!(target_os = "macos") {
        "this Mac"
    } else {
        "this PC"
    }
}

fn pair(data: &Data, address: &str, pin: &[String]) -> Result<()> {
    // The host shows the PIN with a space, which a shell splits into two arguments.
    let pin: deskstream_net::Pin = pin
        .concat()
        .parse()
        .context("the PIN is the six digits the host shows under \"Pair a Device\"")?;
    let identity = data.identity()?;
    let settings = data.settings()?;
    let host = runtime()?
        .block_on(pair_device(&identity, address, &settings.host, &pin))
        .with_context(|| format!("could not pair with {address}"))?;
    let saved = save_pairing(data, host, |peer| {
        Ok(data
            .paired_clients()?
            .add(peer.name.clone(), peer.fingerprint)?)
    })?;
    saved
        .incoming
        .context("paired, but could not allow the device to connect back")?;
    let host = saved.peer;
    println!("Paired with {} ({}).", host.name, host.fingerprint.short());
    println!("Connect with: deskstream connect {address}");
    Ok(())
}

/// Advertise the same name and return port from the CLI and the desktop app.
pub async fn pair_device(
    identity: &deskstream_net::identity::Identity,
    address: &str,
    host: &settings::Host,
    pin: &deskstream_net::Pin,
) -> Result<KnownHost, deskstream_net::NetError> {
    let name = host
        .name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(data::client_name);
    deskstream_net::pair(identity, address, &name, Some(host.port), pin).await
}

pub struct SavedPairing {
    pub peer: KnownHost,
    pub incoming: Result<()>,
}

/// Save outgoing trust first. The launcher must use the live host's lock for the return
/// direction, and can still show the new card if that second write fails.
pub fn save_pairing(
    data: &Data,
    peer: KnownHost,
    allow_incoming: impl FnOnce(&KnownHost) -> Result<()>,
) -> Result<SavedPairing> {
    data.known_hosts()?.add(peer.clone())?;
    let incoming = allow_incoming(&peer);
    Ok(SavedPairing { peer, incoming })
}

/// Shows a session with `host` until it ends, on the calling thread, which runs the window's
/// event loop: the main thread on a Mac.
#[cfg(any(windows, target_os = "macos"))]
fn session(data: &Data, host: KnownHost, view: View) -> Result<Ended> {
    text::check_system_fonts()?;
    session::run(|network| platform::connect(data, host, network, view))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn session(_data: &Data, _host: KnownHost, _view: View) -> Result<Ended> {
    anyhow::bail!("sessions run on Windows and macOS; this build can only pair and list hosts")
}

#[cfg(any(windows, target_os = "macos"))]
fn decode_test(
    file: &Path,
    codec: deskstream_proto::control::Codec,
    reference: Option<&Path>,
) -> Result<()> {
    platform::decode_test(file, codec, reference)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn decode_test(
    _file: &Path,
    _codec: deskstream_proto::control::Codec,
    _reference: Option<&Path>,
) -> Result<()> {
    anyhow::bail!("decoding runs on Windows and macOS")
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use deskstream_proto::control::{DisplayId, StreamInfo, VideoFormat};

    use super::*;
    use crate::stats::{Startup, Stats};

    fn ended(reason: Option<&str>, timed_out: bool) -> Ended {
        Ended {
            reason: reason.map(str::to_owned),
            summary: Some(Stats::new(Startup::new(Instant::now())).summary(2_000_000, 0, None)),
            timed_out,
            stream: StreamInfo {
                format: VideoFormat::HevcMain,
                width: 1920,
                height: 1080,
                fps: 60,
                display: DisplayId(1),
                bitrate: 20_000_000,
            },
        }
    }

    fn saved(path: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn a_benchmark_cut_short_still_saves_its_numbers_and_why() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.json");
        for (reason, why) in [
            (Some("the host went away"), "the host went away"),
            (None, "the window was closed"),
        ] {
            let error = report_bench(ended(reason, false), 20, 60, false, Some(&path)).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!("the benchmark ended before its 20 seconds: {why}")
            );
            let report = saved(&path);
            assert_eq!(report["ended_early"], why);
            assert_eq!(report["seconds"], 2.0);
        }
    }

    #[test]
    fn a_full_benchmark_saves_no_reason() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("report.json");
        report_bench(ended(None, true), 20, 120, true, Some(&path)).unwrap();
        let report = saved(&path);
        assert!(report["ended_early"].is_null());
        assert_eq!(report["display_sync"], true);
        assert_eq!(report["requested_fps"], 120);
        assert_eq!(report["seconds"], 2.0);
    }
}
