//! The decode and present thread, the same on every platform: takes frames from the session as
//! they arrive, decodes each and presents it at once, so the only queue is the session's own few
//! frames. It also times each frame, keeps the stats overlay and any warning current and tells the
//! sound how late the picture is. The platform's [`Pipeline`] does the decoding and drawing.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::Result;
use deskstream_net::client::InputSender;
use deskstream_net::{Frames, SessionClock, ShareStatus, VideoFrame};
use deskstream_proto::control::{Codec, Display, StreamInfo};
use tokio::sync::{Notify, watch};
use tracing::{debug, warn};

use crate::menu::{self, Menu};
use crate::overlay::{self, Painter};
use crate::session::{Choice, Videos};
use crate::settings::{self, Mode};
use crate::sharing;
use crate::sound::Sound;
use crate::stats::{MicrophoneState, Shown, SoundState, Startup, Stats, Summary, Warning};
use crate::windows::Windows;

/// How often the overlay's numbers change, slow enough to read.
const OVERLAY_REFRESH: Duration = Duration::from_millis(500);
/// How long a notice, such as the clipboard starting to be shared, stays on screen.
const NOTICE_TIME: Duration = Duration::from_secs(3);

/// A platform's decoder and screen, made and used on the render thread.
pub trait Pipeline {
    type Picture;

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
    /// it; says whether anything was shown.
    fn present(
        &mut self,
        window: (u32, u32),
        picture: Option<&Self::Picture>,
        overlays: &[&overlay::Image],
    ) -> Result<bool>;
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
    /// Only stream 0 keeps the session's sound in step with its picture.
    pub syncs: bool,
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
    /// What each video mode in the menu asks for.
    videos: Videos,
    menu: Mutex<Menu>,
    /// A notice from the window, waiting for the render thread.
    notice: Mutex<Option<String>>,
    pub wake: Notify,
}

impl Shared {
    pub fn new(video_size: (u32, u32), menu: Menu, videos: Videos) -> Self {
        Self {
            sizes: Mutex::new(Sizes {
                video: video_size,
                scale: 1.0,
                ..Sizes::default()
            }),
            stats_visible: AtomicBool::new(false),
            fullscreen: AtomicBool::new(false),
            videos,
            menu: Mutex::new(menu),
            notice: Mutex::new(None),
            wake: Notify::new(),
        }
    }

    /// Runs `change` on the menu with the window's size in units, then fades the button to
    /// suit, and wakes the render thread when what the menu shows changed.
    pub fn with_menu<R>(&self, change: impl FnOnce(&mut Menu, (f32, f32)) -> R) -> R {
        let window = self.window_units();
        let mut menu = self.menu();
        let before = menu.seen(window);
        let result = change(&mut menu, window);
        menu.refade(window, Instant::now());
        let changed = menu.seen(window) != before;
        drop(menu);
        if changed {
            self.wake.notify_one();
        }
        result
    }

    fn menu(&self) -> std::sync::MutexGuard<'_, Menu> {
        self.menu
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The window's size in units: Windows DIPs or Mac points.
    fn window_units(&self) -> (f32, f32) {
        let sizes = self.sizes();
        (
            sizes.window.0 as f32 / sizes.scale,
            sizes.window.1 as f32 / sizes.scale,
        )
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

    /// What to ask the host for to stream in `mode`; None when the session has no choice of
    /// video.
    pub fn ask_video(&self, mode: Mode) -> Option<Choice> {
        self.videos.ask(mode)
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
        let mut sizes = self.sizes();
        sizes.window = size;
        sizes.scale = scale;
        drop(sizes);
        self.wake.notify_one();
    }

    pub fn window_size(&self) -> (u32, u32) {
        self.sizes().window
    }

    fn scale(&self) -> f32 {
        self.sizes().scale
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

/// What the render thread needs from the session.
pub struct Feed {
    /// The host's name, for notices about it.
    pub host_name: String,
    pub frames: Frames,
    pub input: InputSender,
    pub clock: Arc<SessionClock>,
    pub video_bytes: Arc<AtomicU64>,
    /// The stream the host sends now, which it can change mid-session.
    pub stream: watch::Receiver<StreamInfo>,
    /// The host's displays, to name the one shown.
    pub displays: watch::Receiver<Vec<Display>>,
    /// The connect steps so far, which this thread completes.
    pub startup: Startup,
    pub audio: Audio,
    /// What the session shares, for the overlay and notices, or None when this platform shares
    /// no clipboard.
    pub sharing: Option<watch::Receiver<ShareStatus>>,
    /// Whether this window tells when what the session shares changes. One window tells it for
    /// the session.
    pub tells_sharing: bool,
    /// What the overlay shows, and whether warnings show without it.
    pub overlay: settings::Overlay,
    /// A notice to show as the session starts.
    pub notice: Option<String>,
    /// The displays the session menu offers.
    pub offers: menu::Offers,
    /// Why the host last could not switch the display or the video.
    pub refused: watch::Receiver<Option<String>>,
    /// The display that went away when the host last moved the stream to its main display.
    pub moved: watch::Receiver<Option<String>>,
    /// What the session's windows show, for the menu to offer the displays they do not.
    pub windows: Arc<Windows>,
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
            let clock = Arc::clone(&feed.clock);
            let video_bytes = Arc::clone(&feed.video_bytes);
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

enum Wake {
    Frame(Option<VideoFrame>),
    Poke,
    /// A notice to show.
    Notice(String),
    /// Time to bring the overlay's numbers up to date, or to look for trouble.
    Refresh,
}

/// The next change `receiver` sees, or never when there is nothing to follow.
async fn changed<T>(
    receiver: &mut Option<watch::Receiver<T>>,
) -> Result<(), watch::error::RecvError> {
    match receiver {
        Some(receiver) => receiver.changed().await,
        None => std::future::pending().await,
    }
}

/// The next text `receiver` holds once it changes, or None when it changes to none or closes,
/// which also drops it. Read as it wakes: waiting marks the value seen, so a later look cannot
/// tell it is new.
async fn next_notice(receiver: &mut Option<watch::Receiver<Option<String>>>) -> Option<String> {
    if changed(receiver).await.is_err() {
        *receiver = None;
        return None;
    }
    receiver.as_ref()?.borrow().clone()
}

/// Source of decoded-ready frames for the render loop, abstracted so unit tests can drive
/// [`render_with`] deterministically without a QUIC connection.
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

fn render<P: Pipeline>(
    pipeline: P,
    runtime: &tokio::runtime::Handle,
    feed: Feed,
    shared: &Shared,
    resized: &dyn Fn(),
    stats: &mut Stats,
) -> Result<()> {
    let frames = feed.frames;
    let input = feed.input;
    let feed = RenderFeed {
        host_name: feed.host_name,
        request_keyframe: Box::new(move || input.request_keyframe()),
        clock: feed.clock,
        video_bytes: feed.video_bytes,
        stream: feed.stream,
        displays: feed.displays,
        audio: feed.audio,
        sharing: feed.sharing,
        tells_sharing: feed.tells_sharing,
        overlay: feed.overlay,
        notice: feed.notice,
        offers: feed.offers,
        refused: feed.refused,
        moved: feed.moved,
        windows: feed.windows,
    };
    render_with(pipeline, runtime, frames, feed, shared, resized, stats)
}

struct RenderFeed {
    host_name: String,
    request_keyframe: Box<dyn Fn()>,
    clock: Arc<SessionClock>,
    video_bytes: Arc<AtomicU64>,
    stream: watch::Receiver<StreamInfo>,
    displays: watch::Receiver<Vec<Display>>,
    audio: Audio,
    sharing: Option<watch::Receiver<ShareStatus>>,
    tells_sharing: bool,
    overlay: settings::Overlay,
    notice: Option<String>,
    offers: menu::Offers,
    refused: watch::Receiver<Option<String>>,
    moved: watch::Receiver<Option<String>>,
    windows: Arc<Windows>,
}

fn render_with<P: Pipeline, F: FrameStream>(
    mut pipeline: P,
    runtime: &tokio::runtime::Handle,
    mut frames: F,
    feed: RenderFeed,
    shared: &Shared,
    resized: &dyn Fn(),
    stats: &mut Stats,
) -> Result<()> {
    let RenderFeed {
        host_name,
        request_keyframe,
        clock,
        video_bytes,
        stream,
        displays,
        audio,
        mut sharing,
        tells_sharing,
        overlay: shown,
        notice: opening,
        offers,
        refused,
        moved,
        windows,
    } = feed;
    let mut refused = Some(refused);
    let mut moved = Some(moved);
    let mut painter = Painter::new();
    let mut content = overlay::Content::default();
    // The overlay drawn from `content`, and the window size and scale it was drawn for; None
    // after the content changed.
    let mut image: Option<overlay::Image> = None;
    let mut painted_for = None;
    let mut menu_painted: Option<MenuPainted> = None;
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
    let mut synced_us = 0;
    // Counted from zero, so a copy found too large as the session started gets its notice too.
    let mut share_status = sharing.as_mut().map(|sharing| ShareStatus {
        too_large: 0,
        ..*sharing.borrow_and_update()
    });
    // A notice and when it goes, on the session clock.
    let mut notice: Option<(String, u64)> =
        opening.map(|text| (text, clock.now_us() + NOTICE_TIME.as_micros() as u64));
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
                () = shared.wake.notified() => Wake::Poke,
                changed = changed(&mut sharing) => {
                    if changed.is_err() {
                        sharing = None;
                    }
                    Wake::Poke
                }
                reason = next_notice(&mut refused) => reason.map_or(Wake::Poke, |reason| {
                    Wake::Notice(format!("{host_name} could not switch: {reason}"))
                }),
                gone = next_notice(&mut moved) => gone.map_or(Wake::Poke, |gone| {
                    let shown = crate::displays::label(&displays.borrow(), stream.borrow().display)
                        .unwrap_or_else(|| "its main display".to_owned());
                    Wake::Notice(format!("{gone} went away; {host_name} now shows {shown}"))
                }),
                // Keeps the overlay's numbers current while the picture stands still, and looks
                // for trouble then too, since a still desktop sends no frames to look on.
                () = tokio::time::sleep(OVERLAY_REFRESH), if was_visible || shown.warnings => {
                    Wake::Refresh
                }
                // Each step of the button's fade.
                () = tokio::time::sleep(FADE_STEP), if fading.is_some() => Wake::Poke,
            }
        });
        if shared.sizes().quit {
            break;
        }
        let mut timed = None;
        let refresh = matches!(wake, Wake::Refresh);
        let mut told = None;
        match wake {
            Wake::Frame(None) => break,
            Wake::Poke | Wake::Refresh => {}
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
                last = Some(picture);
                timed = Some(Shown {
                    timing: frame.timing,
                    sent_us: clock.from_host(frame.timing.sent_us),
                    decode_start_us,
                    decoded_us: clock.now_us(),
                    presented_us: 0,
                });
            }
        }
        let now = clock.now_us();
        if let (Some(sharing), Some(before)) = (&mut sharing, &mut share_status) {
            let status = *sharing.borrow_and_update();
            let change = sharing::notice(before, &status, &host_name).filter(|_| tells_sharing);
            if let Some(text) = change {
                notice = Some((text, now + NOTICE_TIME.as_micros() as u64));
                overlay_written = None;
            }
            *before = status;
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
            pipeline.collect(&clock, stats);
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
                        &audio,
                        share_status
                            .as_ref()
                            .map(|status| (status, host_name.as_str())),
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
        let window = shared.window_size();
        let scale = shared.scale();
        if painted_for != Some((window, scale.to_bits())) {
            image = painter.paint(&content, shown.corner, window, scale);
            painted_for = Some((window, scale.to_bits()));
        }
        let visible = image.is_some() && (was_visible || warning.showing());
        let menu_before = menu_painted.as_ref().map(MenuPainted::shown);
        {
            let menu = &mut *shared.menu();
            let status = || {
                menu_status(
                    &host_name,
                    &stream.borrow(),
                    &displays.borrow(),
                    offers,
                    &windows,
                    shared,
                    &audio,
                    share_status.as_ref(),
                )
            };
            let painted = MenuPainted::paint(
                menu_painted.take(),
                menu,
                status,
                &mut painter,
                (window, scale),
            );
            fading = menu.fading_until(Instant::now());
            menu_painted = Some(painted);
        }
        let menu_changed = menu_painted.as_ref().map(MenuPainted::shown) != menu_before;
        if refresh && !visible && !overlay_drawn && !menu_changed {
            if !collected {
                pipeline.collect(&clock, stats);
            }
            // Nothing to draw over a picture that has not changed.
            continue;
        }
        overlay_drawn = visible;
        let overlays: Vec<&overlay::Image> = image
            .as_ref()
            .filter(|_| visible)
            .into_iter()
            .chain(menu_painted.as_ref().and_then(|menu| menu.image.as_ref()))
            .collect();
        if pipeline.present(window, last.as_ref(), &overlays)? {
            presented += 1;
            if presented == 1 {
                stats.startup.first_picture_ms = stats.startup.at(Instant::now());
                debug!("first picture presented");
            }
            if let Some(mut shown) = timed {
                shown.presented_us = clock.now_us();
                stats.shown(&shown);
                pipeline.presented(shown);
                // A picture standing still keeps the last delay rather than none, which would
                // move the sound for nothing.
                if audio.syncs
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
            stats.hidden();
        }
        if !collected {
            pipeline.collect(&clock, stats);
        }
    }
    stats.display_hz = pipeline.refresh_hz();
    debug!(presented, "render thread finished");
    Ok(())
}

/// How often the button's fade is drawn: about each refresh of a 60 Hz display.
const FADE_STEP: Duration = Duration::from_millis(16);

/// The menu as last painted, to paint it again only when it changes.
struct MenuPainted {
    view: (
        menu::Rect,
        menu::Looks,
        Option<(menu::Point, menu::Layout, menu::Status)>,
    ),
    window: ((u32, u32), u32),
    image: Option<overlay::Image>,
}

impl MenuPainted {
    /// Paints `menu` in a window of `window` pixels at `scale` pixels per unit, unless `last`
    /// painted the same, or nothing while it shows nothing. Tells the menu where its panel is,
    /// for the pointer to find.
    fn paint(
        last: Option<Self>,
        menu: &mut Menu,
        status: impl FnOnce() -> menu::Status,
        painter: &mut Painter,
        (window, scale): ((u32, u32), f32),
    ) -> Self {
        let units = (window.0 as f32 / scale, window.1 as f32 / scale);
        let button = menu.button(units);
        let panel = menu.is_open().then(|| {
            let status = status();
            let layout = menu::Layout::new(&status, menu.list_open());
            let at = menu.place_panel(units, &layout);
            menu.painted(at, layout.clone());
            (at, layout, status)
        });
        let view = (button, menu.looks(units), panel);
        let window = (window, scale.to_bits());
        let mut painted = match last {
            Some(last) if last.view == view && last.window == window => last,
            _ => {
                let (button, looks, panel) = &view;
                let image = menu
                    .shows()
                    .then(|| {
                        painter.paint_menu(
                            &overlay::MenuView {
                                button: *button,
                                looks: *looks,
                                panel: panel
                                    .as_ref()
                                    .map(|(at, layout, status)| (*at, layout, status)),
                            },
                            scale,
                        )
                    })
                    .flatten();
                Self {
                    view,
                    window,
                    image,
                }
            }
        };
        if let Some(image) = &mut painted.image {
            image.opacity = menu.opacity(Instant::now());
        }
        painted
    }

    /// What the window shows of the menu: the drawing and its opacity, to tell a change.
    fn shown(&self) -> Option<(u64, u32)> {
        self.image
            .as_ref()
            .map(|image| (image.version, image.opacity.to_bits()))
    }
}

/// What the menu offers now: the device, its stream and displays, the video choice, and the
/// toggles the session has.
#[allow(clippy::too_many_arguments)]
fn menu_status(
    host: &str,
    info: &StreamInfo,
    displays: &[Display],
    offers: menu::Offers,
    windows: &Windows,
    shared: &Shared,
    audio: &Audio,
    sharing: Option<&ShareStatus>,
) -> menu::Status {
    use menu::Toggle;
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
    if let Some(status) = sharing {
        toggles.push((Toggle::Clipboard, status.mine.clipboard));
    }
    // One display and none to make leave nothing to choose.
    let choose = offers.displays && (displays.len() > 1 || offers.new_display);
    menu::Status {
        host: host.to_owned(),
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
        open_new: if offers.windows && windows.room() {
            let shown = windows.shown();
            displays
                .iter()
                .map(|display| display.id)
                .filter(|id| !shown.contains(id))
                .collect()
        } else {
            Vec::new()
        },
        removable: if offers.remove {
            displays
                .iter()
                .filter(|display| display.yours)
                .map(|display| display.id)
                .collect()
        } else {
            Vec::new()
        },
        new_display: offers.new_display,
        video: shared
            .videos
            .offers_choice()
            .then(|| shared.videos.in_use(info)),
        toggles,
    }
}

/// The overlay's stats: the last second's `reading`, the stream and the display it shows, sound,
/// the microphone and, when it is shared, the clipboard with the host it is shared with.
fn overlay_stats(
    reading: crate::stats::Reading,
    round_trip_us: Option<u64>,
    info: &StreamInfo,
    displays: &[Display],
    audio: &Audio,
    sharing: Option<(&ShareStatus, &str)>,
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
        clipboard: sharing
            .map(|(status, host)| (status.shared().clipboard, sharing::line(status, host))),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use bytes::Bytes;
    use deskstream_net::FrameTiming;
    use deskstream_proto::control::{DisplayId, VideoFormat};
    use tokio::sync::mpsc;

    use super::*;
    use crate::decoding::Decoding;
    use crate::session::Screen;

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
    }

    impl Pipeline for RecordingPipeline {
        type Picture = u64;

        fn codec(&self) -> Codec {
            self.codec
        }

        fn restart(&mut self, codec: Codec) -> Result<()> {
            self.codec = codec;
            Ok(())
        }

        fn decode(&mut self, data: &[u8], _keyframe: bool) -> Result<Option<Self::Picture>> {
            self.events.lock().unwrap().push("decode");
            Ok(Some(u64::from(data.first().copied().unwrap_or(0))))
        }

        fn flush(&mut self) {}

        fn size(_picture: &Self::Picture) -> (u32, u32) {
            (1920, 1080)
        }

        fn present(
            &mut self,
            _window: (u32, u32),
            picture: Option<&Self::Picture>,
            _overlays: &[&overlay::Image],
        ) -> Result<bool> {
            let Some(_) = picture else {
                return Ok(false);
            };
            self.events.lock().unwrap().push("present");
            Ok(true)
        }

        fn presented(&mut self, _shown: Shown) {
            self.events.lock().unwrap().push("presented");
        }

        fn collect(&mut self, _clock: &SessionClock, _stats: &mut Stats) {
            self.events.lock().unwrap().push("collect");
        }

        fn refresh_hz(&self) -> Option<f64> {
            Some(120.0)
        }
    }

    fn test_setup(warnings: bool) -> (Arc<Shared>, RenderFeed) {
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
        let shared = Arc::new(Shared::new(
            (1920, 1080),
            Menu::new(
                view.settings.window.menu_button_at,
                view.settings.window.menu_button,
                true,
            ),
            videos,
        ));
        shared.set_window((1920, 1080), 1.0);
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
        let (_, moved) = watch::channel(None);
        let mut overlay = view.settings.overlay;
        overlay.warnings = warnings;
        let feed = RenderFeed {
            host_name: "Mac".into(),
            request_keyframe: Box::new(|| {}),
            clock: Arc::new(SessionClock::new()),
            video_bytes: Arc::new(AtomicU64::new(0)),
            stream: stream.clone(),
            displays,
            audio: Audio::default(),
            sharing: None,
            tells_sharing: false,
            overlay,
            notice: None,
            offers: menu::Offers::default(),
            refused,
            moved,
            windows: Arc::new(Windows::new(stream.clone())),
        };
        (shared, feed)
    }

    fn video_frame(number: u64, keyframe: bool) -> VideoFrame {
        VideoFrame {
            number,
            codec: Codec::Hevc,
            keyframe,
            data: Bytes::from_static(&[1, 2, 3, 4]),
            timing: FrameTiming::default(),
            dropped_behind: 0,
        }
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
        let (shared, feed) = test_setup(true);
        let (tx, rx) = mpsc::channel(4);
        // Frame 0 runs the initial overlay/warnings check (`stale == true`), then Frame 1 runs
        // inside the 500 ms refresh window (`stale == false`), where `collect` must be deferred
        // until after `present`.
        tx.try_send(video_frame(0, true)).unwrap();
        // Also queue a wake before the loop starts: with `biased;`, the video frames always win
        // without triggering a separate stale re-present first.
        shared.wake.notify_one();

        // Use a pipeline that sends Frame 1 right after Frame 0 is presented, together with a
        // wake notification, to test steady-state frame priority over a pending poke.
        struct TwoFramePipeline {
            codec: Codec,
            events: Arc<Mutex<Vec<&'static str>>>,
            second: Option<(mpsc::Sender<VideoFrame>, Arc<Shared>)>,
        }

        impl Pipeline for TwoFramePipeline {
            type Picture = u64;

            fn codec(&self) -> Codec {
                self.codec
            }

            fn restart(&mut self, codec: Codec) -> Result<()> {
                self.codec = codec;
                Ok(())
            }

            fn decode(&mut self, data: &[u8], _keyframe: bool) -> Result<Option<Self::Picture>> {
                self.events.lock().unwrap().push("decode");
                Ok(Some(u64::from(data.first().copied().unwrap_or(0))))
            }

            fn flush(&mut self) {}

            fn size(_picture: &Self::Picture) -> (u32, u32) {
                (1920, 1080)
            }

            fn present(
                &mut self,
                _window: (u32, u32),
                picture: Option<&Self::Picture>,
                _overlays: &[&overlay::Image],
            ) -> Result<bool> {
                let Some(_) = picture else {
                    return Ok(false);
                };
                self.events.lock().unwrap().push("present");
                Ok(true)
            }

            fn presented(&mut self, _shown: Shown) {
                self.events.lock().unwrap().push("presented");
                if let Some((tx, shared)) = self.second.take() {
                    tx.try_send(video_frame(1, false)).unwrap();
                    drop(tx);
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

        let events = Arc::new(Mutex::new(Vec::new()));
        let pipeline = TwoFramePipeline {
            codec: Codec::Hevc,
            events: Arc::clone(&events),
            second: Some((tx, Arc::clone(&shared))),
        };
        let mut stats = Stats::new(Startup::new(Instant::now()));
        render_with(
            pipeline,
            runtime.handle(),
            TestFrames(rx),
            feed,
            &shared,
            &|| {},
            &mut stats,
        )
        .unwrap();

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
    fn quit_exits_promptly_even_when_frames_are_queued() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (shared, feed) = test_setup(false);
        let (tx, rx) = mpsc::channel(4);
        tx.try_send(video_frame(0, true)).unwrap();
        tx.try_send(video_frame(1, false)).unwrap();
        shared.quit();

        let events = Arc::new(Mutex::new(Vec::new()));
        let pipeline = RecordingPipeline {
            codec: Codec::Hevc,
            events: Arc::clone(&events),
        };
        let mut stats = Stats::new(Startup::new(Instant::now()));
        render_with(
            pipeline,
            runtime.handle(),
            TestFrames(rx),
            feed,
            &shared,
            &|| {},
            &mut stats,
        )
        .unwrap();

        assert!(events.lock().unwrap().is_empty());
    }
}
