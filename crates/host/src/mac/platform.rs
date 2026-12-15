use std::sync::{Arc, Mutex};

use macstream_net::host::{HostPlatform, PlatformSession, StreamRequest};
use macstream_net::{AudioSink, CursorSink, FrameSink, MicrophonePacket};
use macstream_proto::audio::HostAudio;
use macstream_proto::control::{StreamInfo, VideoFormat};
use macstream_proto::input::InputEvent;
use objc2_core_graphics::{CGDirectDisplayID, CGDisplayBounds};
use tracing::{info, warn};

use super::awake::KeepAwake;
use super::capture::{self, Capture};
use super::cursor::CursorMonitor;
use super::display;
use super::encoder::{self, Encoder, EncoderConfig};
use super::input::Injector;
use super::microphone::{self, Microphone};
use super::permissions;
use super::sound::SoundEncoder;
use crate::sizing;

pub struct MacPlatform {
    /// Overrides the bitrate [`sizing::bitrate`] would pick, in bits per second.
    bitrate: Option<u32>,
    formats: Vec<VideoFormat>,
}

impl MacPlatform {
    pub fn new(bitrate: Option<u32>) -> Self {
        let formats = encoder::supported_formats();
        info!(formats = %VideoFormat::names(&formats), "hardware encoders");
        Self { bitrate, formats }
    }
}

/// What every encoder and capture of one session share.
struct Stream {
    display: CGDirectDisplayID,
    width: u32,
    height: u32,
    fps: u32,
    /// Overrides the bitrate [`sizing::bitrate`] would pick, in bits per second.
    bitrate: Option<u32>,
    shows_cursor: bool,
    /// Every capture of the session hands the Mac's sound to this one encoder, so a restart
    /// only pauses the sound.
    sound: Option<Arc<Mutex<SoundEncoder>>>,
    sink: FrameSink,
}

impl Stream {
    fn encoder(&self, format: VideoFormat, bitrate_divisor: u32) -> Result<Encoder, String> {
        let bitrate = self
            .bitrate
            .unwrap_or_else(|| sizing::bitrate((self.width, self.height), self.fps, format));
        let config = EncoderConfig {
            format,
            width: self.width,
            height: self.height,
            fps: self.fps,
            bitrate: bitrate / bitrate_divisor.max(1),
        };
        Encoder::new(&config, self.sink.clone())
    }

    /// Captures in the pixel format `format`'s encoder takes, the only one it is ever given.
    fn capture(&self, format: VideoFormat, encoder: &Arc<Encoder>) -> Result<Capture, String> {
        capture::start(
            self.display,
            capture::Format {
                width: self.width,
                height: self.height,
                fps: self.fps,
                pixel_format: encoder::capture_pixel_format(format),
                shows_cursor: self.shows_cursor,
                sound: self.sound.clone(),
            },
            Arc::clone(encoder),
            self.sink.clone(),
        )
    }

    fn info(&self, format: VideoFormat) -> StreamInfo {
        StreamInfo {
            format,
            width: self.width,
            height: self.height,
            fps: self.fps,
        }
    }
}

struct Running {
    format: VideoFormat,
    encoder: Arc<Encoder>,
    /// Taken while the encoder is swapped, and in `drop`. ScreenCaptureKit's stream is only ever
    /// used under this lock, which makes the session shareable without claiming that SCStream is
    /// safe to use from two threads at once.
    capture: Option<Capture>,
}

struct MacSession {
    stream: Stream,
    audio: HostAudio,
    running: Mutex<Running>,
    _cursor: Option<CursorMonitor>,
    injector: Injector,
    microphone: Option<Microphone>,
    _awake: KeepAwake,
}

impl MacSession {
    fn running(&self) -> std::sync::MutexGuard<'_, Running> {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl PlatformSession for MacSession {
    fn info(&self) -> StreamInfo {
        self.stream.info(self.running().format)
    }

    fn audio(&self) -> HostAudio {
        self.audio
    }

    fn input(&self, event: InputEvent) {
        self.injector.handle(event);
    }

    fn microphone(&self, packet: MicrophonePacket) {
        if let Some(microphone) = &self.microphone {
            microphone.push(packet);
        }
    }

    fn restart(&self, format: VideoFormat, bitrate_divisor: u32) -> Result<StreamInfo, String> {
        let encoder = Arc::new(self.stream.encoder(format, bitrate_divisor)?);
        let mut running = self.running();
        // Stopping the capture first means no picture reaches the old encoder from here on,
        // and finishing it puts all its frames ahead of the new encoder's.
        running.capture = None;
        running.encoder.finish();
        self.stream
            .sink
            .begin_stream(self.stream.width, self.stream.height);
        match self.stream.capture(format, &encoder) {
            Ok(capture) => {
                *running = Running {
                    format,
                    encoder,
                    capture: Some(capture),
                };
                Ok(self.stream.info(format))
            }
            Err(error) => match self.stream.capture(running.format, &running.encoder) {
                Ok(capture) => {
                    running.capture = Some(capture);
                    Err(error)
                }
                Err(again) => {
                    self.stream.sink.capture_stopped();
                    Err(format!(
                        "{error}; restarting the capture as it was failed too: {again}"
                    ))
                }
            },
        }
    }
}

impl Drop for MacSession {
    /// Stops capture before the encoder goes, so no frame arrives at a torn-down encoder, and
    /// lets go of whatever the client still held down.
    fn drop(&mut self) {
        self.running
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .capture
            .take();
        self.injector.handle(InputEvent::ReleaseAll);
    }
}

impl HostPlatform for MacPlatform {
    fn formats(&self) -> Vec<VideoFormat> {
        self.formats.clone()
    }

    fn start_session(
        &self,
        request: &StreamRequest,
        sink: FrameSink,
        cursor: CursorSink,
        sound: AudioSink,
    ) -> Result<Box<dyn PlatformSession>, String> {
        if !permissions::screen_recording_allowed() {
            return Err("Screen Recording is not allowed for macstream Host on the Mac".to_owned());
        }
        if !permissions::accessibility_allowed(false) {
            return Err(
                "Accessibility is not allowed for macstream Host on the Mac, so it cannot use the keyboard and mouse"
                    .to_owned(),
            );
        }
        let screen = display::main_display();
        let (width, height) =
            sizing::capture_size(screen.pixels, (request.max_width, request.max_height));
        let fps = sizing::frame_rate(screen.refresh_hz, request.max_fps);
        info!(display = ?screen.pixels, refresh = screen.refresh_hz, width, height, fps, "starting a stream");
        sink.begin_stream(width, height);

        // Video pixels per point of the display, so the pointer is drawn at the video's scale.
        let scale = f64::from(width) / CGDisplayBounds(screen.id).size.width;
        let monitor = CursorMonitor::start(scale, cursor);
        if monitor.is_none() {
            info!("macOS does not share the pointer's shape, so the video carries the pointer");
        }
        // Sound that cannot start leaves the screen and input working.
        let sound = request
            .audio
            .sound
            .then(|| SoundEncoder::new(sound))
            .transpose()
            .unwrap_or_else(|error| {
                warn!(%error, "streaming without sound");
                None
            });
        let mut stream = Stream {
            display: screen.id,
            width,
            height,
            fps,
            bitrate: self.bitrate,
            shows_cursor: monitor.is_none(),
            sound: sound.map(|sound| Arc::new(Mutex::new(sound))),
            sink,
        };
        let mut failures = Vec::new();
        let mut chosen = None;
        for &format in &request.formats {
            match stream.encoder(format, 1) {
                Ok(encoder) => {
                    chosen = Some((format, Arc::new(encoder)));
                    break;
                }
                Err(error) => failures.push(error),
            }
        }
        let Some((format, encoder)) = chosen else {
            return Err(failures.join("; "));
        };
        // Before capture starts, which needs the display on.
        let awake = KeepAwake::new();
        let capture = stream.capture(format, &encoder)?;
        // As with sound, a microphone with nowhere to play leaves the session working.
        let microphone = (request.audio.microphone && microphone::available())
            .then(Microphone::start)
            .transpose()
            .unwrap_or_else(|error| {
                warn!("taking no microphone: {error:#}");
                None
            });
        let audio = HostAudio {
            sound: capture.captures_sound(),
            microphone: microphone.is_some(),
        };
        // The session has no sound then, so later captures should not ask for it.
        if !audio.sound {
            stream.sound = None;
        }
        Ok(Box::new(MacSession {
            stream,
            running: Mutex::new(Running {
                format,
                encoder,
                capture: Some(capture),
            }),
            audio,
            _cursor: monitor,
            injector: Injector::new(screen.id),
            microphone,
            _awake: awake,
        }))
    }
}
