use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIDevice};
use windows_core::Interface;

use deskstream_net::host::{HostPlatform, PlatformSession, PlatformStream, SessionRequest, View};
use deskstream_net::{
    AudioSink, Clipboard, CursorSink, FrameSink, MicrophonePacket, ReceivedFiles,
};
use deskstream_proto::audio::HostAudio;
use deskstream_proto::control::{DisplayId, Fit, Slot, StreamInfo, Target, VideoFormat};
use deskstream_proto::input::InputEvent;
use tracing::{info, warn};
use windows::Win32::System::Shutdown::LockWorkStation;

use super::capture::{Capture, Source};
use super::display::{self, Device, Devices, Display};
use super::encoder::{Config, Encoder};
use super::input::Injector;
use super::sound::SoundCapture;
use crate::encoding;
use crate::stream::{self, Settings};

/// The size each format is tried at when the host starts, to learn which NVENC makes.
const PROBE_SIZE: u32 = 256;

pub struct WinPlatform {
    /// Overrides the bitrate [`crate::sizing::bitrate`] would pick, in bits per second.
    bitrate: Option<u32>,
    encoders: Arc<Encoders>,
    devices: Arc<Devices>,
}

struct Encoders {
    path: PathBuf,
    cached: AtomicBool,
    formats: Mutex<Vec<VideoFormat>>,
}

impl WinPlatform {
    pub fn new(bitrate: Option<u32>, data: &Path) -> Self {
        let path = data.join("encoding.json");
        let (formats, cached) = supported_formats(&path, true).unwrap_or_else(|error| {
            tracing::warn!("no hardware encoder: {error}");
            (Vec::new(), false)
        });
        info!(formats = %VideoFormat::names(&formats), cached, "hardware encoders");
        Self {
            bitrate,
            encoders: Arc::new(Encoders {
                path,
                cached: AtomicBool::new(cached),
                formats: Mutex::new(formats),
            }),
            devices: Arc::default(),
        }
    }
}

impl Encoders {
    fn refresh_if_cached(&self) {
        if !self.cached.swap(false, Ordering::Relaxed) {
            return;
        }
        match supported_formats(&self.path, false) {
            Ok((formats, _)) => *self.formats.lock().unwrap_or_else(|p| p.into_inner()) = formats,
            Err(error) => {
                warn!(%error, "could not refresh hardware encoders");
                self.formats
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clear();
                if let Err(error) = std::fs::remove_file(&self.path)
                    && error.kind() != std::io::ErrorKind::NotFound
                {
                    warn!(%error, path = %self.path.display(), "cannot invalidate encoder cache");
                }
            }
        }
    }
}

fn adapter_identity(adapter: &IDXGIAdapter1) -> windows_core::Result<String> {
    // SAFETY: both calls only read the live DXGI adapter.
    unsafe {
        let desc = adapter.GetDesc1()?;
        let driver = adapter.CheckInterfaceSupport(&IDXGIDevice::IID)?;
        Ok(format!(
            "{:04x}:{:04x}:{:08x}:{:02x} driver {driver:x}",
            desc.VendorId, desc.DeviceId, desc.SubSysId, desc.Revision
        ))
    }
}

fn supported_formats(path: &Path, use_cache: bool) -> Result<(Vec<VideoFormat>, bool), String> {
    let adapter = match display::find(None) {
        Ok(screen) => screen.adapter,
        Err(error) => {
            info!("{error}; asking the largest GPU what it encodes");
            display::largest_adapter()?
        }
    };
    let gpu = adapter_identity(&adapter).unwrap_or_else(|error| {
        warn!(%error, "cannot identify GPU driver for encoder cache");
        String::new()
    });
    if use_cache && let Some(formats) = encoding::load(path, &gpu) {
        return Ok((formats, true));
    }
    let device = Device::new(&adapter)?;
    let mut failures = Vec::new();
    let formats: Vec<VideoFormat> = VideoFormat::ALL
        .into_iter()
        .filter(|&format| {
            let config = Config {
                format,
                width: PROBE_SIZE,
                height: PROBE_SIZE,
                fps: 60,
                bitrate: 1_000_000,
            };
            Encoder::new(&device.device, &config)
                .map_err(|error| {
                    tracing::debug!(format = format.name(), "{error}");
                    failures.push(error);
                })
                .is_ok()
        })
        .collect();
    // With none, why each failed is all there is to say, as when FFmpeg's DLLs are missing.
    if formats.is_empty() {
        // A missing DLL fails every format the same way.
        failures.dedup();
        return Err(failures.join("; "));
    }
    if let Err(error) = encoding::save(path, gpu, &formats) {
        warn!(%error, path = %path.display(), "cannot save encoder cache");
    }
    Ok((formats, false))
}

/// What the stream shows now and the encoder running, which a restart that fails opens again as
/// it was.
struct Running {
    source: Arc<Source>,
    format: VideoFormat,
    bitrate_divisor: u32,
    capture: Option<Capture>,
    paused: bool,
}

struct WinSession {
    encoders: Arc<Encoders>,
    devices: Arc<Devices>,
    /// The formats both sides support, in the client's order.
    formats: Vec<VideoFormat>,
    /// Overrides the bitrate [`crate::sizing::bitrate`] would pick, in bits per second.
    bitrate: Option<u32>,
    audio: HostAudio,
    cursor: CursorSink,
    injector: Arc<Injector>,
    /// Shared desktop-switch counter between capture and input so input follows UAC/Winlogon
    /// transitions immediately.
    desktop_epoch: Arc<AtomicU64>,
    /// Windows system sound lives beside the video stream, so restarting it leaves sound playing.
    _sound: Option<SoundCapture>,
    /// Keeps Windows at 1 ms timer resolution for capture pacing and QUIC timers during a session.
    _timer: super::TimerResolution,
}

/// The session's one stream.
struct WinStream {
    /// Overrides the bitrate [`crate::sizing::bitrate`] would pick, in bits per second.
    bitrate: Option<u32>,
    devices: Arc<Devices>,
    running: Mutex<Running>,
    injector: Arc<Injector>,
}

impl WinStream {
    fn running(&self) -> MutexGuard<'_, Running> {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Stops `running`'s capture, which finishes its encoder so its frames come first, and
    /// captures `source` into `next` instead. When that fails, the capture starts again as it
    /// was.
    fn replace(
        running: &mut Running,
        source: Arc<Source>,
        format: VideoFormat,
        bitrate_divisor: u32,
        next: Encoder,
    ) -> Result<(), String> {
        let paused = running.paused;
        running.capture = None;
        let settings = &source.settings;
        source.sink.begin_stream(settings.width, settings.height);
        match Capture::start(Arc::clone(&source), next, paused) {
            Ok(capture) => {
                *running = Running {
                    source,
                    format,
                    bitrate_divisor,
                    capture: Some(capture),
                    paused,
                };
                Ok(())
            }
            Err(error) => {
                let old = &running.source;
                old.sink
                    .begin_stream(old.settings.width, old.settings.height);
                let again = encoder(old, running.format, running.bitrate_divisor)
                    .and_then(|encoder| Capture::start(Arc::clone(old), encoder, paused));
                match again {
                    Ok(capture) => {
                        running.capture = Some(capture);
                        Err(error)
                    }
                    Err(again) => {
                        old.sink.capture_stopped();
                        Err(format!(
                            "{error}; restarting the capture as it was failed too: {again}"
                        ))
                    }
                }
            }
        }
    }
}

fn encoder(source: &Source, format: VideoFormat, bitrate_divisor: u32) -> Result<Encoder, String> {
    let settings = &source.settings;
    let config = Config {
        format,
        width: settings.width,
        height: settings.height,
        fps: settings.fps,
        bitrate: settings.bitrate(format, bitrate_divisor),
    };
    let began = Instant::now();
    let encoder = Encoder::new(&source.device.device, &config)?;
    info!(
        format = format.name(),
        width = config.width,
        height = config.height,
        fps = config.fps,
        bitrate = config.bitrate,
        took = ?began.elapsed(),
        "encoder ready"
    );
    Ok(encoder)
}

/// Everything a capture of `screen` on `device`, its GPU's, needs, sized for the client.
fn source(
    screen: &Display,
    device: Arc<Device>,
    view: &View,
    bitrate: Option<u32>,
    sink: FrameSink,
    cursor: CursorSink,
    desktop_epoch: Arc<AtomicU64>,
) -> Source {
    let pixels = (screen.rect.width as u32, screen.rect.height as u32);
    let settings = Settings::new(screen.id, pixels, screen.refresh_hz, view, bitrate);
    Source {
        device,
        output: screen.output.clone(),
        pixels,
        refresh_hz: screen.refresh_hz,
        view: *view,
        settings,
        scale: f64::from(settings.width) / f64::from(pixels.0.max(1)),
        sink,
        cursor,
        desktop_epoch,
    }
}

/// `old`'s display on the same device, sized to `fit` instead.
fn refit(old: &Source, fit: Fit, bitrate: Option<u32>) -> Source {
    let view = View { fit, ..old.view };
    let settings = Settings::new(
        old.settings.display,
        old.pixels,
        old.refresh_hz,
        &view,
        bitrate,
    );
    Source {
        view,
        settings,
        scale: f64::from(settings.width) / f64::from(old.pixels.0.max(1)),
        ..old.clone()
    }
}

impl PlatformSession for WinSession {
    fn audio(&self) -> HostAudio {
        self.audio
    }

    fn input(&self, slot: Slot, event: InputEvent) {
        // Only stream 0 ever opens; the client sends nothing for another.
        if slot == 0 {
            self.injector.handle(event);
        }
    }

    fn microphone(&self, _packet: MicrophonePacket) {}

    fn open(
        &self,
        slot: Slot,
        view: &View,
        sink: FrameSink,
    ) -> Result<Box<dyn PlatformStream>, String> {
        if slot != 0 {
            return Err("this host streams one display at a time".to_owned());
        }
        let screen = display::find(view.target.map(listed).transpose()?)?;
        let device = self.devices.on(&screen.adapter)?;
        self.devices.moved_to(&device);
        let source = Arc::new(source(
            &screen,
            device,
            view,
            self.bitrate,
            sink,
            self.cursor.clone(),
            Arc::clone(&self.desktop_epoch),
        ));
        let settings = &source.settings;
        source.sink.begin_stream(settings.width, settings.height);
        let (format, encoder) = stream::first_encoder(&self.formats, |format| {
            encoder(&source, format, 1).inspect_err(|error| {
                warn!(%error, format = format.name(), "cannot open hardware encoder");
                self.encoders.refresh_if_cached();
            })
        })?;
        let capture = Capture::start(Arc::clone(&source), encoder, false)?;
        self.injector
            .set_monitor(screen.rect, display::virtual_screen());
        Ok(Box::new(WinStream {
            bitrate: self.bitrate,
            devices: Arc::clone(&self.devices),
            running: Mutex::new(Running {
                source,
                format,
                bitrate_divisor: 1,
                capture: Some(capture),
                paused: false,
            }),
            injector: Arc::clone(&self.injector),
        }))
    }
}

impl Drop for WinSession {
    /// Lets go of whatever the client held.
    fn drop(&mut self) {
        self.injector.handle(InputEvent::ReleaseAll);
    }
}

impl PlatformStream for WinStream {
    fn info(&self) -> StreamInfo {
        let running = self.running();
        running
            .source
            .settings
            .info(running.format, running.bitrate_divisor)
    }

    fn restart(
        &self,
        format: VideoFormat,
        fit: Fit,
        bitrate_divisor: u32,
    ) -> Result<StreamInfo, String> {
        let mut running = self.running();
        let source = Arc::new(refit(&running.source, fit, self.bitrate));
        let _reserved = source.device.reserve();
        let next = encoder(&source, format, bitrate_divisor)?;
        Self::replace(
            &mut running,
            Arc::clone(&source),
            format,
            bitrate_divisor,
            next,
        )?;
        Ok(source.settings.info(format, bitrate_divisor))
    }

    fn show(&self, target: Target) -> Result<StreamInfo, String> {
        let screen = display::find(Some(listed(target)?))?;
        let mut running = self.running();
        let (format, divisor) = (running.format, running.bitrate_divisor);
        let old = &running.source;
        let source = Arc::new(source(
            &screen,
            self.devices.on(&screen.adapter)?,
            &old.view,
            self.bitrate,
            old.sink.clone(),
            old.cursor.clone(),
            Arc::clone(&old.desktop_epoch),
        ));
        let _reserved = source.device.reserve();
        let next = encoder(&source, format, divisor)?;
        Self::replace(&mut running, Arc::clone(&source), format, divisor, next)?;
        self.devices.moved_to(&source.device);
        // Under the lock, so input follows the capture in step.
        self.injector
            .set_monitor(screen.rect, display::virtual_screen());
        Ok(source.settings.info(format, divisor))
    }

    /// The capture thread stays, since the display stays on and the PC awake for as long as it
    /// runs. It also reports a display it cannot share again.
    fn set_paused(&self, paused: bool) {
        let mut running = self.running();
        running.paused = paused;
        if let Some(capture) = &running.capture {
            capture.set_paused(paused);
        }
    }
}

impl Drop for WinStream {
    /// Stops the capture, and with it the encoder.
    fn drop(&mut self) {
        self.running
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .capture
            .take();
    }
}

/// The monitor `target` names. Windows hosts show their own monitors only, so the host never
/// asks this platform to make a display.
fn listed(target: Target) -> Result<DisplayId, String> {
    match target {
        Target::Display(id) => Ok(id),
        Target::Virtual(_) => Err("this host cannot make a display for a session".to_owned()),
    }
}

impl HostPlatform for WinPlatform {
    fn formats(&self) -> Vec<VideoFormat> {
        self.encoders
            .formats
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn clipboard(&self) -> Option<Arc<dyn Clipboard>> {
        deskstream_clipboard::system()
    }

    fn lock_screen(&self) -> Result<(), String> {
        // SAFETY: plain Win32 call with no pointer arguments.
        unsafe { LockWorkStation() }.map_err(|error| {
            warn!(%error, "LockWorkStation failed");
            format!("LockWorkStation failed: {error}")
        })
    }

    fn makes_displays(&self) -> bool {
        false
    }

    fn received_files(&self) -> Option<ReceivedFiles> {
        deskstream_clipboard::received_files()
    }

    fn hand_over(&self) -> Option<Box<dyn Send>> {
        let device = self.devices.in_use()?;
        Some(Box::new(device))
    }

    fn start_session(
        &self,
        request: &SessionRequest,
        cursor: CursorSink,
        sound: AudioSink,
    ) -> Result<Box<dyn PlatformSession>, String> {
        let desktop = display::virtual_screen();
        // Sound that cannot start leaves the screen and input working.
        let sound = request
            .audio
            .sound
            .then(|| SoundCapture::start(sound))
            .transpose()
            .unwrap_or_else(|error| {
                warn!(%error, "streaming without sound");
                None
            });
        let audio = HostAudio {
            sound: sound.is_some(),
            microphone: false,
        };
        let desktop_epoch = Arc::new(AtomicU64::new(0));
        // The whole desktop until the stream opens on its monitor.
        let injector = Arc::new(Injector::new(desktop, desktop, Arc::clone(&desktop_epoch))?);
        Ok(Box::new(WinSession {
            encoders: Arc::clone(&self.encoders),
            devices: Arc::clone(&self.devices),
            formats: request.formats.clone(),
            bitrate: self.bitrate,
            audio,
            cursor,
            injector,
            desktop_epoch,
            _sound: sound,
            _timer: super::TimerResolution::new(),
        }))
    }
}
