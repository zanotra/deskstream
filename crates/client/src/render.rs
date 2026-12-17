//! The decode and present thread, the same on every platform: takes frames from the session as
//! they arrive, decodes each and presents it at once, so the only queue is the session's own few
//! frames. It also times each frame, keeps the stats overlay and any warning current and tells the
//! sound how late the picture is. The platform's [`Pipeline`] does the decoding and drawing.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use macstream_net::client::InputSender;
use macstream_net::{Frames, SessionClock, ShareStatus, VideoFrame};
use macstream_proto::control::{Codec, Display, StreamInfo};
use tokio::sync::{Notify, watch};
use tracing::{debug, warn};

use crate::overlay::{self, Painter};
use crate::settings;
use crate::sharing;
use crate::stats::{MicrophoneState, Shown, SoundState, Startup, Stats, Summary, Warning};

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
        overlay: Option<&overlay::Image>,
    ) -> Result<bool>;
    /// Notes the frame just presented, to learn when the screen shows it.
    fn presented(&mut self, shown: Shown);
    /// Gives `stats` the screen times of frames that reached the screen since the last call.
    fn collect(&mut self, clock: &SessionClock, stats: &mut Stats);
    /// The display's refresh rate, once measured.
    fn refresh_hz(&self) -> Option<f64>;
}

/// The session's sound and microphone, as the render thread sees them.
pub trait Audio: Send {
    fn sound(&self) -> SoundState;
    fn microphone(&self) -> MicrophoneState;
    /// Delays the sound to `total_us` behind the host, to play with the picture.
    fn sync_to(&self, total_us: u64);
}

/// A session without sound or microphone.
pub struct Silent;

impl Audio for Silent {
    fn sound(&self) -> SoundState {
        SoundState::Off
    }

    fn microphone(&self) -> MicrophoneState {
        MicrophoneState::Off
    }

    fn sync_to(&self, _total_us: u64) {}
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
/// mapping the pointer, and a wake-up for anything but a new frame.
pub struct Shared {
    sizes: Mutex<Sizes>,
    stats_visible: AtomicBool,
    pub wake: Notify,
}

impl Shared {
    pub fn new(video: (u32, u32)) -> Self {
        Self {
            sizes: Mutex::new(Sizes {
                video,
                scale: 1.0,
                ..Sizes::default()
            }),
            stats_visible: AtomicBool::new(false),
            wake: Notify::new(),
        }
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
    pub audio: Box<dyn Audio>,
    /// What the session shares, for the overlay and notices, or None when this platform shares
    /// no clipboard.
    pub sharing: Option<watch::Receiver<ShareStatus>>,
    /// What the overlay shows, and whether warnings show without it.
    pub overlay: settings::Overlay,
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
        .name("macstream-render".into())
        .spawn(move || {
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
    /// Time to bring the overlay's numbers up to date, or to look for trouble.
    Refresh,
}

/// The next change of what the session shares, or never when nothing is followed.
async fn changed(
    sharing: &mut Option<watch::Receiver<ShareStatus>>,
) -> Result<(), watch::error::RecvError> {
    match sharing {
        Some(sharing) => sharing.changed().await,
        None => std::future::pending().await,
    }
}

fn render<P: Pipeline>(
    mut pipeline: P,
    runtime: &tokio::runtime::Handle,
    feed: Feed,
    shared: &Shared,
    resized: &dyn Fn(),
    stats: &mut Stats,
) -> Result<()> {
    let Feed {
        host_name,
        mut frames,
        input,
        clock,
        video_bytes,
        stream,
        displays,
        startup: _,
        audio,
        mut sharing,
        overlay: shown,
    } = feed;
    let mut painter = Painter::new();
    let mut content = overlay::Content::default();
    // The overlay drawn from `content`, and the window size and scale it was drawn for; None
    // after the content changed.
    let mut image: Option<overlay::Image> = None;
    let mut painted_for = None;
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
    let mut notice: Option<(String, u64)> = None;
    loop {
        let wake = runtime.block_on(async {
            tokio::select! {
                frame = frames.recv() => Wake::Frame(frame),
                () = shared.wake.notified() => Wake::Poke,
                changed = changed(&mut sharing) => {
                    if changed.is_err() {
                        sharing = None;
                    }
                    Wake::Poke
                }
                // Keeps the overlay's numbers current while the picture stands still, and looks
                // for trouble then too, since a still desktop sends no frames to look on.
                () = tokio::time::sleep(OVERLAY_REFRESH), if was_visible || shown.warnings => {
                    Wake::Refresh
                }
            }
        });
        if shared.sizes().quit {
            break;
        }
        let mut timed = None;
        let refresh = matches!(wake, Wake::Refresh);
        match wake {
            Wake::Frame(None) => break,
            Wake::Poke | Wake::Refresh => {}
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
                        input.request_keyframe();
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
        pipeline.collect(&clock, stats);
        let now = clock.now_us();
        if let (Some(sharing), Some(before)) = (&mut sharing, &mut share_status) {
            let status = *sharing.borrow_and_update();
            if let Some(text) = sharing::notice(before, &status, &host_name) {
                notice = Some((text, now + NOTICE_TIME.as_micros() as u64));
                overlay_written = None;
            }
            *before = status;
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
        if stale && (was_visible || shown.warnings) {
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
                        audio.as_ref(),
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
        if refresh && !visible && !overlay_drawn {
            // Nothing to draw over a picture that has not changed.
            continue;
        }
        overlay_drawn = visible;
        let overlay = image.as_ref().filter(|_| visible);
        if pipeline.present(window, last.as_ref(), overlay)? {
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
                if shown.presented_us >= synced_us + OVERLAY_REFRESH.as_micros() as u64
                    && let Some(total_us) = stats.recent_total_us(shown.presented_us)
                {
                    audio.sync_to(total_us);
                    synced_us = shown.presented_us;
                }
            }
        } else if timed.is_some() {
            debug!("not shown: the window has no area");
            stats.hidden();
        }
    }
    stats.display_hz = pipeline.refresh_hz();
    debug!(presented, "render thread finished");
    Ok(())
}

/// The overlay's stats: the last second's `reading`, the stream and the display it shows, sound,
/// the microphone and, when it is shared, the clipboard with the host it is shared with.
fn overlay_stats(
    reading: crate::stats::Reading,
    round_trip_us: Option<u64>,
    info: &StreamInfo,
    displays: &[Display],
    audio: &dyn Audio,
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
