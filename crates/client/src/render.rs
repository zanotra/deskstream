//! Decode every reference frame and present the newest picture the display can take.
//! Keep decoding while a synced presentation waits for the display, and hand the newest picture
//! over just before the refresh, so waiting builds no queue and shows nothing old. The platform's
//! [`Pipeline`] decodes and draws. This thread also times each frame, updates overlays and tells
//! the sound how late the picture is. While nobody can see the window it presents nothing, and
//! soon asks the host to pause the stream.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use deskstream_net::client::{ClientSession, ClientStream};
use deskstream_net::{Frames, SessionClock, ShareStatus, VideoFrame};
use deskstream_proto::control::{Codec, Display, StreamInfo};
use tokio::sync::{Notify, watch};
use tracing::{debug, warn};

use crate::menu::{self, Menu};
use crate::overlay::{self, Painter};
use crate::session::{Choice, Screen, Videos};
use crate::settings::{self, Mode};
use crate::sharing;
use crate::sound::Sound;
use crate::stats::{MicrophoneState, Shown, SoundState, Startup, Stats, Summary, Warning};
use crate::windows::Windows;

/// How often the overlay's numbers change, slow enough to read.
const OVERLAY_REFRESH: Duration = Duration::from_millis(500);
/// How long a notice, such as the clipboard starting to be shared, stays on screen.
const NOTICE_TIME: Duration = Duration::from_secs(3);

/// How long a window stays hidden before its stream pauses, so one hidden and shown again right
/// away, as while switching windows, goes on without a new capture and keyframe.
const PAUSE_AFTER: Duration = Duration::from_secs(1);

/// A platform's decoder and screen, made and used on the render thread.
pub trait Pipeline {
    type Picture;

    /// Arm a fresh signal for subsequent presentations. Old callbacks keep their old
    /// signal so a late report cannot release a more recent drawable.
    /// Layers with native queue limits need no separate signal.
    fn arm_display_release(&mut self) -> Option<Arc<Notify>> {
        None
    }
    /// Whether the next picture must wait for the signal of the one just presented. Not when that
    /// went for a refresh of its own: `hold_until` then keeps them a refresh apart.
    fn waits_for_release(&self) -> bool {
        true
    }
    /// When a picture ready now should be presented to just make the display's next refresh, or
    /// None for at once, as without VSync or while the refreshes are unknown.
    fn hold_until(&self) -> Option<Instant> {
        None
    }
    /// The codec the decoder takes now.
    fn codec(&self) -> Codec;
    /// Replaces the decoder with one for `codec`, after the host changed streams.
    fn restart(&mut self, codec: Codec) -> Result<()>;
    /// Decodes one access unit and returns the newest picture it gave, if any.
    fn decode(&mut self, data: &[u8], keyframe: bool) -> Result<Option<Self::Picture>>;
    /// Forgets what the decoder holds, after a failure, until the next keyframe.
    fn flush(&mut self);
    /// The picture's visible size.
    fn size(picture: &Self::Picture) -> (u32, u32);
    /// Draws `picture` letterboxed in a window of `window` pixels with `overlay` on top and shows
    /// it. Returns the time within draw+present spent in nextDrawable (Mac) or Present
    /// (Windows), or None when nothing was shown.
    fn present(
        &mut self,
        window: (u32, u32),
        picture: Option<&Self::Picture>,
        overlays: &[&overlay::Image],
    ) -> Result<Option<Duration>>;
    /// Notes the frame just presented, to learn when the screen shows it.
    fn presented(&mut self, shown: Shown);
    /// Gives `stats` the screen times of frames that reached the screen since the last call.
    fn collect(&mut self, clock: &SessionClock, stats: &mut Stats);
    /// The display's refresh rate, once measured.
    fn refresh_hz(&self) -> Option<f64>;
}

/// The session's sound and microphone, as the render thread sees them.
#[derive(Default)]
pub struct Audio {
    pub sound: Option<Sound>,
    #[cfg(windows)]
    pub microphone: Option<crate::win::Microphone>,
}

impl Audio {
    fn sound(&self) -> SoundState {
        self.sound.as_ref().map_or(SoundState::Off, Sound::state)
    }

    fn microphone(&self) -> MicrophoneState {
        #[cfg(windows)]
        if let Some(microphone) = &self.microphone {
            return microphone.state();
        }
        MicrophoneState::Off
    }
}

#[derive(Default)]
struct Sizes {
    window: (u32, u32),
    /// The window's pixels per Windows DIP or Mac point.
    scale: f32,
    video: (u32, u32),
    quit: bool,
}

/// What the window thread and the render thread share: the window's size, the video's size for
/// mapping the pointer, the session menu, and a wake-up for anything but a new frame.
pub struct Shared {
    sizes: Mutex<Sizes>,
    stats_visible: AtomicBool,
    fullscreen: AtomicBool,
    /// Nobody can see any of the window.
    hidden: AtomicBool,
    /// What each video mode in the menu asks for, on the monitor the window is on.
    videos: Mutex<Videos>,
    menu: Mutex<Menu>,
    menu_dirty: AtomicBool,
    menu_status: Box<dyn Fn(&Shared) -> menu::Status + Send + Sync>,
    /// A notice from the window, waiting for the render thread.
    notice: Mutex<Option<String>>,
    pub wake: Notify,
}

/// Sample geometry and menu content together so a DPI change cannot split a frame.
struct Snapshot {
    window: (u32, u32),
    scale: f32,
    menu: MenuUpdate,
    opacity: f32,
    fading: Option<Instant>,
}

enum MenuUpdate {
    Unchanged,
    Changed(Option<menu::View>),
}

impl Shared {
    pub(crate) fn new(
        video_size: (u32, u32),
        menu: Menu,
        videos: Videos,
        menu_status: impl Fn(&Shared) -> menu::Status + Send + Sync + 'static,
    ) -> Self {
        Self {
            sizes: Mutex::new(Sizes {
                video: video_size,
                scale: 1.0,
                ..Sizes::default()
            }),
            stats_visible: AtomicBool::new(false),
            fullscreen: AtomicBool::new(false),
            hidden: AtomicBool::new(false),
            videos: Mutex::new(videos),
            menu: Mutex::new(menu),
            menu_dirty: AtomicBool::new(true),
            menu_status: Box::new(menu_status),
            notice: Mutex::new(None),
            wake: Notify::new(),
        }
    }

    /// Keep input current even if a display changed since the last frame.
    pub fn with_menu<R>(&self, change: impl FnOnce(&mut Menu) -> R) -> R {
        let mut menu = self.menu();
        let before = menu.seen();
        let open = menu.is_open();
        self.refresh_menu(&mut menu);
        let result = change(&mut menu);
        if !open {
            self.refresh_menu(&mut menu);
        }
        menu.refade(Instant::now());
        let changed = menu.seen() != before;
        if changed {
            self.menu_dirty.store(true, Ordering::Relaxed);
            drop(menu);
            self.wake.notify_one();
        }
        result
    }

    fn menu(&self) -> std::sync::MutexGuard<'_, Menu> {
        self.menu.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn refresh_menu(&self, menu: &mut Menu) {
        if menu.is_open() {
            menu.set_status((self.menu_status)(self));
        }
    }

    fn snapshot(&self, refresh: bool) -> Snapshot {
        let mut menu = self.menu();
        // The menu lock protects both the view and its dirty flag.
        let update = if self.menu_dirty.load(Ordering::Relaxed) || (refresh && menu.is_open()) {
            self.menu_dirty.store(false, Ordering::Relaxed);
            self.refresh_menu(&mut menu);
            MenuUpdate::Changed(menu.view())
        } else {
            MenuUpdate::Unchanged
        };
        let now = Instant::now();
        let sizes = self.sizes();
        Snapshot {
            window: sizes.window,
            scale: sizes.scale,
            menu: update,
            opacity: menu.opacity(now),
            fading: menu.fading_until(now),
        }
    }

    /// A point in the window's pixels, in units.
    pub fn units(&self, (x, y): (i32, i32)) -> menu::Point {
        let scale = self.sizes().scale;
        menu::Point {
            x: x as f32 / scale,
            y: y as f32 / scale,
        }
    }

    pub fn set_fullscreen(&self, fullscreen: bool) {
        self.fullscreen.store(fullscreen, Ordering::Release);
        self.wake.notify_one();
    }

    /// Says whether any of the window can be seen, as when it is minimized or covered.
    pub fn set_hidden(&self, hidden: bool) {
        if self.hidden.swap(hidden, Ordering::AcqRel) != hidden {
            self.wake.notify_one();
        }
    }

    fn hidden(&self) -> bool {
        self.hidden.load(Ordering::Acquire)
    }

    /// What to ask the host for to stream in `mode`; None when the session has no choice of
    /// video.
    pub fn ask_video(&self, mode: Mode) -> Option<Choice> {
        self.videos().ask(mode)
    }

    /// Follows the window to `screen`, or to its new mode. What to ask the host for there, or
    /// None when the stream was asked for so already.
    pub fn follow(&self, screen: Screen) -> anyhow::Result<Option<Choice>> {
        let asked = self.videos().follow(screen);
        // An open menu may offer other modes there.
        self.wake.notify_one();
        asked
    }

    /// The monitor the window is on.
    pub fn screen(&self) -> Screen {
        self.videos().screen()
    }

    fn videos(&self) -> std::sync::MutexGuard<'_, Videos> {
        // Plain data, still whole after a panic elsewhere.
        self.videos.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn toggle_stats(&self) {
        self.stats_visible.fetch_xor(true, Ordering::AcqRel);
        self.wake.notify_one();
    }

    fn stats_visible(&self) -> bool {
        self.stats_visible.load(Ordering::Acquire)
    }

    fn sizes(&self) -> std::sync::MutexGuard<'_, Sizes> {
        // Plain sizes stay usable after a panic elsewhere.
        self.sizes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The window's drawable size, in pixels, and its pixels per Windows DIP or Mac point.
    pub fn set_window(&self, size: (u32, u32), scale: f32) {
        let mut menu = self.menu();
        let mut sizes = self.sizes();
        sizes.window = size;
        sizes.scale = scale;
        self.menu_dirty.store(true, Ordering::Relaxed);
        menu.resize((size.0 as f32 / scale, size.1 as f32 / scale));
        drop(sizes);
        drop(menu);
        self.wake.notify_one();
    }

    pub fn window_size(&self) -> (u32, u32) {
        self.sizes().window
    }

    pub fn video_size(&self) -> (u32, u32) {
        self.sizes().video
    }

    pub fn quit(&self) {
        self.sizes().quit = true;
        self.wake.notify_one();
    }

    /// Shows `text` over the picture for a while.
    pub fn tell(&self, text: String) {
        *self.notice.lock().unwrap_or_else(PoisonError::into_inner) = Some(text);
        self.wake.notify_one();
    }

    fn take_notice(&self) -> Option<String> {
        self.notice
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }
}

/// Every window observes the same session, including which displays are in use.
pub struct Session {
    host_name: String,
    clock: Arc<SessionClock>,
    video_bytes: Arc<AtomicU64>,
    displays: watch::Receiver<Vec<Display>>,
    pub(crate) audio: Audio,
    sharing: watch::Receiver<ShareStatus>,
    overlay: settings::Overlay,
    windows: Option<Arc<Windows>>,
    new_display: bool,
}

/// Each renderer owns one stream and requests keyframes only for that stream.
pub struct Feed<F = Frames> {
    pub session: Arc<Session>,
    frames: F,
    request_keyframe: Box<dyn Fn() + Send>,
    /// Asks the host to pause the stream or to go on.
    pause: Box<dyn Fn(bool) + Send>,
    stream: watch::Receiver<StreamInfo>,
    startup: Startup,
    refused: watch::Receiver<Option<String>>,
    /// Only stream 0 moves when its display goes away. Other streams close.
    moved: Option<watch::Receiver<Option<String>>>,
}

impl Feed {
    pub fn primary(
        client: &ClientSession,
        frames: Frames,
        startup: Startup,
        audio: Audio,
        overlay: settings::Overlay,
        windows: Option<Arc<Windows>>,
    ) -> Self {
        let (input, pausing) = (client.input.clone(), client.input.clone());
        Self {
            session: Arc::new(Session {
                host_name: client.host_name.clone(),
                clock: Arc::clone(&client.clock),
                video_bytes: Arc::clone(&client.video_bytes),
                displays: client.displays.clone(),
                audio,
                sharing: client.sharing.watch(),
                overlay,
                new_display: windows.is_some() && client.makes_displays,
                windows,
            }),
            frames,
            request_keyframe: Box::new(move || input.request_keyframe()),
            pause: Box::new(move |paused| pausing.pause(paused)),
            stream: client.stream.clone(),
            startup,
            refused: client.refused.clone(),
            moved: Some(client.moved.clone()),
        }
    }

    pub fn secondary(session: Arc<Session>, stream: &ClientStream, frames: Frames) -> Self {
        let (input, pausing) = (stream.input.clone(), stream.input.clone());
        Self {
            session,
            frames,
            request_keyframe: Box::new(move || input.request_keyframe()),
            pause: Box::new(move |paused| pausing.pause(paused)),
            stream: stream.info.clone(),
            startup: Startup::new(Instant::now()),
            refused: stream.refused.clone(),
            moved: None,
        }
    }
}

impl<F> Feed<F> {
    pub fn shared(&self, menu: Menu, videos: Videos) -> Shared {
        let session = Arc::clone(&self.session);
        let stream = self.stream.clone();
        let info = *stream.borrow();
        Shared::new((info.width, info.height), menu, videos, move |shared| {
            let info = *stream.borrow();
            session.menu_status(info, shared)
        })
    }
}

/// Starts the render thread, which makes its pipeline with `make` and ends with the session's
/// timing summary. `resized` runs when the video changes size, since the host's pointer is drawn
/// at the video's scale, and `failed` hears why, when rendering fails.
pub fn spawn<P: Pipeline>(
    make: impl FnOnce(Codec) -> Result<P> + Send + 'static,
    runtime: tokio::runtime::Handle,
    feed: Feed,
    shared: Arc<Shared>,
    resized: impl Fn() + Send + 'static,
    failed: impl FnOnce(String) + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<Summary>> {
    std::thread::Builder::new()
        .name("deskstream-render".into())
        .spawn(move || {
            crate::raise_thread_priority();
            let clock = Arc::clone(&feed.session.clock);
            let video_bytes = Arc::clone(&feed.session.video_bytes);
            let mut stats = Stats::new(feed.startup);
            let codec = feed.stream.borrow().format.codec();
            let rendered = make(codec).and_then(|pipeline| {
                stats.startup.renderer_ms = stats.startup.at(Instant::now());
                render(pipeline, &runtime, feed, &shared, &resized, &mut stats)
            });
            if let Err(error) = rendered {
                failed(format!("{error:#}"));
            }
            stats.summary(
                clock.now_us(),
                video_bytes.load(Ordering::Relaxed),
                clock.round_trip_us(),
            )
        })
}

/// The display may stop reporting presentations, for example when hidden.
/// Bound the wait from submission, even if new frames keep arriving.
async fn released(pending: &Option<(Arc<Notify>, Instant)>) -> bool {
    let Some((signal, deadline)) = pending else {
        return std::future::pending().await;
    };
    tokio::time::timeout_at((*deadline).into(), signal.notified())
        .await
        .is_ok()
}

/// When the stream pauses and goes on, from whether the window can be seen.
#[derive(Default)]
struct Pause {
    hidden_since: Option<Instant>,
    paused: bool,
}

impl Pause {
    /// What to ask the host for now, if anything: true to pause.
    fn follow(&mut self, hidden: bool, now: Instant) -> Option<bool> {
        if !hidden {
            self.hidden_since = None;
            return std::mem::take(&mut self.paused).then_some(false);
        }
        let since = *self.hidden_since.get_or_insert(now);
        if self.paused || now < since + PAUSE_AFTER {
            return None;
        }
        self.paused = true;
        Some(true)
    }

    /// Waits until [`Pause::follow`] would pause a window that stays hidden.
    async fn due(&self) {
        match self.hidden_since.filter(|_| !self.paused) {
            Some(since) => tokio::time::sleep_until((since + PAUSE_AFTER).into()).await,
            None => std::future::pending().await,
        }
    }
}

enum Wake {
    Released(bool),
    /// Time to present the picture held for the next refresh.
    Due,
    Frame(Option<VideoFrame>),
    Poke,
    Fade,
    /// A notice to show.
    Notice(String),
    /// Time to bring the overlay's numbers up to date, or to look for trouble.
    Refresh,
}

/// The next change `receiver` sees, or never when there is nothing to follow.
async fn changed<T>(receiver: &mut Option<watch::Receiver<T>>) {
    let Some(active) = receiver else {
        return std::future::pending().await;
    };
    // A closed watch would otherwise win every select while video is idle.
    if active.changed().await.is_err() {
        *receiver = None;
    }
}

/// The next text `receiver` holds once it changes, or None when it changes to none or closes,
/// which also drops it. Read as it wakes: waiting marks the value seen, so a later look cannot
/// tell it is new.
async fn next_notice(receiver: &mut Option<watch::Receiver<Option<String>>>) -> Option<String> {
    changed(receiver).await;
    receiver.as_ref()?.borrow().clone()
}

/// Source of decoded-ready frames for the render loop, abstracted so unit tests can drive
/// [`render`] deterministically without a QUIC connection.
trait FrameStream {
    async fn recv(&mut self) -> Option<VideoFrame>;
    fn newer_waiting(&self) -> bool;
}

impl FrameStream for Frames {
    async fn recv(&mut self) -> Option<VideoFrame> {
        Frames::recv(self).await
    }

    fn newer_waiting(&self) -> bool {
        Frames::newer_waiting(self)
    }
}

fn render<P: Pipeline, F: FrameStream>(
    mut pipeline: P,
    runtime: &tokio::runtime::Handle,
    feed: Feed<F>,
    shared: &Shared,
    resized: &dyn Fn(),
    stats: &mut Stats,
) -> Result<()> {
    let Feed {
        session,
        mut frames,
        request_keyframe,
        pause: ask_pause,
        stream,
        refused,
        mut moved,
        ..
    } = feed;
    // A closed notice channel must not change which window owns session duties.
    let primary = moved.is_some();
    let Session {
        host_name,
        clock,
        video_bytes,
        displays,
        audio,
        overlay: shown,
        ..
    } = &*session;
    let mut display_changes = Some(displays.clone());
    let mut stream_changes = Some(stream.clone());
    let mut sharing = Some(session.sharing.clone());
    let mut refused = Some(refused);
    let mut painter = Painter::new();
    let mut content = overlay::Content::default();
    // The overlay drawn from `content`, and the window size and scale it was drawn for; None
    // after the content changed.
    let mut image: Option<overlay::Image> = None;
    let mut painted_for = None;
    let mut menu_painted = MenuPainted::default();
    let mut menu_refresh_us = 0;
    // When the button's fade under way ends.
    let mut fading: Option<Instant> = None;
    let mut overlay_written = None;
    let mut was_visible = false;
    // Whether the last picture presented carried the overlay.
    let mut overlay_drawn = false;
    let mut warning = Warning::default();
    let mut last: Option<P::Picture> = None;
    let mut waiting_for_keyframe = true;
    let mut presented = 0u64;
    let mut timed = None;
    let mut pending = None;
    let mut deferred = false;
    // When what waits for the display's next refresh is presented.
    let mut hold: Option<Instant> = None;
    let mut pause = Pause::default();
    let mut release = pipeline.arm_display_release();
    let mut synced_us = 0;
    // Counted from zero, so a copy found too large as the session started gets its notice too.
    let mut share_status = ShareStatus {
        too_large: 0,
        ..*session.sharing.borrow()
    };
    // A notice and when it goes, on the session clock.
    let mut notice: Option<(String, u64)> = None;
    loop {
        if shared.sizes().quit {
            break;
        }
        let wake = runtime.block_on(async {
            // Prioritize ready video frames ahead of menu fades and overlay refreshes so a new
            // frame never waits behind a stale redraw; quit and overlay state are still checked
            // on every iteration.
            tokio::select! {
                biased;
                frame = frames.recv() => Wake::Frame(frame),
                reported = released(&pending), if deferred => Wake::Released(reported),
                () = tokio::time::sleep_until(hold.unwrap_or_else(Instant::now).into()), if hold.is_some() => Wake::Due,
                () = shared.wake.notified() => Wake::Poke,
                () = pause.due() => Wake::Poke,
                () = changed(&mut sharing) => Wake::Poke,
                // A still desktop can change displays without sending a video frame.
                () = changed(&mut display_changes), if menu_painted.open() => Wake::Poke,
                () = changed(&mut stream_changes), if menu_painted.open() => Wake::Poke,
                reason = next_notice(&mut refused) => reason.map_or(Wake::Poke, |reason| {
                    Wake::Notice(format!("{host_name} could not switch: {reason}"))
                }),
                gone = next_notice(&mut moved) => gone.map_or(Wake::Poke, |gone| {
                    let shown = crate::displays::label(&displays.borrow(), stream.borrow().display)
                        .unwrap_or_else(|| "its main display".to_owned());
                    Wake::Notice(format!("{gone} went away; {host_name} now shows {shown}"))
                }),
                // Check recent losses once the picture stops, then sleep until new activity.
                () = tokio::time::sleep(OVERLAY_REFRESH), if was_visible || warning.showing() || (shown.warnings && stats.has_recent_arrivals(clock.now_us())) => {
                    Wake::Refresh
                }
                // Each step of the button's fade.
                () = tokio::time::sleep(FADE_STEP), if fading.is_some() => Wake::Fade,
            }
        });
        if shared.sizes().quit {
            break;
        }
        // Before drawing, so going on waits for nothing.
        let hidden = shared.hidden();
        if let Some(paused) = pause.follow(hidden, Instant::now()) {
            debug!(paused, "the window was hidden or shown");
            ask_pause(paused);
        }
        let refresh = matches!(wake, Wake::Refresh);
        let poke = matches!(wake, Wake::Poke);
        let mut told = None;
        match wake {
            Wake::Frame(None) => break,
            Wake::Released(reported) => {
                pending = None;
                deferred = false;
                if !reported {
                    debug!("display feedback timed out, rearming for the next drawable");
                    release = pipeline.arm_display_release();
                }
            }
            Wake::Due | Wake::Poke | Wake::Refresh | Wake::Fade => {}
            Wake::Notice(text) => told = Some(text),
            Wake::Frame(Some(frame)) => {
                let decode_start_us = clock.now_us();
                if stats.startup.first_frame_ms.is_none() {
                    let waited = Duration::from_micros(
                        decode_start_us.saturating_sub(frame.timing.received_us),
                    );
                    stats.startup.first_frame_ms = stats.startup.at(Instant::now() - waited);
                }
                stats.dropped_behind(frame.dropped_behind);
                stats.arrived(
                    frame.number,
                    frame.keyframe,
                    &frame.timing,
                    decode_start_us,
                    video_bytes.load(Ordering::Relaxed),
                );
                if frame.codec != pipeline.codec() {
                    pipeline.restart(frame.codec)?;
                    waiting_for_keyframe = true;
                }
                if waiting_for_keyframe && !frame.keyframe {
                    debug!(number = frame.number, "not shown: waiting for a keyframe");
                    stats.not_shown();
                    continue;
                }
                let newest = match pipeline.decode(&frame.data, frame.keyframe) {
                    Ok(newest) => newest,
                    Err(error) => {
                        warn!("{error:#}; waiting for a keyframe");
                        pipeline.flush();
                        request_keyframe();
                        waiting_for_keyframe = true;
                        stats.not_shown();
                        continue;
                    }
                };
                waiting_for_keyframe = false;
                // Catching up, after a stall or while the renderer started: decode every frame
                // but show only the newest.
                if frames.newer_waiting() {
                    debug!(number = frame.number, "not shown: a newer frame waits");
                    stats.not_shown();
                    continue;
                }
                let Some(picture) = newest else {
                    debug!(
                        number = frame.number,
                        "not shown: the decoder gave no picture"
                    );
                    stats.not_shown();
                    continue;
                };
                let size = P::size(&picture);
                if std::mem::replace(&mut shared.sizes().video, size) != size {
                    resized();
                }
                if timed.is_some() {
                    // A newer picture superseded this one while waiting for refresh.
                    stats.display_skipped();
                }
                last = Some(picture);
                timed = Some(Shown {
                    timing: frame.timing,
                    sent_us: clock.from_host(frame.timing.sent_us),
                    decode_start_us,
                    decoded_us: clock.now_us(),
                    drawn_from_us: 0,
                    presented_us: 0,
                });
            }
        }
        let now = clock.now_us();
        if let Some(sharing) = &mut sharing {
            let status = *sharing.borrow_and_update();
            if primary && let Some(text) = sharing::notice(&share_status, &status, host_name) {
                notice = Some((text, now + NOTICE_TIME.as_micros() as u64));
                overlay_written = None;
            }
            share_status = status;
        }
        if let Some(text) = told.or_else(|| shared.take_notice()) {
            notice = Some((text, now + NOTICE_TIME.as_micros() as u64));
            overlay_written = None;
        }
        if notice.as_ref().is_some_and(|(_, until)| now >= *until) {
            notice = None;
            overlay_written = None;
        }
        let stats_shown = shared.stats_visible();
        let shows = stats_shown || notice.is_some();
        if shows != was_visible {
            was_visible = shows;
            overlay_written = None;
        }
        let stale = overlay_written
            .is_none_or(|written: u64| now >= written + OVERLAY_REFRESH.as_micros() as u64);
        let mut collected = false;
        if stale && (was_visible || shown.warnings) {
            // Refresh display and GPU timings only before an overlay or warning update needs them;
            // on all other frames, poll after present so stats queries stay off the critical path.
            pipeline.collect(clock, stats);
            collected = true;
            let info = *stream.borrow();
            let round_trip_us = clock.round_trip_us();
            let trouble = shown
                .warnings
                .then(|| stats.trouble(now, round_trip_us, info.fps))
                .flatten();
            let warned = warning.update(now, trouble);
            let said = overlay::Content {
                warning: warned.map(str::to_owned),
                stats: stats_shown.then(|| {
                    overlay_stats(
                        stats.reading(now),
                        round_trip_us,
                        &info,
                        &displays.borrow(),
                        audio,
                        (&share_status, host_name),
                        shown.detail,
                    )
                }),
                notice: notice.as_ref().map(|(text, _)| text.clone()),
            };
            if said != content {
                content = said;
                painted_for = None;
            }
            overlay_written = Some(now);
        }
        let snapshot = shared.snapshot(poke || now >= menu_refresh_us);
        let (window, scale) = (snapshot.window, snapshot.scale);
        if painted_for != Some((window, scale.to_bits())) {
            image = painter.paint(&content, shown.corner, window, scale);
            painted_for = Some((window, scale.to_bits()));
        }
        let visible = image.is_some() && (was_visible || warning.showing());
        let menu_before = menu_painted.shown();
        fading = snapshot.fading;
        if let MenuUpdate::Changed(view) = snapshot.menu {
            menu_refresh_us = now + OVERLAY_REFRESH.as_micros() as u64;
            menu_painted.paint(view, &mut painter, scale);
        }
        menu_painted.opacity(snapshot.opacity);
        let menu_changed = menu_painted.shown() != menu_before;
        if refresh && !visible && !overlay_drawn && !menu_changed {
            if !collected {
                pipeline.collect(clock, stats);
            }
            // Nothing to draw over a picture that has not changed.
            continue;
        }
        if hidden {
            // Presenting would only wait for a drawable a hidden Mac window never gets. Being
            // shown again wakes this thread to present the last picture.
            if timed.take().is_some() {
                stats.display_skipped();
            }
            hold = None;
            continue;
        }
        overlay_drawn = visible;
        // Wait only when there is work to present. Continue decoding every reference
        // frame, replacing the pending picture and its timing together.
        if pending.is_some() {
            deferred = true;
            continue;
        }
        match hold {
            Some(at) if Instant::now() < at => continue,
            // Not held again, however late the timer was, or it could wait forever.
            Some(_) => hold = None,
            None => {
                hold = pipeline.hold_until();
                if hold.is_some() {
                    continue;
                }
            }
        }
        let timed = timed.take();
        let overlays: &[&overlay::Image] = match (
            image.as_ref().filter(|_| visible),
            menu_painted.image.as_ref(),
        ) {
            (Some(a), Some(b)) => &[a, b],
            (Some(a), None) | (None, Some(a)) => &[a],
            _ => &[],
        };
        let drawn_from_us = clock.now_us();
        if let Some(call) = pipeline.present(window, last.as_ref(), overlays)? {
            if let Some(released) = release.as_ref().filter(|_| pipeline.waits_for_release()) {
                pending = Some((
                    Arc::clone(released),
                    Instant::now() + Duration::from_millis(100),
                ));
            }
            presented += 1;
            if presented == 1 {
                stats.startup.first_picture_ms = stats.startup.at(Instant::now());
                debug!("first picture presented");
            }
            if let Some(mut shown) = timed {
                shown.drawn_from_us = drawn_from_us;
                shown.presented_us = clock.now_us();
                stats.shown(&shown, call);
                pipeline.presented(shown);
                // A picture standing still keeps the last delay rather than none, which would
                // move the sound for nothing.
                if primary
                    && let Some(sound) = &audio.sound
                    && shown.presented_us >= synced_us + OVERLAY_REFRESH.as_micros() as u64
                    && let Some(total_us) = stats.recent_total_us(shown.presented_us)
                {
                    sound.sync_to(total_us);
                    synced_us = shown.presented_us;
                }
            }
        } else if timed.is_some() {
            debug!("not shown: the window has no area");
            stats.display_skipped();
        }
        if !collected {
            pipeline.collect(clock, stats);
        }
    }
    stats.display_hz = pipeline.refresh_hz();
    debug!(presented, "render thread finished");
    Ok(())
}

/// How often the button's fade is drawn: about each refresh of a 60 Hz display.
const FADE_STEP: Duration = Duration::from_millis(16);

/// The menu as last painted, to paint it again only when it changes.
#[derive(Default)]
struct MenuPainted {
    view: Option<overlay::MenuView>,
    scale: f32,
    image: Option<overlay::Image>,
}

impl MenuPainted {
    fn open(&self) -> bool {
        self.view.as_ref().is_some_and(|view| view.looks.open)
    }

    fn paint(&mut self, view: Option<overlay::MenuView>, painter: &mut Painter, scale: f32) {
        if self.view != view || self.scale != scale {
            self.image = view
                .as_ref()
                .and_then(|view| painter.paint_menu(view, scale));
            self.view = view;
            self.scale = scale;
        }
    }

    fn opacity(&mut self, opacity: f32) {
        if let Some(image) = &mut self.image {
            image.opacity = opacity;
        }
    }

    /// What the window shows of the menu: the drawing and its opacity, to tell a change.
    fn shown(&self) -> Option<(u64, u32)> {
        self.image
            .as_ref()
            .map(|image| (image.version, image.opacity.to_bits()))
    }
}

impl Session {
    fn menu_status(&self, info: StreamInfo, shared: &Shared) -> menu::Status {
        use menu::Toggle;
        let displays = self.displays.borrow();
        let audio = &self.audio;
        let mut toggles = vec![
            (
                Toggle::Fullscreen,
                shared.fullscreen.load(Ordering::Acquire),
            ),
            (Toggle::Stats, shared.stats_visible()),
        ];
        match audio.sound() {
            SoundState::Off => {}
            sound => toggles.push((Toggle::Sound, !matches!(sound, SoundState::Muted))),
        }
        match audio.microphone() {
            MicrophoneState::Off => {}
            microphone => toggles.push((
                Toggle::Microphone,
                !matches!(microphone, MicrophoneState::Muted),
            )),
        }
        toggles.push((Toggle::Clipboard, self.sharing.borrow().mine.clipboard));
        // One display and none to make leave nothing to choose.
        let choose = displays.len() > 1 || self.new_display;
        menu::Status {
            host: self.host_name.clone(),
            stream: format!(
                "{} \u{b7} {}\u{d7}{} \u{b7} {} fps",
                info.format.name(),
                info.width,
                info.height,
                info.fps
            ),
            displays: if choose {
                displays
                    .iter()
                    .map(|display| (display.id, display.name.clone()))
                    .collect()
            } else {
                Vec::new()
            },
            shown: Some(info.display),
            open_new: if let Some(windows) = &self.windows
                && windows.room()
            {
                let shown = windows.shown();
                displays
                    .iter()
                    .map(|display| display.id)
                    .filter(|id| !shown.contains(id))
                    .collect()
            } else {
                Vec::new()
            },
            removable: if self.windows.is_some() {
                displays
                    .iter()
                    .filter(|display| display.yours)
                    .map(|display| display.id)
                    .collect()
            } else {
                Vec::new()
            },
            new_display: self.new_display,
            video: {
                let videos = shared.videos();
                videos.offers_choice().then(|| videos.in_use(&info))
            },
            toggles,
        }
    }
}

/// The overlay's stats: the last second's `reading`, the stream and the display it shows, sound,
/// the microphone and the clipboard shared with the host.
fn overlay_stats(
    reading: crate::stats::Reading,
    round_trip_us: Option<u64>,
    info: &StreamInfo,
    displays: &[Display],
    audio: &Audio,
    (status, host): (&ShareStatus, &str),
    detail: settings::Detail,
) -> overlay::Stats {
    let display = displays
        .iter()
        .position(|listed| listed.id == info.display)
        .map(|at| (displays[at].name.clone(), at + 1, displays.len()));
    overlay::Stats {
        detail,
        display,
        format: info.format.name(),
        size: (info.width, info.height),
        reading,
        round_trip_ms: round_trip_us.map(|us| us as f64 / 1000.0),
        sound: audio.sound(),
        microphone: audio.microphone(),
        clipboard: Some((status.shared().clipboard, sharing::line(status, host))),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use deskstream_net::FrameTiming;
    use deskstream_proto::control::{DisplayId, VideoFormat};
    use tokio::sync::mpsc;

    use super::*;
    use crate::decoding::Decoding;

    struct TestFrames(mpsc::Receiver<VideoFrame>);

    impl FrameStream for TestFrames {
        async fn recv(&mut self) -> Option<VideoFrame> {
            self.0.recv().await
        }

        fn newer_waiting(&self) -> bool {
            !self.0.is_empty()
        }
    }

    struct RecordingPipeline {
        codec: Codec,
        events: Arc<Mutex<Vec<&'static str>>>,
        second: Option<(mpsc::Sender<VideoFrame>, Arc<Shared>)>,
        release: Option<Arc<Notify>>,
        /// How long each picture is held for the refresh.
        hold: Option<Duration>,
    }

    impl Pipeline for RecordingPipeline {
        type Picture = u64;

        fn arm_display_release(&mut self) -> Option<Arc<Notify>> {
            self.release.clone()
        }

        fn hold_until(&self) -> Option<Instant> {
            self.hold.map(|hold| Instant::now() + hold)
        }

        fn codec(&self) -> Codec {
            self.codec
        }

        fn restart(&mut self, codec: Codec) -> Result<()> {
            self.codec = codec;
            Ok(())
        }

        fn decode(&mut self, data: &[u8], _keyframe: bool) -> Result<Option<Self::Picture>> {
            self.events.lock().unwrap().push("decode");
            anyhow::ensure!(!data.is_empty(), "empty test frame");
            Ok(Some(u64::from(data[0])))
        }

        fn flush(&mut self) {
            self.events.lock().unwrap().push("flush");
        }

        fn size(_picture: &Self::Picture) -> (u32, u32) {
            (1920, 1080)
        }

        fn present(
            &mut self,
            _window: (u32, u32),
            picture: Option<&Self::Picture>,
            _overlays: &[&overlay::Image],
        ) -> Result<Option<Duration>> {
            let Some(picture) = picture else {
                return Ok(None);
            };
            let event = if *picture == 2 {
                "present newest"
            } else {
                "present"
            };
            self.events.lock().unwrap().push(event);
            Ok(Some(Duration::from_micros(500)))
        }

        fn presented(&mut self, _shown: Shown) {
            self.events.lock().unwrap().push("presented");
            if let Some((tx, shared)) = self.second.take() {
                tx.try_send(video_frame(1, false)).unwrap();
                shared.wake.notify_one();
            }
        }

        fn collect(&mut self, _clock: &SessionClock, _stats: &mut Stats) {
            self.events.lock().unwrap().push("collect");
        }

        fn refresh_hz(&self) -> Option<f64> {
            Some(120.0)
        }
    }

    fn test_setup<F>(warnings: bool, frames: F) -> (Arc<Shared>, Feed<F>) {
        let decoding = Decoding {
            gpu: "test".into(),
            screen: (1920, 1080),
            formats: vec![(VideoFormat::HevcMain, None)],
        };
        let view = crate::View {
            settings: crate::settings::Settings::default()
                .for_device(deskstream_net::identity::Fingerprint([1; 32])),
            close_after: None,
            end_with_stdin: false,
            max_frame_bytes: None,
            show: None,
            remember_windows: false,
        };
        let videos = Videos::new(
            decoding,
            &view,
            Screen {
                width: 1920,
                height: 1080,
                refresh: 120,
            },
        );
        let info = StreamInfo {
            format: VideoFormat::HevcMain,
            width: 1920,
            height: 1080,
            fps: 60,
            display: DisplayId(1),
            bitrate: 20_000_000,
        };
        let (_, stream) = watch::channel(info);
        let (_, displays) = watch::channel(Vec::new());
        let (_, refused) = watch::channel(None);
        let mut overlay = view.settings.overlay;
        overlay.warnings = warnings;
        let feed = Feed {
            session: Arc::new(Session {
                host_name: "Mac".into(),
                clock: Arc::new(SessionClock::new()),
                video_bytes: Arc::new(AtomicU64::new(0)),
                displays,
                audio: Audio::default(),
                sharing: watch::channel(ShareStatus::default()).1,
                overlay,
                windows: None,
                new_display: false,
            }),
            frames,
            request_keyframe: Box::new(|| {}),
            pause: Box::new(|_| {}),
            stream,
            startup: Startup::new(Instant::now()),
            refused,
            moved: None,
        };
        let shared = Arc::new(feed.shared(Menu::new(None, true, true), videos));
        shared.set_window((1920, 1080), 1.0);
        (shared, feed)
    }

    fn video_frame(number: u64, keyframe: bool) -> VideoFrame {
        VideoFrame {
            number,
            codec: Codec::Hevc,
            keyframe,
            data: vec![1, 2, 3, 4],
            timing: FrameTiming::default(),
            dropped_behind: 0,
        }
    }

    #[test]
    fn menu_bitmaps_change_only_with_the_view_or_scale() {
        let mut painter = Painter::new();
        let mut painted = MenuPainted::default();
        let (_, rx) = mpsc::channel(1);
        let (shared, _feed) = test_setup(false, TestFrames(rx));
        shared.with_menu(Menu::toggle);
        let mut draw = |opacity, scale| {
            let MenuUpdate::Changed(view) = shared.snapshot(true).menu else {
                panic!("an open menu should refresh")
            };
            painted.paint(view, &mut painter, scale);
            painted.opacity(opacity);
            painted.shown().unwrap()
        };
        let (version, _) = draw(1.0, 1.0);
        assert!(matches!(shared.snapshot(false).menu, MenuUpdate::Unchanged));
        assert_eq!(draw(0.5, 1.0), (version, 0.5f32.to_bits()));
        shared.toggle_stats();
        let (updated, _) = draw(1.0, 1.0);
        assert_ne!(updated, version);
        assert_ne!(draw(1.0, 2.0).0, updated);
    }

    #[tokio::test]
    async fn a_refusal_reaches_the_notice() {
        let (refusals, receiver) = watch::channel(None);
        let mut refused = Some(receiver);
        refusals.send_replace(Some("the display went away".to_owned()));
        let reason = tokio::time::timeout(Duration::from_secs(1), next_notice(&mut refused))
            .await
            .expect("the loop wakes for it");
        assert_eq!(reason.as_deref(), Some("the display went away"));
    }

    #[test]
    fn normal_frame_presents_before_collecting_stats_and_wins_over_pending_poke() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (tx, rx) = mpsc::channel(4);
        let (shared, feed) = test_setup(true, TestFrames(rx));
        // Frame 0 runs the initial overlay/warnings check (`stale == true`), then Frame 1 runs
        // inside the 500 ms refresh window (`stale == false`), where `collect` must be deferred
        // until after `present`.
        tx.try_send(video_frame(0, true)).unwrap();
        // Also queue a wake before the loop starts: with `biased;`, the video frames always win
        // without triggering a separate stale re-present first.
        shared.wake.notify_one();

        // Use a pipeline that sends Frame 1 right after Frame 0 is presented, together with a
        // wake notification, to test steady-state frame priority over a pending poke.
        let events = Arc::new(Mutex::new(Vec::new()));
        let pipeline = RecordingPipeline {
            codec: Codec::Hevc,
            events: Arc::clone(&events),
            release: None,
            hold: None,
            second: Some((tx, Arc::clone(&shared))),
        };
        let mut stats = Stats::new(feed.startup);
        render(
            pipeline,
            runtime.handle(),
            feed,
            &shared,
            &|| {},
            &mut stats,
        )
        .unwrap();

        let call = stats.summary(1_000_000, 0, None).present_call.unwrap();
        assert_eq!(call.samples, 2);
        assert!((call.p50_ms - 0.5).abs() < 0.01);
        assert_eq!(
            *events.lock().unwrap(),
            [
                // Frame 0: initial warnings check refreshes stats before present (no duplicate after).
                "decode",
                "collect",
                "present",
                "presented",
                // Frame 1: steady state beats the concurrent wake and defers collect after present.
                "decode",
                "present",
                "presented",
                "collect",
            ]
        );
    }

    #[test]
    fn sync_decodes_while_waiting_then_presents_only_the_latest_picture() {
        // Frame 1 arrives before the display releases frame 0. Frame 2 replaces it
        // before the release, then the desktop goes still.
        struct Arrivals {
            number: u64,
            release: Arc<Notify>,
            events: Arc<Mutex<Vec<&'static str>>>,
        }

        impl FrameStream for Arrivals {
            async fn recv(&mut self) -> Option<VideoFrame> {
                if self.number < 3 {
                    let number = self.number;
                    self.number += 1;
                    let mut frame = video_frame(number, number == 0);
                    frame.data[0] = number as u8;
                    return Some(frame);
                }
                if self.number > 3 {
                    return None;
                }
                self.number += 1;
                self.events.lock().unwrap().push("released");
                self.release.notify_one();
                // Cancelled when the release wakes the renderer. Only then end the stream.
                tokio::time::sleep(Duration::from_secs(1)).await;
                panic!("last picture was stranded on a still desktop")
            }
            fn newer_waiting(&self) -> bool {
                false
            }
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let release = Arc::new(Notify::new());
        let events = Arc::new(Mutex::new(Vec::new()));
        let frames = Arrivals {
            number: 0,
            release: release.clone(),
            events: events.clone(),
        };
        let (shared, feed) = test_setup(false, frames);
        let pipeline = RecordingPipeline {
            codec: Codec::Hevc,
            events: events.clone(),
            release: Some(release),
            hold: None,
            second: None,
        };
        let mut stats = Stats::new(feed.startup);
        render(
            pipeline,
            runtime.handle(),
            feed,
            &shared,
            &|| {},
            &mut stats,
        )
        .unwrap();
        let mut events = events.lock().unwrap();
        events.retain(|e| matches!(*e, "decode" | "present" | "present newest" | "released"));
        assert_eq!(
            *events,
            [
                "decode",
                "present",
                "decode",
                "decode",
                "released",
                "present newest"
            ]
        );
        let summary = stats.summary(1_000_000, 0, None);
        assert_eq!(summary.frames_shown, 2);
        assert_eq!(summary.dropped_by_client, 1);
    }

    #[test]
    fn a_picture_held_for_the_refresh_gives_way_to_a_newer_one() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (tx, rx) = mpsc::channel(4);
        let (shared, feed) = test_setup(false, TestFrames(rx));
        let events = Arc::new(Mutex::new(Vec::new()));
        let pipeline = RecordingPipeline {
            codec: Codec::Hevc,
            events: Arc::clone(&events),
            release: None,
            hold: Some(Duration::from_millis(200)),
            second: None,
        };
        let sending = std::thread::spawn(move || {
            for number in 0..3 {
                let mut frame = video_frame(number, number == 0);
                frame.data[0] = number as u8;
                tx.blocking_send(frame).unwrap();
                std::thread::sleep(Duration::from_millis(10));
            }
            // The desktop goes still: only the timer presents the last picture.
            std::thread::sleep(Duration::from_millis(400));
        });
        let mut stats = Stats::new(feed.startup);
        render(
            pipeline,
            runtime.handle(),
            feed,
            &shared,
            &|| {},
            &mut stats,
        )
        .unwrap();
        sending.join().unwrap();
        let mut events = events.lock().unwrap();
        events.retain(|event| matches!(*event, "decode" | "present" | "present newest"));
        // The session's channels closing may redraw the last picture.
        events.dedup_by(|a, b| a == b && *a == "present newest");
        assert_eq!(*events, ["decode", "decode", "decode", "present newest"]);
        let summary = stats.summary(1_000_000, 0, None);
        assert_eq!(summary.frames_shown, 1);
        assert_eq!(summary.dropped_by_client, 2);
        let waited = &summary.stages[crate::stats::Stage::Refresh as usize];
        assert!(waited.p50_ms > 100.0, "the wait is told apart from drawing");
    }

    #[test]
    fn decoder_failure_requests_a_keyframe_from_its_feed() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (tx, rx) = mpsc::channel(2);
        let (shared, mut feed) = test_setup(false, TestFrames(rx));
        let mut broken = video_frame(0, true);
        broken.data.clear();
        tx.try_send(broken).unwrap();
        tx.try_send(video_frame(1, false)).unwrap();
        drop(tx);

        let events = Arc::new(Mutex::new(Vec::new()));
        let pipeline = RecordingPipeline {
            codec: Codec::Hevc,
            events: Arc::clone(&events),
            release: None,
            hold: None,
            second: None,
        };
        let requests = Arc::clone(&events);
        feed.request_keyframe = Box::new(move || requests.lock().unwrap().push("request"));
        let mut stats = Stats::new(feed.startup);
        render(
            pipeline,
            runtime.handle(),
            feed,
            &shared,
            &|| {},
            &mut stats,
        )
        .unwrap();
        assert_eq!(*events.lock().unwrap(), ["decode", "flush", "request"]);
    }

    #[test]
    fn a_hidden_window_pauses_after_a_while_and_goes_on_at_once() {
        let mut pause = Pause::default();
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        assert_eq!(pause.follow(false, at(0)), None);
        // Shown again before the pause, nothing reaches the host.
        assert_eq!(pause.follow(true, at(100)), None);
        assert_eq!(pause.follow(true, at(1_099)), None);
        assert_eq!(pause.follow(false, at(1_100)), None);
        assert_eq!(pause.follow(true, at(1_200)), None);
        assert_eq!(pause.follow(true, at(2_199)), None);
        assert_eq!(pause.follow(true, at(2_200)), Some(true));
        assert_eq!(pause.follow(true, at(9_000)), None);
        assert_eq!(pause.follow(false, at(9_001)), Some(false));
        assert_eq!(pause.follow(false, at(9_002)), None);
    }

    #[test]
    fn a_hidden_window_presents_nothing_until_it_is_shown_again() {
        let (tx, rx) = mpsc::channel(4);
        let (shared, mut feed) = test_setup(false, TestFrames(rx));
        let events = Arc::new(Mutex::new(Vec::new()));
        let pipeline = RecordingPipeline {
            codec: Codec::Hevc,
            events: Arc::clone(&events),
            release: None,
            hold: None,
            second: None,
        };
        let asked = Arc::clone(&events);
        feed.pause = Box::new(move |paused| {
            let event = if paused { "pause" } else { "resume" };
            asked.lock().unwrap().push(event);
        });
        let rendering = {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                // As the client's: a runtime without workers runs no timers for its handle.
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(1)
                    .enable_all()
                    .build()
                    .unwrap();
                let mut stats = Stats::new(feed.startup);
                render(
                    pipeline,
                    runtime.handle(),
                    feed,
                    &shared,
                    &|| {},
                    &mut stats,
                )
                .unwrap();
                stats.summary(1_000_000, 0, None)
            })
        };
        // What happened since the last look, once that includes all of `wanted`. One picture is
        // presented again for each thing that wakes the loop, such as the session's channels closing.
        let until = |wanted: &[&str]| {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let mut events = events.lock().unwrap();
                events.retain(|event| !matches!(*event, "collect" | "presented"));
                events.dedup();
                if wanted.iter().all(|event| events.contains(event)) {
                    return std::mem::take(&mut *events);
                }
                assert!(
                    Instant::now() < deadline,
                    "not all of {wanted:?} in {events:?}"
                );
                drop(events);
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        tx.blocking_send(video_frame(0, true)).unwrap();
        assert_eq!(until(&["present"]), ["decode", "present"]);
        shared.set_hidden(true);
        // Frames still on their way keep the decoder in step.
        tx.blocking_send(video_frame(1, false)).unwrap();
        let hidden = until(&["decode", "pause"]);
        // The first picture may be presented once more just before the window is hidden.
        assert!(
            !hidden[1..].contains(&"present"),
            "it presents none of them: {hidden:?}"
        );
        shared.set_hidden(false);
        assert_eq!(
            until(&["present"]),
            ["resume", "present"],
            "the last picture shows without waiting for the host"
        );
        drop(tx);
        let summary = rendering.join().unwrap();
        assert_eq!(summary.frames_shown, 1);
        assert_eq!(summary.dropped_by_client, 1);
    }

    #[test]
    fn quit_exits_promptly_even_when_frames_are_queued() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (tx, rx) = mpsc::channel(4);
        let (shared, feed) = test_setup(false, TestFrames(rx));
        tx.try_send(video_frame(0, true)).unwrap();
        tx.try_send(video_frame(1, false)).unwrap();
        shared.quit();

        let events = Arc::new(Mutex::new(Vec::new()));
        let pipeline = RecordingPipeline {
            codec: Codec::Hevc,
            events: Arc::clone(&events),
            release: None,
            hold: None,
            second: None,
        };
        let mut stats = Stats::new(feed.startup);
        render(
            pipeline,
            runtime.handle(),
            feed,
            &shared,
            &|| {},
            &mut stats,
        )
        .unwrap();

        assert!(events.lock().unwrap().is_empty());
    }
}
