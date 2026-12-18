use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use macstream_net::host::{HostPlatform, PlatformSession, StreamRequest};
use macstream_net::{AudioSink, Clipboard, CursorSink, FrameSink, MicrophonePacket, ReceivedFiles};
use macstream_proto::audio::HostAudio;
use macstream_proto::control::{
    DisplayId, MAX_MADE_DISPLAYS, StreamInfo, Target, VideoFormat, VirtualMode,
};
use macstream_proto::input::InputEvent;
use objc2_core_graphics::{CGDirectDisplayID, CGDisplayBounds};
use tracing::{info, warn};

use super::awake::KeepAwake;
use super::capture::{self, Capture};
use super::cursor::CursorMonitor;
use super::display::{self, Display};
use super::encoder::{self, Encoder, EncoderConfig};
use super::input::{self, Injector};
use super::made::{self, MadeDisplay};
use super::microphone::{self, Microphone};
use super::permissions;
use super::sound::SoundTap;
use crate::stream::{self, Settings};

pub struct MacPlatform {
    /// Overrides the bitrate [`crate::sizing::bitrate`] would pick, in bits per second.
    bitrate: Option<u32>,
    formats: Vec<VideoFormat>,
    makes_displays: bool,
}

impl MacPlatform {
    pub fn new(bitrate: Option<u32>) -> Self {
        let formats = encoder::supported_formats();
        info!(formats = %VideoFormat::names(&formats), "hardware encoders");
        let makes_displays = made::available();
        if !makes_displays {
            warn!("this macOS cannot make displays for sessions; they show the Mac's own");
        }
        Self {
            bitrate,
            formats,
            makes_displays,
        }
    }
}

/// The display `target` names. A display the session made in the shape asked for is shown
/// again while it is there; otherwise one is made and kept with the session's others.
fn resolve(
    target: Target,
    made: &mut Vec<MadeDisplay>,
    stream: &Stream,
) -> Result<Display, String> {
    match target {
        Target::Display(DisplayId(id)) => match made.iter().find(|made| made.id == id) {
            // Sized by its shape, which macOS may not report yet.
            Some(made) if !made.is_gone() => Ok(made.display()),
            _ => display::find(Some(DisplayId(id))),
        },
        Target::Virtual(mode) => {
            made.retain(|made| !made.is_gone());
            if let Some(made) = made.iter().find(|made| made.mode == mode) {
                return Ok(made.display());
            }
            if made.len() >= MAX_MADE_DISPLAYS {
                return Err(format!(
                    "the session already has {MAX_MADE_DISPLAYS} made displays, the most it may"
                ));
            }
            let fresh = stream.make(mode, made)?;
            let display = fresh.display();
            made.push(fresh);
            Ok(display)
        }
    }
}

/// What every encoder and capture of one session share, whichever display it shows.
struct Stream {
    request: StreamRequest,
    /// Overrides the bitrate [`crate::sizing::bitrate`] would pick, in bits per second.
    bitrate: Option<u32>,
    shows_cursor: bool,
    sink: FrameSink,
    /// The display the capture shows, as `Running` has it, for a made display's watcher to read
    /// without waiting on the running lock, which a switch holds for seconds.
    shown: Arc<AtomicU32>,
}

/// What the stream shows now and the encoder and capture making it.
struct Running {
    display: Display,
    settings: Settings,
    format: VideoFormat,
    bitrate_divisor: u32,
    encoder: Arc<Encoder>,
    /// Taken while the encoder is swapped, and in `drop`. ScreenCaptureKit's stream is only ever
    /// used under this lock, which makes the session shareable without claiming that SCStream is
    /// safe to use from two threads at once.
    capture: Option<Capture>,
}

impl Stream {
    /// Makes a display of `mode` for the session, in the first slot none of `made` holds.
    fn make(&self, mode: VirtualMode, made: &[MadeDisplay]) -> Result<MadeDisplay, String> {
        let mut slot = 0;
        while made.iter().any(|made| made.slot == slot) {
            slot += 1;
        }
        MadeDisplay::new(mode, &self.request.client, slot, self.when_lost())
    }

    /// What to do when a made display goes without the host asking: end the session if the
    /// capture shows it. One not shown is only made again when asked for.
    fn when_lost(&self) -> impl FnOnce(CGDirectDisplayID) + Send + 'static {
        let (shown, sink) = (Arc::clone(&self.shown), self.sink.clone());
        move |id| {
            if shown.load(Ordering::Acquire) == id {
                sink.display_gone();
            }
        }
    }

    fn settings(&self, display: &Display) -> Settings {
        Settings::new(
            DisplayId(display.id),
            display.pixels,
            display.refresh_hz,
            &self.request,
            self.bitrate,
        )
    }

    fn encoder(
        &self,
        settings: &Settings,
        format: VideoFormat,
        bitrate_divisor: u32,
    ) -> Result<Encoder, String> {
        let config = EncoderConfig {
            format,
            width: settings.width,
            height: settings.height,
            fps: settings.fps,
            bitrate: settings.bitrate(format, bitrate_divisor),
        };
        Encoder::new(&config, self.sink.clone())
    }

    /// Captures `display` in the pixel format `format`'s encoder takes, the only one it is ever
    /// given.
    fn capture(
        &self,
        display: &Display,
        settings: &Settings,
        format: VideoFormat,
        encoder: &Arc<Encoder>,
    ) -> Result<Capture, String> {
        capture::start(
            display.id,
            capture::Format {
                width: settings.width,
                height: settings.height,
                fps: settings.fps,
                pixel_format: encoder::capture_pixel_format(format),
                shows_cursor: self.shows_cursor,
            },
            Arc::clone(encoder),
            self.sink.clone(),
        )
    }

    /// Stops `running`'s capture, finishing its encoder so its frames come first, and captures
    /// `display` into `encoder` instead. When that fails, the capture starts again as it was.
    fn replace(
        &self,
        running: &mut Running,
        display: Display,
        settings: Settings,
        format: VideoFormat,
        bitrate_divisor: u32,
        encoder: Arc<Encoder>,
    ) -> Result<(), String> {
        // Stopping the capture first means no picture reaches the old encoder from here on,
        // and finishing it puts all its frames ahead of the new encoder's.
        running.capture = None;
        running.encoder.finish();
        self.sink.begin_stream(settings.width, settings.height);
        match self.capture(&display, &settings, format, &encoder) {
            Ok(capture) => {
                self.shown.store(display.id, Ordering::Release);
                *running = Running {
                    display,
                    settings,
                    format,
                    bitrate_divisor,
                    encoder,
                    capture: Some(capture),
                };
                Ok(())
            }
            Err(error) => {
                let old = &running.settings;
                self.sink.begin_stream(old.width, old.height);
                match self.capture(&running.display, old, running.format, &running.encoder) {
                    Ok(capture) => {
                        running.capture = Some(capture);
                        Err(error)
                    }
                    Err(again) => {
                        self.sink.capture_stopped();
                        Err(format!(
                            "{error}; restarting the capture as it was failed too: {again}"
                        ))
                    }
                }
            }
        }
    }
}

/// Video pixels per point of `display`, so the pointer is drawn at the video's scale.
fn pointer_scale(display: &Display, settings: &Settings) -> f64 {
    f64::from(settings.width) / CGDisplayBounds(display.id).size.width
}

struct MacSession {
    stream: Stream,
    audio: HostAudio,
    running: Mutex<Running>,
    /// The displays made for the session, which stay until it ends. Locked only while `running`
    /// is.
    made: Mutex<Vec<MadeDisplay>>,
    /// Those made for the request's `make`, in its order.
    made_at_start: Vec<Option<DisplayId>>,
    cursor: Option<CursorMonitor>,
    injector: Injector,
    /// The Mac's sound lives beside the video capture, so restarting that leaves it playing.
    _sound: Option<SoundTap>,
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
        let running = self.running();
        running.settings.info(running.format)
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
        let mut running = self.running();
        let (display, settings) = (running.display, running.settings);
        let encoder = Arc::new(self.stream.encoder(&settings, format, bitrate_divisor)?);
        self.stream.replace(
            &mut running,
            display,
            settings,
            format,
            bitrate_divisor,
            encoder,
        )?;
        Ok(settings.info(format))
    }

    fn show(&self, target: Target) -> Result<StreamInfo, String> {
        let mut running = self.running();
        let mut made = self
            .made
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let display = resolve(target, &mut made, &self.stream)?;
        let (format, divisor) = (running.format, running.bitrate_divisor);
        if display.id == running.display.id {
            return Ok(running.settings.info(format));
        }
        let settings = self.stream.settings(&display);
        let encoder = Arc::new(self.stream.encoder(&settings, format, divisor)?);
        self.stream
            .replace(&mut running, display, settings, format, divisor, encoder)?;
        // Under the lock, so input and the pointer follow the capture in step.
        self.injector.set_display(display.id);
        if let Some(cursor) = &self.cursor {
            cursor.set_scale(pointer_scale(&display, &settings));
        }
        Ok(settings.info(format))
    }

    fn made(&self) -> Vec<Option<DisplayId>> {
        self.made_at_start.clone()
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

    fn clipboard(&self) -> Option<Arc<dyn Clipboard>> {
        macstream_clipboard::system()
    }

    fn lock_screen(&self) -> Result<(), String> {
        input::lock_screen()
    }

    fn makes_displays(&self) -> bool {
        self.makes_displays
    }

    fn received_files(&self) -> Option<ReceivedFiles> {
        macstream_clipboard::received_files()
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
        let mut stream = Stream {
            request: request.clone(),
            bitrate: self.bitrate,
            shows_cursor: false,
            sink,
            shown: Arc::new(AtomicU32::new(0)),
        };
        // One at a time: each is placed right of every display there already.
        let mut made = Vec::new();
        let made_at_start = request
            .make
            .iter()
            .map(|&mode| match stream.make(mode, &made) {
                Ok(display) => {
                    let id = DisplayId(display.id);
                    made.push(display);
                    Some(id)
                }
                Err(error) => {
                    warn!(%mode, %error, "could not make a display for the session");
                    None
                }
            })
            .collect();
        let screen = match (request.show, made.first()) {
            (Some(target), _) => resolve(target, &mut made, &stream)?,
            (None, Some(first)) => first.display(),
            (None, None) => display::find(None)?,
        };
        stream.shown.store(screen.id, Ordering::Release);
        let settings = stream.settings(&screen);
        stream.sink.begin_stream(settings.width, settings.height);

        let monitor = CursorMonitor::start(pointer_scale(&screen, &settings), cursor);
        if monitor.is_none() {
            info!("macOS does not share the pointer's shape, so the video carries the pointer");
        }
        stream.shows_cursor = monitor.is_none();
        let (format, encoder) = stream::first_encoder(&request.formats, |format| {
            stream.encoder(&settings, format, 1).map(Arc::new)
        })?;
        // Before capture starts, which needs the display on.
        let awake = KeepAwake::new();
        let capture = stream.capture(&screen, &settings, format, &encoder)?;
        // Sound that cannot start leaves the screen and input working.
        let sound = request
            .audio
            .sound
            .then(|| SoundTap::start(sound))
            .transpose()
            .unwrap_or_else(|error| {
                warn!(%error, "streaming without sound");
                None
            });
        // Likewise a microphone with nowhere to play.
        let microphone = (request.audio.microphone && microphone::available())
            .then(Microphone::start)
            .transpose()
            .unwrap_or_else(|error| {
                warn!("taking no microphone: {error:#}");
                None
            });
        let audio = HostAudio {
            sound: sound.is_some(),
            microphone: microphone.is_some(),
        };
        Ok(Box::new(MacSession {
            stream,
            running: Mutex::new(Running {
                display: screen,
                settings,
                format,
                bitrate_divisor: 1,
                encoder,
                capture: Some(capture),
            }),
            made: Mutex::new(made),
            made_at_start,
            audio,
            cursor: monitor,
            injector: Injector::new(screen.id),
            _sound: sound,
            microphone,
            _awake: awake,
        }))
    }
}
