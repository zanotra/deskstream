use std::sync::{Arc, Mutex, MutexGuard};

use macstream_net::host::{HostPlatform, PlatformSession, StreamRequest};
use macstream_net::{AudioSink, Clipboard, CursorSink, FrameSink, MicrophonePacket};
use macstream_proto::audio::HostAudio;
use macstream_proto::control::{StreamInfo, VideoFormat};
use macstream_proto::input::InputEvent;
use tracing::info;

use super::capture::{Capture, Source};
use super::display::{self, Device};
use super::encoder::{Config, Encoder};
use super::input::Injector;
use crate::stream::{self, Settings};

/// The size each format is tried at when the host starts, to learn which NVENC makes.
const PROBE_SIZE: u32 = 256;

pub struct WinPlatform {
    /// Overrides the bitrate [`crate::sizing::bitrate`] would pick, in bits per second.
    bitrate: Option<u32>,
    formats: Vec<VideoFormat>,
}

impl WinPlatform {
    pub fn new(bitrate: Option<u32>) -> Self {
        let formats = supported_formats().unwrap_or_else(|error| {
            tracing::warn!("no hardware encoder: {error}");
            Vec::new()
        });
        info!(formats = %VideoFormat::names(&formats), "hardware encoders");
        Self { bitrate, formats }
    }
}

/// The formats NVENC encodes, found by opening each on the primary display's GPU, or on the
/// largest GPU while no display is attached, as before anyone signs in.
fn supported_formats() -> Result<Vec<VideoFormat>, String> {
    let adapter = match display::primary() {
        Ok(screen) => screen.adapter,
        Err(error) => {
            info!("{error}; asking the largest GPU what it encodes");
            display::largest_adapter()?
        }
    };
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
    Ok(formats)
}

/// The encoder running now, which a restart that fails opens again as it was.
struct Running {
    format: VideoFormat,
    bitrate_divisor: u32,
    capture: Option<Capture>,
}

struct WinSession {
    source: Arc<Source>,
    running: Mutex<Running>,
    injector: Injector,
}

impl WinSession {
    fn running(&self) -> MutexGuard<'_, Running> {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Captures into a new encoder. The capture thread owns its encoder, so going back to a
    /// format means opening it again.
    fn capture(&self, format: VideoFormat, bitrate_divisor: u32) -> Result<Capture, String> {
        let encoder = encoder(&self.source, format, bitrate_divisor)?;
        Capture::start(Arc::clone(&self.source), encoder)
    }
}

fn encoder(source: &Source, format: VideoFormat, bitrate_divisor: u32) -> Result<Encoder, String> {
    let settings = &source.settings;
    Encoder::new(
        &source.device.device,
        &Config {
            format,
            width: settings.width,
            height: settings.height,
            fps: settings.fps,
            bitrate: settings.bitrate(format, bitrate_divisor),
        },
    )
}

impl PlatformSession for WinSession {
    fn info(&self) -> StreamInfo {
        self.source.settings.info(self.running().format)
    }

    fn audio(&self) -> HostAudio {
        HostAudio {
            sound: false,
            microphone: false,
        }
    }

    fn input(&self, event: InputEvent) {
        self.injector.handle(event);
    }

    fn microphone(&self, _packet: MicrophonePacket) {}

    fn restart(&self, format: VideoFormat, bitrate_divisor: u32) -> Result<StreamInfo, String> {
        let next = encoder(&self.source, format, bitrate_divisor)?;
        let mut running = self.running();
        // Stopping the capture finishes the old encoder, so its frames come first.
        running.capture = None;
        let settings = &self.source.settings;
        self.source
            .sink
            .begin_stream(settings.width, settings.height);
        match Capture::start(Arc::clone(&self.source), next) {
            Ok(capture) => {
                *running = Running {
                    format,
                    bitrate_divisor,
                    capture: Some(capture),
                };
                Ok(settings.info(format))
            }
            Err(error) => match self.capture(running.format, running.bitrate_divisor) {
                Ok(capture) => {
                    running.capture = Some(capture);
                    Err(error)
                }
                Err(again) => {
                    self.source.sink.capture_stopped();
                    Err(format!(
                        "{error}; restarting the capture as it was failed too: {again}"
                    ))
                }
            },
        }
    }
}

impl Drop for WinSession {
    /// Stops the capture, and with it the encoder, and lets go of whatever the client held.
    fn drop(&mut self) {
        self.running
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .capture
            .take();
        self.injector.handle(InputEvent::ReleaseAll);
    }
}

impl HostPlatform for WinPlatform {
    fn formats(&self) -> Vec<VideoFormat> {
        self.formats.clone()
    }

    fn clipboard(&self) -> Option<Arc<dyn Clipboard>> {
        macstream_clipboard::system()
    }

    fn start_session(
        &self,
        request: &StreamRequest,
        sink: FrameSink,
        cursor: CursorSink,
        _sound: AudioSink,
    ) -> Result<Box<dyn PlatformSession>, String> {
        let screen = display::primary()?;
        let device = Arc::new(Device::new(&screen.adapter)?);
        let pixels = (screen.rect.width as u32, screen.rect.height as u32);
        let settings = Settings::new(pixels, screen.refresh_hz, request, self.bitrate);
        sink.begin_stream(settings.width, settings.height);
        let source = Arc::new(Source {
            device,
            output: screen.output,
            settings,
            scale: f64::from(settings.width) / f64::from(pixels.0.max(1)),
            sink,
            cursor,
        });
        let (format, encoder) =
            stream::first_encoder(&request.formats, |format| encoder(&source, format, 1))?;
        let capture = Capture::start(Arc::clone(&source), encoder)?;
        Ok(Box::new(WinSession {
            source,
            running: Mutex::new(Running {
                format,
                bitrate_divisor: 1,
                capture: Some(capture),
            }),
            injector: Injector::new(screen.rect, display::virtual_screen()),
        }))
    }
}
