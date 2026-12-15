use std::sync::{Arc, Mutex};

use macstream_net::FrameSink;
use macstream_net::host::{HostPlatform, PlatformSession, StreamRequest};
use macstream_proto::control::{Codec, StreamInfo};
use macstream_proto::input::InputEvent;
use tracing::info;

use super::capture::{self, Capture};
use super::display;
use super::encoder::{Encoder, EncoderConfig};
use super::input::Injector;
use super::permissions;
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
    /// Only ever taken in `drop`; the mutex makes the session shareable without claiming that
    /// SCStream is safe to use from two threads at once.
    capture: Mutex<Option<Capture>>,
    _encoder: Arc<Encoder>,
    injector: Injector,
}

impl PlatformSession for MacSession {
    fn info(&self) -> StreamInfo {
        self.info
    }

    fn input(&self, event: InputEvent) {
        self.injector.handle(event);
    }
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
        let capture = capture::start(screen.id, width, height, fps, Arc::clone(&encoder), sink)?;
        Ok(Box::new(MacSession {
            info: StreamInfo {
                codec,
                width,
                height,
                fps,
            },
            capture: Mutex::new(Some(capture)),
            _encoder: encoder,
            injector: Injector::new(screen.id),
        }))
    }
}
