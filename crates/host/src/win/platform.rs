use std::sync::{Arc, Mutex, MutexGuard};

use macstream_net::host::{HostPlatform, PlatformSession, StreamRequest};
use macstream_net::{AudioSink, Clipboard, CursorSink, FrameSink, MicrophonePacket, ReceivedFiles};
use macstream_proto::audio::HostAudio;
use macstream_proto::control::{DisplayId, StreamInfo, Target, VideoFormat};
use macstream_proto::input::InputEvent;
use tracing::info;

use super::capture::{Capture, Source};
use super::display::{self, Device, Display};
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
    let adapter = match display::find(None) {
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

/// What the stream shows now and the encoder running, which a restart that fails opens again as
/// it was.
struct Running {
    source: Arc<Source>,
    format: VideoFormat,
    bitrate_divisor: u32,
    capture: Option<Capture>,
}

struct WinSession {
    request: StreamRequest,
    /// Overrides the bitrate [`crate::sizing::bitrate`] would pick, in bits per second.
    bitrate: Option<u32>,
    running: Mutex<Running>,
    injector: Injector,
}

impl WinSession {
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
        running.capture = None;
        let settings = &source.settings;
        source.sink.begin_stream(settings.width, settings.height);
        match Capture::start(Arc::clone(&source), next) {
            Ok(capture) => {
                *running = Running {
                    source,
                    format,
                    bitrate_divisor,
                    capture: Some(capture),
                };
                Ok(())
            }
            Err(error) => {
                let old = &running.source;
                old.sink
                    .begin_stream(old.settings.width, old.settings.height);
                let again = encoder(old, running.format, running.bitrate_divisor)
                    .and_then(|encoder| Capture::start(Arc::clone(old), encoder));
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

/// Everything a capture of `screen` needs, sized for the client.
fn source(
    screen: &Display,
    request: &StreamRequest,
    bitrate: Option<u32>,
    sink: FrameSink,
    cursor: CursorSink,
) -> Result<Source, String> {
    let device = Arc::new(Device::new(&screen.adapter)?);
    let pixels = (screen.rect.width as u32, screen.rect.height as u32);
    let settings = Settings::new(screen.id, pixels, screen.refresh_hz, request, bitrate);
    Ok(Source {
        device,
        output: screen.output.clone(),
        settings,
        scale: f64::from(settings.width) / f64::from(pixels.0.max(1)),
        sink,
        cursor,
    })
}

impl PlatformSession for WinSession {
    fn info(&self) -> StreamInfo {
        let running = self.running();
        running.source.settings.info(running.format)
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
        let mut running = self.running();
        let source = Arc::clone(&running.source);
        let next = encoder(&source, format, bitrate_divisor)?;
        Self::replace(
            &mut running,
            Arc::clone(&source),
            format,
            bitrate_divisor,
            next,
        )?;
        Ok(source.settings.info(format))
    }

    fn show(&self, target: Target) -> Result<StreamInfo, String> {
        let screen = display::find(Some(listed(target)?))?;
        let mut running = self.running();
        let (format, divisor) = (running.format, running.bitrate_divisor);
        let old = &running.source;
        let source = Arc::new(source(
            &screen,
            &self.request,
            self.bitrate,
            old.sink.clone(),
            old.cursor.clone(),
        )?);
        let next = encoder(&source, format, divisor)?;
        Self::replace(&mut running, Arc::clone(&source), format, divisor, next)?;
        // Under the lock, so input follows the capture in step.
        self.injector
            .set_monitor(screen.rect, display::virtual_screen());
        Ok(source.settings.info(format))
    }

    fn made(&self) -> Vec<Option<DisplayId>> {
        // Never asked to make any: it does not make displays.
        Vec::new()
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
        self.formats.clone()
    }

    fn clipboard(&self) -> Option<Arc<dyn Clipboard>> {
        macstream_clipboard::system()
    }

    fn lock_screen(&self) -> Result<(), String> {
        Err("the Windows host cannot lock the screen yet".to_owned())
    }

    fn makes_displays(&self) -> bool {
        false
    }

    fn received_files(&self) -> Option<ReceivedFiles> {
        macstream_clipboard::received_files()
    }

    fn start_session(
        &self,
        request: &StreamRequest,
        sink: FrameSink,
        cursor: CursorSink,
        _sound: AudioSink,
    ) -> Result<Box<dyn PlatformSession>, String> {
        let screen = display::find(request.show.map(listed).transpose()?)?;
        let source = Arc::new(source(&screen, request, self.bitrate, sink, cursor)?);
        let settings = &source.settings;
        source.sink.begin_stream(settings.width, settings.height);
        let (format, encoder) =
            stream::first_encoder(&request.formats, |format| encoder(&source, format, 1))?;
        let capture = Capture::start(Arc::clone(&source), encoder)?;
        Ok(Box::new(WinSession {
            request: request.clone(),
            bitrate: self.bitrate,
            running: Mutex::new(Running {
                source,
                format,
                bitrate_divisor: 1,
                capture: Some(capture),
            }),
            injector: Injector::new(screen.rect, display::virtual_screen()),
        }))
    }
}
