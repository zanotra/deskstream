//! Opening a session, the same on every platform. The hello says what the GPU decodes, which
//! takes making the GPU's device to find out, and that outlasts the handshake. So the hello
//! offers what was measured last time on the same GPU, driver and screen, and a device thread
//! makes the device and measures again for the next session meanwhile. Only a first session, or
//! one after a driver or screen change, waits for the device. The thread then makes what draws
//! the pictures, so that is ready by the time the host accepts and its first frame arrives.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use deskstream_net::Clipboard;
use deskstream_net::client::{ClientSession, Incoming, SessionOptions};
use deskstream_net::store::KnownHost;
use deskstream_net::transport::SessionEndpoint;
use deskstream_proto::audio::ClientAudio;
use deskstream_proto::control::{Fit, StreamInfo, VideoFormat, VirtualMode};
use deskstream_proto::share::Sharing;

use crate::data::Data;
use crate::decoding::Decoding;
use crate::settings::{Mode, SessionSettings};
use crate::stats::Startup;
use crate::{View, this_computer};

/// A platform's video decoding: its GPU device and what that decodes.
pub trait Gpu {
    /// The device that decodes and draws.
    type Device;
    /// What a session draws with, made on the device thread and then used on the render thread.
    type Drawing: Send + 'static;

    /// Names the GPU and its driver, so a measurement is redone when either changes.
    fn identity() -> Result<String>;
    fn device() -> Result<Self::Device>;
    /// What `device` decodes and shows, and each format's frame limit at `screen`.
    fn measure(device: &Self::Device, gpu: String, screen: (u32, u32)) -> Result<Decoding>;
    /// Makes everything drawing needs that takes neither a window nor the stream's format. Runs
    /// after `measure`, which a first session's hello waits for.
    fn drawing(device: Self::Device) -> Result<Self::Drawing>;
}

/// The display a session opens on, in pixels.
#[derive(Clone, Copy, Debug)]
pub struct Screen {
    pub width: u32,
    pub height: u32,
    pub refresh: u32,
}

/// A session the host accepted, with what draws it.
pub struct Opened<D> {
    pub session: ClientSession,
    pub incoming: Incoming,
    pub drawing: D,
    /// The audio this client offered, which the host may have taken less of.
    pub offered: ClientAudio,
    /// What to ask for in each video mode, on the screen the session opened on.
    pub videos: Videos,
    pub startup: Startup,
}

/// What this client asks for in one video mode.
#[derive(Clone, Debug, PartialEq)]
pub struct Choice {
    pub formats: Vec<VideoFormat>,
    pub fit: Fit,
}

impl Choice {
    /// Whether this starts the same stream as `other`, whatever either falls back to.
    fn starts_as(&self, other: &Self) -> bool {
        let fit = |choice: &Self| {
            let fit = choice.fit;
            (fit.max_width, fit.max_height, fit.max_fps)
        };
        self.formats.first() == other.formats.first() && fit(self) == fit(other)
    }

    /// Whether a stream in `stream` is what this asks for.
    fn streams(&self, stream: &StreamInfo) -> bool {
        self.formats.first() == Some(&stream.format)
            && stream.width <= self.fit.max_width
            && stream.height <= self.fit.max_height
            && stream.fps <= self.fit.max_fps
    }
}

/// What this client asks for in each video mode on the monitor of one window. The windows of a
/// session share the mode asked for last.
#[derive(Clone, Debug)]
pub struct Videos {
    session: Arc<SessionVideos>,
    screen: Screen,
}

/// What every window of a session asks for its video from.
#[derive(Debug)]
struct SessionVideos {
    decoding: Decoding,
    settings: SessionSettings,
    /// The frame limit the command line set, which replaces the decoder's.
    max_frame_bytes: Option<u32>,
    asked: Mutex<Mode>,
}

impl Videos {
    pub(crate) fn new(decoding: Decoding, view: &View, screen: Screen) -> Self {
        Self {
            session: Arc::new(SessionVideos {
                decoding,
                settings: view.settings.clone(),
                max_frame_bytes: view.max_frame_bytes,
                asked: Mutex::new(view.settings.mode),
            }),
            screen,
        }
    }

    /// The same session's videos for a window on `screen`.
    pub fn on(&self, screen: Screen) -> Self {
        Self {
            session: Arc::clone(&self.session),
            screen,
        }
    }

    pub fn screen(&self) -> Screen {
        self.screen
    }

    /// Follows the window to `screen`, or to its new mode. What to ask the host for there in the
    /// mode asked for last, or None when that is what it was asked for before.
    pub fn follow(&mut self, screen: Screen) -> Result<Option<Choice>> {
        let mode = self.asked();
        let before = self.choice(mode)?;
        self.screen = screen;
        let now = self.choice(mode)?;
        Ok((now != before).then_some(now))
    }

    /// What to ask for in `mode`, of what the GPU shows.
    pub fn choice(&self, mode: Mode) -> Result<Choice> {
        let session = &self.session;
        let (formats, limit) = session.decoding.offer(session.settings.format(mode))?;
        let (width, height) = mode.size((self.screen.width, self.screen.height));
        // The decoder's limit is for a picture of the measured screen's size; another size
        // gets its share.
        let measured = session.decoding.screen;
        let measured = (u64::from(measured.0) * u64::from(measured.1)).max(1);
        let share = |bytes: u32| {
            let share = u64::from(bytes) * u64::from(width) * u64::from(height);
            u32::try_from(share / measured).unwrap_or(u32::MAX)
        };
        Ok(Choice {
            formats,
            fit: Fit {
                max_width: width,
                max_height: height,
                max_fps: session.settings.max_fps(mode, self.screen.refresh),
                max_frame_bytes: session.max_frame_bytes.or(limit.map(share)),
            },
        })
    }

    /// The mode asked for last: at the start, the one Settings say.
    pub fn asked(&self) -> Mode {
        *self
            .session
            .asked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Both modes, when both can be asked for and they start different streams.
    fn offered(&self) -> Option<[Choice; 2]> {
        let quality = self.choice(Mode::Quality).ok()?;
        let latency = self.choice(Mode::Latency).ok()?;
        (!quality.starts_as(&latency)).then_some([quality, latency])
    }

    /// Whether the session menu offers a choice of video.
    pub fn offers_choice(&self) -> bool {
        self.offered().is_some()
    }

    /// The mode a stream in `stream` is in: the one that asks for it, the mode asked for last
    /// when both do. None when neither does, such as after the host fell back to a smaller
    /// format for the decoder.
    pub fn in_use(&self, stream: &StreamInfo) -> Option<Mode> {
        let [quality, latency] = self.offered()?;
        let asked = self.asked();
        let choice = |mode| match mode {
            Mode::Quality => &quality,
            Mode::Latency => &latency,
        };
        [asked, Mode::Quality, Mode::Latency]
            .into_iter()
            .find(|&mode| choice(mode).streams(stream))
    }

    /// What to ask the host for to stream in `mode`, which counts as asked from now on. None
    /// when there is no choice of video.
    pub fn ask(&self, mode: Mode) -> Option<Choice> {
        let [quality, latency] = self.offered()?;
        *self
            .session
            .asked
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = mode;
        Some(match mode {
            Mode::Quality => quality,
            Mode::Latency => latency,
        })
    }
}

/// What a session runs on: the network's threads, and what it connects through.
pub struct Network {
    pub runtime: tokio::runtime::Runtime,
    pub endpoint: SessionEndpoint,
}

/// Runs `session`. However it ends, with an error after the host accepted among them, the host
/// hears of it before this returns.
pub fn run<T>(session: impl FnOnce(&Network) -> Result<T>) -> Result<T> {
    let network = Network {
        runtime: crate::runtime()?,
        endpoint: SessionEndpoint::default(),
    };
    let ended = session(&network);
    network.runtime.block_on(network.endpoint.close());
    network.runtime.shutdown_timeout(Duration::from_secs(1));
    ended
}

/// Connects to `host` and starts a session for `screen`, asking the host to make the displays in
/// `make`. `audio` says what sound this client offers; it runs once the handshake is done, while
/// the GPU's device is still being made. The session shares `clipboard` as Settings say, or
/// nothing when it is None.
#[allow(clippy::too_many_arguments)]
pub fn open<G: Gpu>(
    data: &Data,
    host: &KnownHost,
    network: &Network,
    view: &View,
    screen: Screen,
    make: Vec<VirtualMode>,
    mut startup: Startup,
    audio: impl FnOnce() -> ClientAudio,
    clipboard: Option<Arc<dyn Clipboard>>,
) -> Result<Opened<G::Drawing>> {
    let identity = data.identity()?;
    let size = (screen.width, screen.height);
    let cached = data.decoding().unwrap_or_else(|error| {
        tracing::warn!("{error:#}");
        Decoding::default()
    });
    let (last, kept) = (cached.clone(), data.clone());
    let (gpu_tx, gpu_rx) = tokio::sync::oneshot::channel();
    let (measured_tx, measured_rx) = tokio::sync::oneshot::channel();
    let device = std::thread::Builder::new()
        .name("deskstream-device".into())
        .spawn(move || {
            let gpu = G::identity().unwrap_or_else(|error| {
                tracing::warn!("could not identify the GPU: {error:#}");
                String::new()
            });
            // Fails only once connecting already failed.
            let _ = gpu_tx.send(gpu.clone());
            let device = G::device();
            let made = Instant::now();
            let measured = match &device {
                Ok(device) => G::measure(device, gpu, size),
                Err(error) => Err(anyhow::anyhow!("{error:#}")),
            };
            // Kept whatever becomes of this session, so a retry never repeats a stale hello.
            if let Ok(measured) = &measured
                && *measured != last
                && !measured.gpu.is_empty()
                && let Err(error) = kept.set_decoding(measured)
            {
                tracing::warn!("could not keep what the GPU decodes: {error:#}");
            }
            // Nobody waits for it when the hello used last time's.
            let _ = measured_tx.send(
                measured
                    .as_ref()
                    .map(|measured| (measured.clone(), Instant::now()))
                    .map_err(|error| anyhow::anyhow!("{error:#}")),
            );
            let drawing = device.and_then(G::drawing);
            (made, measured, drawing, Instant::now())
        })
        .context("could not start making the GPU device")?;
    eprintln!("Connecting to {} at {}...", host.name, host.address);
    let tokens = data.tokens();
    let connected = network.runtime.block_on(async {
        let connected =
            deskstream_net::client::connect(&network.endpoint, &identity, host, Some(&tokens))
                .await
                .with_context(|| format!("could not connect to {}", host.name))?;
        startup.handshake_ms = startup.at(Instant::now());
        let offered = audio();
        let gpu = gpu_rx.await.context("making the GPU device crashed")?;
        let choice = |decoding: &Decoding| {
            Videos::new(decoding.clone(), view, screen).choice(view.settings.mode)
        };
        let cached = cached
            .fits(&gpu, size)
            .then(|| choice(&cached).ok())
            .flatten();
        let Choice { formats, fit } = match cached {
            Some(choice) => {
                startup.codecs_ms = startup.at(Instant::now());
                choice
            }
            None => {
                let (measured, listed) = measured_rx
                    .await
                    .context("making the GPU device crashed")??;
                startup.codecs_ms = startup.at(listed);
                choice(&measured)?
            }
        };
        let options = SessionOptions {
            formats,
            fit,
            max_bitrate: view.settings.max_bitrate(),
            audio: offered,
            sharing: if clipboard.is_some() {
                view.settings.sharing
            } else {
                Sharing::NONE
            },
            clipboard,
            show: view
                .show
                .map(|wanted| wanted.target(crate::displays::sized_to(size, screen.refresh))),
            make,
            requests: view.settings.requests,
            // macOS speeds a wheel up before the window hears of it; Windows does not.
            raw_wheel: cfg!(windows),
        };
        let (session, incoming) = connected
            .start(options)
            .await
            .with_context(|| format!("could not start a session with {}", host.name))?;
        anyhow::Ok((session, incoming, offered))
    });
    let accepted = Instant::now();
    // Joined even when connecting failed, so the measurement is saved before the process exits
    // and a retry after a refusal offers what the GPU decodes now.
    let joined = device.join();
    let (session, incoming, offered) = connected?;
    startup.accepted_ms = startup.at(accepted);
    let (made, measured, drawing, ready) =
        joined.map_err(|_| anyhow::anyhow!("making the GPU device crashed"))?;
    // First, since without a device nothing was measured either.
    let drawing = drawing?;
    startup.device_ms = startup.at(made);
    startup.prepared_ms = startup.at(ready);
    let measured = measured.context("could not find out what the GPU decodes")?;
    let stream = *session.stream.borrow();
    if !measured.decodes(stream.format) {
        anyhow::bail!(
            "{} no longer decodes {}, which it offered from what it measured last time; \
             connect again",
            this_computer(),
            stream.format.name()
        );
    }
    let shown = crate::displays::label(&session.displays.borrow(), stream.display)
        .map_or_else(String::new, |display| format!(" of {display}"));
    eprintln!(
        "Connected to {}: {} {}x{} at {} fps{shown}.",
        session.host_name,
        stream.format.name(),
        stream.width,
        stream.height,
        stream.fps
    );
    Ok(Opened {
        videos: Videos::new(measured, view, screen),
        session,
        incoming,
        drawing,
        offered,
        startup,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use VideoFormat::*;
    use deskstream_net::identity::Fingerprint;

    fn videos(formats: &[VideoFormat], screen: Screen) -> Videos {
        let decoding = Decoding {
            gpu: "gpu".into(),
            screen: (screen.width, screen.height),
            formats: formats.iter().map(|&format| (format, None)).collect(),
        };
        let view = View {
            settings: crate::settings::Settings::default().for_device(Fingerprint([3; 32])),
            close_after: None,
            end_with_stdin: false,
            max_frame_bytes: None,
            show: None,
            remember_windows: false,
        };
        Videos::new(decoding, &view, screen)
    }

    #[test]
    fn quality_can_request_4k120_without_exceeding_either_display_limit() {
        let screen = Screen {
            width: 3840,
            height: 2160,
            refresh: 120,
        };
        let mut videos = videos(&[HevcMain, H264], screen);
        Arc::get_mut(&mut videos.session)
            .unwrap()
            .settings
            .frame_rate = crate::settings::FrameRate::Limit(120);
        let fit = videos.choice(Mode::Quality).unwrap().fit;
        assert_eq!(
            (fit.max_width, fit.max_height, fit.max_fps),
            (3840, 2160, 120)
        );
        let slower = videos.on(Screen {
            refresh: 60,
            ..screen
        });
        assert_eq!(slower.choice(Mode::Quality).unwrap().fit.max_fps, 60);
        assert_eq!(videos.ask(Mode::Latency).unwrap().fit.max_height, 1296);
        assert_eq!(videos.ask(Mode::Quality).unwrap().fit, fit);
    }

    #[test]
    fn a_window_moved_to_another_monitor_asks_for_what_fits_it() {
        let screen = |width, height, refresh| Screen {
            width,
            height,
            refresh,
        };
        let (small, large) = (screen(1920, 1080, 60), screen(2560, 1440, 60));
        let mut moved = videos(&[HevcMain, H264], small);
        let fit = |choice: Option<Choice>| {
            let fit = choice.unwrap().fit;
            (fit.max_width, fit.max_height)
        };
        assert_eq!(fit(moved.follow(large).unwrap()), (2560, 1440));
        assert_eq!(
            moved.follow(large).unwrap(),
            None,
            "moved on the same monitor"
        );
        moved.ask(Mode::Latency).unwrap();
        assert_eq!(
            moved.follow(screen(3840, 2160, 60)).unwrap(),
            None,
            "in the mode asked for last, which takes no more pixels there"
        );
        assert_eq!(fit(moved.follow(small).unwrap()), (1920, 1080));
    }

    #[test]
    fn offers_a_choice_only_when_the_modes_start_different_streams() {
        let (small, large) = (
            Screen {
                width: 1920,
                height: 1080,
                refresh: 60,
            },
            Screen {
                width: 3840,
                height: 2160,
                refresh: 120,
            },
        );
        // Both start HEVC 4:2:0 at 1920x1080 and 60 fps; only the fallback differs.
        assert!(!videos(&[HevcMain, H264], small).offers_choice());
        assert!(videos(&[HevcMain, H264], large).offers_choice());
        assert!(videos(&[HevcMain444_10, HevcMain, H264], small).offers_choice());
    }
}
