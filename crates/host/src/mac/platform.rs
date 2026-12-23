use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use deskstream_net::host::{HostPlatform, PlatformSession, PlatformStream, SessionRequest, View};
use deskstream_net::{
    AudioSink, Clipboard, CursorSink, FrameSink, MicrophonePacket, ReceivedFiles, StreamControl,
};
use deskstream_proto::audio::HostAudio;
use deskstream_proto::control::{
    DisplayId, Fit, MAX_STREAMS, Slot, StreamInfo, Target, VideoFormat,
};
use deskstream_proto::input::InputEvent;
use objc2_core_graphics::CGDisplayBounds;
use tracing::{info, warn};

use super::awake::KeepAwake;
use super::capture::{self, Capture};
use super::cursor::CursorMonitor;
use super::display::{self, Display};
use super::encoder::{self, Encoder, EncoderConfig};
use super::input::{self, Injector};
use super::microphone::{self, Microphone};
use super::permissions;
use super::sound::SoundTap;
use crate::made_displays::{MadeDisplays, SessionDisplays, StreamRequest};
use crate::sizing;
use crate::stream::{self, Settings};

pub struct MacPlatform {
    /// Overrides the bitrate [`crate::sizing::bitrate`] would pick, in bits per second.
    bitrate: Option<u32>,
    formats: Vec<VideoFormat>,
    made: MadeDisplays,
}

impl MacPlatform {
    /// A platform keeping what it saves in `data`, the host's data directory.
    pub fn new(bitrate: Option<u32>, data: &Path) -> Self {
        let formats = encoder::supported_formats();
        info!(formats = %VideoFormat::names(&formats), "hardware encoders");
        let made = MadeDisplays::load(data);
        if !made.available() {
            warn!("this macOS cannot make displays for sessions; they show the Mac's own");
        }
        warm_encoder(&formats);
        Self {
            bitrate,
            formats,
            made,
        }
    }

    pub fn made_displays(&self) -> MadeDisplays {
        self.made.clone()
    }
}

/// The format of the encoder [`warm_encoder`] opens. An HEVC one leaves less for the first H.264
/// encoder to load than the other way round.
const WARM_FORMAT: VideoFormat = VideoFormat::HevcMain;

/// Opens and drops a small encoder on a thread of its own, so the first session does not wait
/// while macOS loads the low-latency encoder. The first one opened in a process took 150 to 200 ms
/// on an M5 Pro, and after this about 4 ms for HEVC and 12 ms for H.264. A session that starts
/// before this is done waits for what is left of the load, not for a second one.
fn warm_encoder(formats: &[VideoFormat]) {
    if !formats.contains(&WARM_FORMAT) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("deskstream-warm-encoder".to_owned())
        .spawn(|| {
            let start = Instant::now();
            match open_warm_encoder() {
                Ok(()) => info!(took = ?start.elapsed(), "the encoder is warm"),
                Err(error) => {
                    warn!(%error, "could not warm the encoder; the first session waits for it");
                }
            }
        });
    if let Err(error) = spawned {
        warn!(%error, "could not start warming the encoder; the first session waits for it");
    }
}

fn open_warm_encoder() -> Result<(), String> {
    let (width, height, fps) = (640, 360, 60);
    let config = EncoderConfig {
        format: WARM_FORMAT,
        width,
        height,
        fps,
        bitrate: sizing::bitrate((width, height), fps, WARM_FORMAT),
    };
    let (sink, _frames) = FrameSink::new(1);
    Encoder::new(&config, sink).map(drop)
}

/// What a session's streams share.
struct Shared {
    /// Overrides the bitrate [`crate::sizing::bitrate`] would pick, in bits per second.
    bitrate: Option<u32>,
    shows_cursor: bool,
    cursor: Option<CursorMonitor>,
    injector: Injector,
    displays: SessionDisplays,
    /// What each stream would capture alone, so that together they share
    /// [`sizing::MAX_PIXEL_RATE`].
    claims: Mutex<[Option<Claim>; MAX_STREAMS]>,
}

/// A stream's share of the session's pixel rate.
struct Claim {
    want: sizing::Want,
    /// Asks for the stream's new frame rate when the share changes it.
    control: StreamControl,
}

impl Shared {
    /// Claims the session's share for stream `slot` with `settings`, refused when it would slow
    /// a stream below [`sizing::MIN_SHARED_FPS`]. Returns `settings` at the share's frame rate
    /// and the claim it replaced.
    fn claim(
        &self,
        slot: Slot,
        settings: Settings,
        sink: &FrameSink,
    ) -> Result<(Settings, Option<Claim>), String> {
        let want = sizing::Want {
            size: (settings.width, settings.height),
            fps: settings.fps,
        };
        let mut claims = self.claims();
        let mut wanted = wants(&claims);
        wanted[usize::from(slot)] = Some(want);
        let share = sizing::check_share(&wanted)?;
        let claim = Claim {
            want,
            control: sink.control(),
        };
        let was = Self::replace(&mut claims, slot, Some(claim));
        let fps = sizing::fitted_fps(settings.fps, share);
        Ok((Settings { fps, ..settings }, was))
    }

    /// Puts back what stream `slot` held before a claim, or None once it ends.
    fn release(&self, slot: Slot, was: Option<Claim>) {
        Self::replace(&mut self.claims(), slot, was);
    }

    /// Sets stream `slot`'s claim and refits the other streams whose frame rate that changes.
    fn replace(
        claims: &mut [Option<Claim>; MAX_STREAMS],
        slot: Slot,
        claim: Option<Claim>,
    ) -> Option<Claim> {
        let before = wants(claims);
        let was = std::mem::replace(&mut claims[usize::from(slot)], claim);
        let after = wants(claims);
        let share = sizing::shared_fps(&after);
        if sizing::shared_fps(&before) != share {
            info!(slot, fps = ?share, "the session's streams share a new frame rate");
        }
        for other in sizing::refitted(&before, &after) {
            if let Some(claim) = &claims[other] {
                claim.control.refit();
            }
        }
        was
    }

    fn claims(&self) -> MutexGuard<'_, [Option<Claim>; MAX_STREAMS]> {
        self.claims
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn wants(claims: &[Option<Claim>; MAX_STREAMS]) -> [Option<sizing::Want>; MAX_STREAMS] {
    claims
        .each_ref()
        .map(|claim| claim.as_ref().map(|claim| claim.want))
}

/// What the stream shows now and the encoder and capture making it.
struct Running {
    display: Display,
    /// What the client asked the stream to be, which a switch of display keeps.
    view: View,
    settings: Settings,
    format: VideoFormat,
    bitrate_divisor: u32,
    encoder: Arc<Encoder>,
    /// Taken while the encoder is swapped, and in `drop`. ScreenCaptureKit's stream is only ever
    /// used under this lock, which makes the stream shareable without claiming that SCStream is
    /// safe to use from two threads at once. None while paused.
    capture: Option<Capture>,
    paused: bool,
}

struct MacStream {
    slot: Slot,
    sink: FrameSink,
    shared: Arc<Shared>,
    /// The display the capture shows, as `Running` has it, for the made displays to read
    /// without waiting on the running lock, which a switch holds for seconds.
    shown: Arc<AtomicU32>,
    running: Mutex<Running>,
}

/// How a stream is made, apart from what it is running.
struct Maker<'a> {
    view: &'a View,
    sink: &'a FrameSink,
    shared: &'a Shared,
}

impl Maker<'_> {
    fn settings(&self, display: &Display) -> Settings {
        Settings::new(
            DisplayId(display.id),
            display.pixels,
            display.refresh_hz,
            self.view,
            self.shared.bitrate,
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
                refresh_hz: display.refresh_hz,
                pixel_format: encoder::capture_pixel_format(format),
                shows_cursor: self.shared.shows_cursor,
            },
            Arc::clone(encoder),
            self.sink.clone(),
        )
    }
}

impl MacStream {
    fn maker<'a>(&'a self, view: &'a View) -> Maker<'a> {
        Maker {
            view,
            sink: &self.sink,
            shared: &self.shared,
        }
    }

    fn running(&self) -> MutexGuard<'_, Running> {
        self.running
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Stops `running`'s capture, finishing its encoder so its frames come first, and captures
    /// `display` into `encoder` instead, once it resumes if it is paused. When that fails, the
    /// capture starts again as it was.
    fn replace(
        &self,
        running: &mut Running,
        display: Display,
        settings: Settings,
        format: VideoFormat,
        bitrate_divisor: u32,
        encoder: Arc<Encoder>,
    ) -> Result<(), String> {
        let (view, paused) = (running.view, running.paused);
        let maker = self.maker(&view);
        let capture = |display: &Display, settings: &Settings, format, encoder: &Arc<Encoder>| {
            (!paused)
                .then(|| maker.capture(display, settings, format, encoder))
                .transpose()
        };
        // Stopping the capture first means no picture reaches the old encoder from here on,
        // and finishing it puts all its frames ahead of the new encoder's.
        running.capture = None;
        running.encoder.finish();
        self.sink.begin_stream(settings.width, settings.height);
        match capture(&display, &settings, format, &encoder) {
            Ok(capture) => {
                self.shown.store(display.id, Ordering::Release);
                *running = Running {
                    display,
                    view,
                    settings,
                    format,
                    bitrate_divisor,
                    encoder,
                    capture,
                    paused,
                };
                Ok(())
            }
            Err(error) => {
                let old = &running.settings;
                self.sink.begin_stream(old.width, old.height);
                match capture(&running.display, old, running.format, &running.encoder) {
                    Ok(capture) => {
                        running.capture = capture;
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

    /// Moves `running` to `fps` in the encoder and capture it has, which leaves no gap in the
    /// picture. On an error it carries on as it was, unless the capture kept part of the change.
    fn change_rate(&self, running: &mut Running, fps: u32) -> Result<(), String> {
        let was = running.settings;
        let settings = Settings { fps, ..was };
        let bitrate =
            |settings: &Settings| settings.bitrate(running.format, running.bitrate_divisor);
        running.encoder.change_rate(fps, bitrate(&settings))?;
        // A paused stream has no capture, and resumes at the rate in its settings.
        if let Some(capture) = &mut running.capture
            && let Err(error) = capture.change_rate(fps)
        {
            if let Err(error) = running.encoder.change_rate(was.fps, bitrate(&was)) {
                warn!(slot = self.slot, %error, "the encoder did not go back to its old rate");
            }
            return Err(format!("the capture refused {fps} fps: {error}"));
        }
        running.settings = settings;
        Ok(())
    }

    /// Input and, for stream 0, the pointer's scale follow the display shown.
    fn follow(&self, display: &Display, settings: &Settings) {
        self.shared
            .injector
            .set_display(self.slot, Some(display.id));
        if self.slot == 0
            && let Some(cursor) = &self.shared.cursor
        {
            cursor.set_scale(pointer_scale(display, settings));
        }
    }
}

/// Video pixels per point of `display`, so the pointer is drawn at the video's scale.
fn pointer_scale(display: &Display, settings: &Settings) -> f64 {
    f64::from(settings.width) / CGDisplayBounds(display.id).size.width
}

impl PlatformStream for MacStream {
    fn info(&self) -> StreamInfo {
        let running = self.running();
        running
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
        let display = running.display;
        let view = View {
            fit,
            ..running.view
        };
        // Claimed again, since a new fit changes what the stream wants and the session's share
        // may have changed since it started.
        let wanted = self.maker(&view).settings(&display);
        let (settings, was) = self.shared.claim(self.slot, wanted, &self.sink)?;
        // A share that changed and changed back asks for a restart that changes nothing.
        if (settings, format, bitrate_divisor, view)
            == (
                running.settings,
                running.format,
                running.bitrate_divisor,
                running.view,
            )
        {
            return Ok(settings.info(format, bitrate_divisor));
        }
        // A new divisor needs a new encoder: it is there for a smaller keyframe. So does another
        // fit, whose limit on a frame's bytes holds from the start of a stream.
        let only_rate = (settings, format, bitrate_divisor, fit)
            == (
                Settings {
                    fps: settings.fps,
                    ..running.settings
                },
                running.format,
                running.bitrate_divisor,
                Fit {
                    max_fps: fit.max_fps,
                    ..running.view.fit
                },
            );
        if only_rate {
            match self.change_rate(&mut running, settings.fps) {
                Ok(()) => {
                    running.view = view;
                    return Ok(settings.info(format, bitrate_divisor));
                }
                Err(reason) => {
                    info!(slot = self.slot, fps = settings.fps, %reason, "restarting the stream for its new frame rate");
                }
            }
        }
        let replaced = self
            .maker(&view)
            .encoder(&settings, format, bitrate_divisor)
            .map(Arc::new)
            .and_then(|encoder| {
                self.replace(
                    &mut running,
                    display,
                    settings,
                    format,
                    bitrate_divisor,
                    encoder,
                )
            });
        if let Err(error) = replaced {
            self.shared.release(self.slot, was);
            return Err(error);
        }
        running.view = view;
        // The pointer's scale follows the new size.
        self.follow(&display, &settings);
        Ok(settings.info(format, bitrate_divisor))
    }

    fn show(&self, target: Target) -> Result<StreamInfo, String> {
        let mut running = self.running();
        let display = self.shared.displays.resolve(target)?;
        let (format, divisor) = (running.format, running.bitrate_divisor);
        let left = running.display.id;
        if display.id == left {
            return Ok(running.settings.info(format, divisor));
        }
        let view = running.view;
        let wanted = self.maker(&view).settings(&display);
        let (settings, was) = self.shared.claim(self.slot, wanted, &self.sink)?;
        let replaced = self
            .maker(&view)
            .encoder(&settings, format, divisor)
            .map(Arc::new)
            .and_then(|encoder| {
                self.replace(&mut running, display, settings, format, divisor, encoder)
            });
        if let Err(error) = replaced {
            self.shared.release(self.slot, was);
            return Err(error);
        }
        // Under the lock, so input and the pointer follow the capture in step.
        self.follow(&display, &settings);
        drop(running);
        self.shared.displays.left(left);
        Ok(settings.info(format, divisor))
    }

    /// Keeps the stream's share of the session's pixel rate while paused. Giving it up would
    /// restart the other streams each time a window is hidden or shown, and could leave no room
    /// to resume.
    fn set_paused(&self, paused: bool) {
        let mut running = self.running();
        running.paused = paused;
        if paused {
            running.capture = None;
            running.encoder.finish();
            return;
        }
        // A new capture starts with the whole picture, where one kept running would have
        // nothing to make the keyframe of until the screen changes.
        let view = running.view;
        match self.maker(&view).capture(
            &running.display,
            &running.settings,
            running.format,
            &running.encoder,
        ) {
            Ok(capture) => running.capture = Some(capture),
            Err(error) => {
                warn!(slot = self.slot, display = running.display.id, %error, "could not resume the capture");
                capture::report_stopped(running.display.id, &self.sink);
            }
        }
    }
}

impl Drop for MacStream {
    /// Stops capture before the encoder goes, so no frame arrives at a torn-down encoder.
    fn drop(&mut self) {
        let running = self
            .running
            .get_mut()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        running.capture.take();
        let shown = running.display.id;
        self.shared.injector.set_display(self.slot, None);
        self.shared.release(self.slot, None);
        self.shared.displays.unwatch(self.slot, shown);
    }
}

struct MacSession {
    shared: Arc<Shared>,
    /// The formats both sides support, in the client's order.
    formats: Vec<VideoFormat>,
    audio: HostAudio,
    /// The made displays for the request's `make`, in its order.
    made_at_start: Vec<Option<DisplayId>>,
    /// The Mac's sound lives beside the video captures, so restarting one leaves it playing.
    _sound: Option<SoundTap>,
    microphone: Option<Microphone>,
    _awake: KeepAwake,
}

impl PlatformSession for MacSession {
    fn audio(&self) -> HostAudio {
        self.audio
    }

    fn input(&self, slot: Slot, event: InputEvent) {
        self.shared.injector.handle(slot, event);
    }

    fn microphone(&self, packet: MicrophonePacket) {
        if let Some(microphone) = &self.microphone {
            microphone.push(packet);
        }
    }

    fn made(&self) -> Vec<Option<DisplayId>> {
        self.made_at_start.clone()
    }

    fn yours(&self, id: DisplayId) -> bool {
        self.shared.displays.yours(id.0)
    }

    fn remove(&self, id: DisplayId) -> Result<(), String> {
        self.shared.displays.remove(id.0)
    }

    fn open(
        &self,
        slot: Slot,
        view: &View,
        sink: FrameSink,
    ) -> Result<Box<dyn PlatformStream>, String> {
        let maker = Maker {
            view,
            sink: &sink,
            shared: &self.shared,
        };
        let screen = match view.target {
            Some(target) => self.shared.displays.resolve(target)?,
            None => display::find(None)?,
        };
        let (settings, _) = self.shared.claim(slot, maker.settings(&screen), &sink)?;
        let started = (|| {
            sink.begin_stream(settings.width, settings.height);
            let (format, encoder) = stream::first_encoder(&self.formats, |format| {
                maker.encoder(&settings, format, 1).map(Arc::new)
            })?;
            let capture = maker.capture(&screen, &settings, format, &encoder)?;
            Ok::<_, String>((format, encoder, capture))
        })();
        let (format, encoder, capture) = match started {
            Ok(started) => started,
            Err(error) => {
                self.shared.release(slot, None);
                return Err(error);
            }
        };
        let shown = Arc::new(AtomicU32::new(screen.id));
        let control = sink.control();
        self.shared
            .displays
            .watch(slot, Arc::clone(&shown), move |request| match request {
                StreamRequest::ShowMain => control.show_main(),
                StreamRequest::DisplayGone(id) => control.display_gone(id),
            });
        let stream = MacStream {
            slot,
            sink,
            shared: Arc::clone(&self.shared),
            shown,
            running: Mutex::new(Running {
                display: screen,
                view: *view,
                settings,
                format,
                bitrate_divisor: 1,
                encoder,
                capture: Some(capture),
                paused: false,
            }),
        };
        stream.follow(&screen, &settings);
        Ok(Box::new(stream))
    }
}

impl Drop for MacSession {
    /// Lets go of whatever the client still held down.
    fn drop(&mut self) {
        self.shared.injector.handle(0, InputEvent::ReleaseAll);
    }
}

impl HostPlatform for MacPlatform {
    fn formats(&self) -> Vec<VideoFormat> {
        self.formats.clone()
    }

    fn clipboard(&self) -> Option<Arc<dyn Clipboard>> {
        deskstream_clipboard::system()
    }

    fn lock_screen(&self) -> Result<(), String> {
        input::lock_screen()
    }

    fn makes_displays(&self) -> bool {
        self.made.available()
    }

    fn received_files(&self) -> Option<ReceivedFiles> {
        deskstream_clipboard::received_files()
    }

    fn start_session(
        &self,
        request: &SessionRequest,
        cursor: CursorSink,
        sound: AudioSink,
    ) -> Result<Box<dyn PlatformSession>, String> {
        if !permissions::screen_recording_allowed() {
            return Err(
                "Screen Recording is not allowed for DeskStream Host on the Mac".to_owned(),
            );
        }
        if !permissions::accessibility_allowed(false) {
            return Err(
                "Accessibility is not allowed for DeskStream Host on the Mac, so it cannot use the keyboard and mouse"
                    .to_owned(),
            );
        }
        // Before any display is made, so one going unasked reaches the streams showing it.
        let displays = self.made.begin(request.client.clone());
        let made_at_start = displays.start(&request.make);
        // At stream 0's scale, which it sets as it opens.
        let monitor = CursorMonitor::start(1.0, cursor);
        if monitor.is_none() {
            info!("macOS does not share the pointer's shape, so the video carries the pointer");
        }
        // Before any capture starts, which needs the display on.
        let awake = KeepAwake::new();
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
            shared: Arc::new(Shared {
                bitrate: self.bitrate,
                shows_cursor: monitor.is_none(),
                cursor: monitor,
                injector: Injector::default(),
                displays,
                claims: Mutex::new([const { None }; MAX_STREAMS]),
            }),
            formats: request.formats.clone(),
            audio,
            made_at_start,
            _sound: sound,
            microphone,
            _awake: awake,
        }))
    }
}
