use std::sync::{Arc, Mutex};

use macstream_net::host::{HostPlatform, PlatformSession, StreamRequest};
use macstream_net::{AudioSink, CursorSink, FrameSink, MicrophonePacket};
use macstream_proto::audio::HostAudio;
use macstream_proto::control::{Codec, StreamInfo};
use macstream_proto::input::InputEvent;
use objc2_core_graphics::CGDisplayBounds;
use tracing::{info, warn};

use super::awake::KeepAwake;
use super::capture::{self, Capture};
use super::cursor::CursorMonitor;
use super::display;
use super::encoder::{Encoder, EncoderConfig};
use super::input::Injector;
use super::permissions;
use super::sound::SoundEncoder;
use crate::sizing;

pub struct MacPlatform {
    /// Overrides the bitrate [`sizing::bitrate`] would pick, in bits per second.
    bitrate: Option<u32>,
}

impl MacPlatform {
    pub fn new(bitrate: Option<u32>) -> Self {
        Self { bitrate }
    }
}

struct MacSession {
    info: StreamInfo,
    audio: HostAudio,
    _cursor: Option<CursorMonitor>,
    /// Only ever taken in `drop`; the mutex makes the session shareable without claiming that
    /// SCStream is safe to use from two threads at once.
    capture: Mutex<Option<Capture>>,
    _encoder: Arc<Encoder>,
    injector: Injector,
    _awake: KeepAwake,
}

impl PlatformSession for MacSession {
    fn info(&self) -> StreamInfo {
        self.info
    }

    fn audio(&self) -> HostAudio {
        self.audio
    }

    fn input(&self, event: InputEvent) {
        self.injector.handle(event);
    }

    /// Never called: the session takes no microphone.
    fn microphone(&self, _packet: MicrophonePacket) {}
}

impl Drop for MacSession {
    /// Stops capture before the encoder goes, so no frame arrives at a torn-down encoder, and
    /// lets go of whatever the client still held down.
    fn drop(&mut self) {
        let capture = self.capture.get_mut();
        capture
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        self.injector.handle(InputEvent::ReleaseAll);
    }
}

impl HostPlatform for MacPlatform {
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

        let mut failures = Vec::new();
        let mut chosen = None;
        for &codec in &request.decoders {
            let bitrate = self
                .bitrate
                .unwrap_or_else(|| sizing::bitrate((width, height), fps, codec == Codec::Hevc));
            let config = EncoderConfig {
                codec,
                width,
                height,
                fps,
                bitrate,
            };
            match Encoder::new(&config, sink.clone()) {
                Ok(encoder) => {
                    chosen = Some((codec, encoder));
                    break;
                }
                Err(error) => failures.push(error),
            }
        }
        let Some((codec, encoder)) = chosen else {
            return Err(if failures.is_empty() {
                "the client decodes no video format the host can send".to_owned()
            } else {
                failures.join("; ")
            });
        };
        let encoder = Arc::new(encoder);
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
        // Before capture starts, which needs the display on.
        let awake = KeepAwake::new();
        let capture = capture::start(
            screen.id,
            capture::Format {
                width,
                height,
                fps,
                shows_cursor: monitor.is_none(),
                sound,
            },
            Arc::clone(&encoder),
            sink,
        )?;
        let audio = HostAudio {
            sound: capture.captures_sound(),
            microphone: false,
        };
        Ok(Box::new(MacSession {
            info: StreamInfo {
                codec,
                width,
                height,
                fps,
            },
            audio,
            _cursor: monitor,
            capture: Mutex::new(Some(capture)),
            _encoder: encoder,
            injector: Injector::new(screen.id),
            _awake: awake,
        }))
    }
}
