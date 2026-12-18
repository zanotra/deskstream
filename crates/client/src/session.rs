//! Opening a session, the same on every platform. The hello says what the GPU decodes, which
//! takes making the GPU's device to find out, and that outlasts the handshake. So the hello
//! offers what was measured last time on the same GPU, driver and screen, and a device thread
//! makes the device and measures again for the next session meanwhile. Only a first session, or
//! one after a driver or screen change, waits for the device.

use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result};
use macstream_net::Clipboard;
use macstream_net::client::{ClientSession, Incoming, SessionOptions};
use macstream_net::store::KnownHost;
use macstream_proto::audio::ClientAudio;
use macstream_proto::control::{Fit, VideoFormat, VirtualMode};
use macstream_proto::share::Sharing;

use crate::data::Data;
use crate::decoding::Decoding;
use crate::stats::Startup;
use crate::{View, this_computer};

/// A platform's video decoding: its GPU device and what that decodes.
pub trait Gpu {
    /// The decoder device, made on the device thread and then used on the render thread.
    type Device: Send + 'static;

    /// Names the GPU and its driver, so a measurement is redone when either changes.
    fn identity() -> Result<String>;
    fn device() -> Result<Self::Device>;
    /// What `device` decodes and shows, and each format's frame limit at `screen`.
    fn measure(device: &Self::Device, gpu: String, screen: (u32, u32)) -> Result<Decoding>;
}

/// The display a session opens on, in pixels.
#[derive(Clone, Copy, Debug)]
pub struct Screen {
    pub width: u32,
    pub height: u32,
    pub refresh: u32,
}

/// A session the host accepted, with the device to decode it on.
pub struct Opened<D> {
    pub session: ClientSession,
    pub incoming: Incoming,
    pub device: D,
    /// The audio this client offered, which the host may have taken less of.
    pub offered: ClientAudio,
    /// The formats to ask for to change the video mid-session, when there is a choice.
    pub videos: Option<Videos>,
    /// The window stream 0 was asked for, which other streams follow on their own monitors.
    pub fit: Fit,
    pub startup: Startup,
}

/// The formats this client offers for each video choice in the session menu.
#[derive(Clone, Debug)]
pub struct Videos {
    pub quality: Vec<VideoFormat>,
    pub latency: Vec<VideoFormat>,
}

impl Videos {
    /// None when both choices would ask for the same format first, which leaves no choice.
    fn offered(decoding: &Decoding) -> Option<Self> {
        use crate::settings::Preset;
        let formats = |preset: Preset| {
            let (format, _) = preset.video()?;
            decoding
                .offer(format.only())
                .ok()
                .map(|(formats, _)| formats)
        };
        let (quality, latency) = (formats(Preset::Quality)?, formats(Preset::Latency)?);
        (quality.first() != latency.first()).then_some(Self { quality, latency })
    }

    /// The choice a stream in `format` is in: the one whose favourite it is. None when it is
    /// neither's, such as a 4:2:0 stream only a format chosen in the settings asks for.
    pub fn in_use(&self, format: VideoFormat) -> Option<crate::menu::Video> {
        if self.quality.first() == Some(&format) {
            Some(crate::menu::Video::Quality)
        } else if self.latency.first() == Some(&format) {
            Some(crate::menu::Video::Latency)
        } else {
            None
        }
    }

    pub fn formats(&self, video: crate::menu::Video) -> Vec<VideoFormat> {
        match video {
            crate::menu::Video::Quality => self.quality.clone(),
            crate::menu::Video::Latency => self.latency.clone(),
        }
    }
}

/// Connects to `host` and starts a session for `screen`, asking the host to make the displays in
/// `make`. `audio` says what sound this client offers; it runs once the handshake is done, while
/// the GPU's device is still being made. The session shares `clipboard` as Settings say, or
/// nothing when it is None.
#[allow(clippy::too_many_arguments)]
pub fn open<G: Gpu>(
    data: &Data,
    host: &KnownHost,
    runtime: &tokio::runtime::Runtime,
    view: &View,
    screen: Screen,
    make: Vec<VirtualMode>,
    mut startup: Startup,
    audio: impl FnOnce() -> ClientAudio,
    clipboard: Option<Arc<dyn Clipboard>>,
) -> Result<Opened<G::Device>> {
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
        .name("macstream-device".into())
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
            (device, made, measured)
        })
        .context("could not start making the GPU device")?;
    eprintln!("Connecting to {} at {}...", host.name, host.address);
    let connected = runtime.block_on(async {
        let connected = macstream_net::client::connect(&identity, host)
            .await
            .with_context(|| format!("could not connect to {}", host.name))?;
        startup.handshake_ms = startup.at(Instant::now());
        let offered = audio();
        let gpu = gpu_rx.await.context("making the GPU device crashed")?;
        let cached = cached
            .fits(&gpu, size)
            .then(|| cached.offer(view.settings.format.only()).ok())
            .flatten();
        let (formats, limit) = match cached {
            Some(offer) => {
                startup.codecs_ms = startup.at(Instant::now());
                offer
            }
            None => {
                let (measured, listed) = measured_rx
                    .await
                    .context("making the GPU device crashed")??;
                startup.codecs_ms = startup.at(listed);
                measured.offer(view.settings.format.only())?
            }
        };
        let fit = Fit {
            max_width: screen.width,
            max_height: screen.height,
            max_fps: view.settings.max_fps(screen.refresh),
            max_frame_bytes: view.max_frame_bytes.or(limit),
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
        };
        let (session, incoming) = connected
            .start(options)
            .await
            .with_context(|| format!("could not start a session with {}", host.name))?;
        anyhow::Ok((session, incoming, offered, fit))
    });
    let accepted = Instant::now();
    // Joined even when connecting failed, so the measurement is saved before the process exits
    // and a retry after a refusal offers what the GPU decodes now.
    let joined = device.join();
    let (session, incoming, offered, fit) = connected?;
    startup.accepted_ms = startup.at(accepted);
    let (device, made, measured) =
        joined.map_err(|_| anyhow::anyhow!("making the GPU device crashed"))?;
    let device = device?;
    startup.device_ms = startup.at(made);
    let measured = measured.context("could not find out what the GPU decodes")?;
    let stream = *session.stream.borrow();
    if !measured.decodes(stream.format) {
        session.close();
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
        videos: Videos::offered(&measured),
        fit,
        session,
        incoming,
        device,
        offered,
        startup,
    })
}
