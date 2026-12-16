//! The decode and present thread: takes frames from the session as they arrive, decodes each on
//! the GPU and presents it at once, so the only queue is the session's own few frames. It also
//! times each frame, draws the stats overlay and tells the sound how late the picture is.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use macstream_net::client::InputSender;
use macstream_net::{Frames, SessionClock, ShareStatus, VideoFrame};
use macstream_proto::control::{Display, StreamInfo};
use tokio::sync::{Notify, watch};
use tracing::{debug, warn};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_UNSPECIFIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_FRAME_STATISTICS_DISJOINT, DXGI_FEATURE_PRESENT_ALLOW_TEARING,
    DXGI_FRAME_STATISTICS, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_PRESENT_ALLOW_TEARING,
    DXGI_SCALING_NONE, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIDevice1,
    IDXGIFactory2, IDXGIFactory5, IDXGISwapChain1,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows_core::{BOOL, Interface};

use super::convert::{Converter, texture_size};
use super::d3d::Device;
use super::decoder::{Decoder, Picture};
use super::microphone::Microphone;
use super::overlay::Overlay;
use super::sound::Sound;
use crate::geometry::letterbox;
use crate::sharing;
use crate::stats::{MicrophoneState, Shown, SoundState, Startup, Stats, Summary};

/// How often the overlay's numbers change, slow enough to read.
const OVERLAY_REFRESH: Duration = Duration::from_millis(500);
/// How long a notice, such as the clipboard starting to be shared, stays on screen.
const NOTICE_TIME: Duration = Duration::from_secs(3);

#[derive(Default)]
struct Sizes {
    window: (u32, u32),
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

    pub fn set_window_size(&self, size: (u32, u32)) {
        self.sizes().window = size;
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
}

/// A window handle the render thread may use. DXGI allows presenting to a window from any thread.
#[derive(Clone, Copy)]
pub struct WindowHandle(pub isize);

/// What the render thread needs from the session.
pub struct Feed {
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
    pub sound: Option<Sound>,
    pub microphone: Option<Microphone>,
    /// What the session shares, for the overlay and notices.
    pub sharing: watch::Receiver<ShareStatus>,
}

/// Starts the render thread, which ends with the session's timing summary.
pub fn spawn(
    window: WindowHandle,
    device: Device,
    runtime: tokio::runtime::Handle,
    feed: Feed,
    shared: Arc<Shared>,
    failed: impl FnOnce(String) + Send + 'static,
) -> std::io::Result<std::thread::JoinHandle<Summary>> {
    std::thread::Builder::new()
        .name("macstream-render".into())
        .spawn(move || {
            let clock = Arc::clone(&feed.clock);
            let video_bytes = Arc::clone(&feed.video_bytes);
            let mut stats = Stats::new(feed.startup);
            if let Err(error) = render(window, device, &runtime, feed, &shared, &mut stats) {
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
}

fn render(
    window: WindowHandle,
    device: Device,
    runtime: &tokio::runtime::Handle,
    feed: Feed,
    shared: &Shared,
    stats: &mut Stats,
) -> Result<()> {
    let Feed {
        mut frames,
        input,
        clock,
        video_bytes,
        stream,
        displays,
        startup: _,
        sound,
        microphone,
        mut sharing,
    } = feed;
    let mut screen = Screen::new(&device, window)?;
    let codec = stream.borrow().format.codec();
    let mut decoder = Decoder::new(&device.device, codec)?;
    let mut converter = Converter::new(&device.device, &device.context)?;
    stats.startup.renderer_ms = stats.startup.at(Instant::now());
    // Made when first shown, so it never delays the first picture.
    let mut overlay = None;
    let mut overlay_text = String::new();
    let mut overlay_written = None;
    let mut was_visible = false;
    let mut last: Option<Picture> = None;
    let mut waiting_for_keyframe = true;
    let mut presented = 0u64;
    let mut display_times = DisplayTimes::new()?;
    let mut synced_us = 0;
    // Counted from zero, so a copy found too large as the session started gets its notice too.
    let mut share_status = ShareStatus {
        too_large: 0,
        ..*sharing.borrow_and_update()
    };
    let mut follows_sharing = true;
    // A notice and when it goes, on the session clock.
    let mut notice: Option<(String, u64)> = None;
    loop {
        let wake = runtime.block_on(async {
            tokio::select! {
                frame = frames.recv() => Wake::Frame(frame),
                () = shared.wake.notified() => Wake::Poke,
                changed = sharing.changed(), if follows_sharing => {
                    if changed.is_err() {
                        follows_sharing = false;
                    }
                    Wake::Poke
                }
                // Keeps the overlay's numbers current while the picture stands still.
                () = tokio::time::sleep(OVERLAY_REFRESH), if was_visible => Wake::Poke,
            }
        });
        if shared.sizes().quit {
            break;
        }
        let mut timed = None;
        match wake {
            Wake::Frame(None) => break,
            Wake::Poke => {}
            Wake::Frame(Some(frame)) => {
                let decode_start_us = clock.now_us();
                if stats.startup.first_frame_ms.is_none() {
                    let waited = Duration::from_micros(
                        decode_start_us.saturating_sub(frame.timing.received_us),
                    );
                    stats.startup.first_frame_ms = stats.startup.at(Instant::now() - waited);
                }
                stats.arrived(
                    frame.number,
                    frame.keyframe,
                    &frame.timing,
                    decode_start_us,
                    video_bytes.load(Ordering::Relaxed),
                );
                if frame.codec != decoder.codec {
                    decoder = Decoder::new(&device.device, frame.codec)?;
                    waiting_for_keyframe = true;
                }
                if waiting_for_keyframe && !frame.keyframe {
                    debug!(number = frame.number, "not shown: waiting for a keyframe");
                    stats.not_shown();
                    continue;
                }
                let mut newest = None;
                let decoded = decoder.decode(&frame.data, frame.keyframe, &mut |picture| {
                    newest = Some(picture);
                });
                if let Err(error) = decoded {
                    warn!("{error:#}; waiting for a keyframe");
                    decoder.flush();
                    input.request_keyframe();
                    waiting_for_keyframe = true;
                    stats.not_shown();
                    continue;
                }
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
                let visible = picture.format.visible;
                let size = (
                    (visible.right - visible.left) as u32,
                    (visible.bottom - visible.top) as u32,
                );
                if std::mem::replace(&mut shared.sizes().video, size) != size {
                    // The Mac's pointer is drawn at the video's scale.
                    super::window::pointer_changed(window);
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
        display_times.collect(&screen.swap_chain, &clock, stats);
        let now = clock.now_us();
        let status = *sharing.borrow_and_update();
        if let Some(text) = sharing::notice(&share_status, &status) {
            notice = Some((text, now + NOTICE_TIME.as_micros() as u64));
            overlay_written = None;
        }
        share_status = status;
        if notice.as_ref().is_some_and(|(_, until)| now >= *until) {
            notice = None;
            overlay_written = None;
        }
        let stats_visible = shared.stats_visible();
        let visible = stats_visible || notice.is_some();
        if visible != was_visible {
            was_visible = visible;
            overlay_written = None;
        }
        let stale = overlay_written
            .is_none_or(|written: u64| now >= written + OVERLAY_REFRESH.as_micros() as u64);
        if stats_visible && stale {
            let shown = *stream.borrow();
            let format = match crate::displays::label(&displays.borrow(), shown.display) {
                Some(display) => format!("{}, {display}", shown.format.name()),
                None => shown.format.name().to_owned(),
            };
            let sound = sound.as_ref().map_or(SoundState::Off, Sound::state);
            let microphone = microphone
                .as_ref()
                .map_or(MicrophoneState::Off, Microphone::state);
            overlay_text = format!(
                "{format}\n{}\n{}",
                stats.overlay(now, clock.round_trip_us(), sound, microphone),
                sharing::line(&share_status)
            );
            if let Some((text, _)) = &notice {
                overlay_text.push_str(&format!("\n\n{text}"));
            }
            overlay_written = Some(now);
        } else if let Some((text, _)) = notice.as_ref().filter(|_| !stats_visible && stale) {
            overlay_text.clone_from(text);
            overlay_written = Some(now);
        }
        if visible && overlay.is_none() {
            overlay = Some(Overlay::new(&device)?);
        }
        let shown_overlay = overlay
            .as_mut()
            .filter(|_| visible)
            .map(|overlay| (overlay, overlay_text.as_str()));
        if screen.present(
            shared.window_size(),
            last.as_ref(),
            &mut converter,
            shown_overlay,
        )? {
            presented += 1;
            if presented == 1 {
                stats.startup.first_picture_ms = stats.startup.at(Instant::now());
                tracing::debug!("first picture presented");
            }
            if let Some(mut shown) = timed {
                shown.presented_us = clock.now_us();
                stats.shown(&shown);
                display_times.presented(&screen.swap_chain, shown);
                // A picture standing still keeps the last delay rather than none, which would
                // move the sound for nothing.
                if let Some(sound) = &sound
                    && shown.presented_us >= synced_us + OVERLAY_REFRESH.as_micros() as u64
                    && let Some(total_us) = stats.recent_total_us(shown.presented_us)
                {
                    sound.sync_to(total_us);
                    synced_us = shown.presented_us;
                }
            }
        } else if timed.is_some() {
            debug!("not shown: the window has no area");
            stats.not_shown();
        }
    }
    stats.display_hz = display_times.refresh_hz();
    tracing::debug!(presented, "render thread finished");
    Ok(())
}

struct Screen {
    swap_chain: IDXGISwapChain1,
    size: (u32, u32),
    tearing: bool,
}

impl Screen {
    fn new(device: &Device, window: WindowHandle) -> Result<Self> {
        let hwnd = HWND(window.0 as *mut _);
        // SAFETY: COM calls on live interfaces; the feature check writes one BOOL.
        unsafe {
            let dxgi: IDXGIDevice = device.device.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let tearing = factory.cast::<IDXGIFactory5>().is_ok_and(|factory| {
                let mut allowed = BOOL(0);
                factory
                    .CheckFeatureSupport(
                        DXGI_FEATURE_PRESENT_ALLOW_TEARING,
                        (&mut allowed as *mut BOOL).cast(),
                        std::mem::size_of::<BOOL>() as u32,
                    )
                    .is_ok()
                    && allowed.as_bool()
            });
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_UNSPECIFIED,
                Flags: if tearing {
                    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
                } else {
                    0
                },
                ..Default::default()
            };
            let swap_chain = factory
                .CreateSwapChainForHwnd(&device.device, hwnd, &desc, None, None)
                .context("could not create the window's swap chain")?;
            // Alt+Enter belongs to the Mac.
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            // One frame in flight: queueing more would add a frame of latency each.
            dxgi.cast::<IDXGIDevice1>()?.SetMaximumFrameLatency(1)?;
            let desc = swap_chain.GetDesc1()?;
            Ok(Self {
                swap_chain,
                size: (desc.Width, desc.Height),
                tearing,
            })
        }
    }

    /// Draws `picture` scaled into the window and shows it; says whether anything was shown.
    fn present(
        &mut self,
        window: (u32, u32),
        picture: Option<&Picture>,
        converter: &mut Converter,
        overlay: Option<(&mut Overlay, &str)>,
    ) -> Result<bool> {
        if window.0 == 0 || window.1 == 0 {
            return Ok(false);
        }
        // SAFETY: COM calls on the live swap chain; no view on its buffers outlives this call,
        // which ResizeBuffers requires.
        unsafe {
            if window != self.size {
                let flags = if self.tearing {
                    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING.0 as u32
                } else {
                    0
                };
                self.swap_chain
                    .ResizeBuffers(
                        0,
                        window.0,
                        window.1,
                        DXGI_FORMAT_UNKNOWN,
                        windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(flags as i32),
                    )
                    .context("could not resize the window's buffers")?;
                self.size = window;
            }
            let Some(picture) = picture else {
                return Ok(false);
            };
            let back: ID3D11Texture2D = self.swap_chain.GetBuffer(0)?;
            let view = converter.output_view(&back, self.size, texture_size(&picture.texture))?;
            let visible = picture.format.visible;
            let dest = letterbox(
                self.size.0,
                self.size.1,
                (visible.right - visible.left) as u32,
                (visible.bottom - visible.top) as u32,
            );
            converter.draw(picture, &view, self.size, dest)?;
            drop(view);
            if let Some((overlay, text)) = overlay {
                overlay.draw(&back, self.size.1, text)?;
            }
            let flags = if self.tearing {
                DXGI_PRESENT_ALLOW_TEARING
            } else {
                DXGI_PRESENT(0)
            };
            self.swap_chain
                .Present(0, flags)
                .ok()
                .context("could not present")?;
            Ok(true)
        }
    }
}

/// When presented frames reach the screen, from DXGI's frame statistics, and the display's
/// refresh rate. DXGI reports only the latest present it showed, so presents replaced on screen
/// before a report get no time.
struct DisplayTimes {
    /// Presents not reported yet, by present count.
    on_the_way: VecDeque<(u32, Shown)>,
    /// Performance counter ticks per second, which the statistics count in.
    ticks_per_second: i64,
    /// The first vblank reported and the latest, as (refresh count, ticks).
    vblanks: Option<((u32, i64), (u32, i64))>,
}

impl DisplayTimes {
    /// A handful covers any delay the display adds.
    const KEPT: usize = 8;

    fn new() -> Result<Self> {
        let mut ticks_per_second = 0;
        // SAFETY: writes one integer.
        unsafe { QueryPerformanceFrequency(&mut ticks_per_second) }?;
        Ok(Self {
            on_the_way: VecDeque::with_capacity(Self::KEPT),
            ticks_per_second: ticks_per_second.max(1),
            vblanks: None,
        })
    }

    /// Notes the frame `swap_chain` just presented.
    fn presented(&mut self, swap_chain: &IDXGISwapChain1, shown: Shown) {
        // SAFETY: COM call on a live swap chain.
        let Ok(count) = (unsafe { swap_chain.GetLastPresentCount() }) else {
            return;
        };
        if self.on_the_way.len() == Self::KEPT {
            self.on_the_way.pop_front();
        }
        self.on_the_way.push_back((count, shown));
    }

    /// Gives `stats` the screen time of the latest present shown, when it is one still waiting.
    /// DXGI may never have statistics for a window it composes; then nothing is recorded.
    fn collect(&mut self, swap_chain: &IDXGISwapChain1, clock: &SessionClock, stats: &mut Stats) {
        let mut frame = DXGI_FRAME_STATISTICS::default();
        // SAFETY: COM call on a live swap chain, into a local.
        match unsafe { swap_chain.GetFrameStatistics(&mut frame) } {
            Ok(()) => {}
            // The counters restarted, after a mode change for example: older samples no longer
            // relate to new ones.
            Err(error) if error.code() == DXGI_ERROR_FRAME_STATISTICS_DISJOINT => {
                self.vblanks = None;
                self.on_the_way.clear();
                return;
            }
            Err(_) => return,
        }
        // Zero until the first present reaches the screen.
        if frame.PresentCount == 0 || frame.SyncQPCTime == 0 {
            return;
        }
        let mut now_ticks = 0;
        // SAFETY: writes one integer.
        if unsafe { QueryPerformanceCounter(&mut now_ticks) }.is_err() {
            return;
        }
        let now_us = clock.now_us();
        let vblank = (frame.SyncRefreshCount, frame.SyncQPCTime);
        self.vblanks = Some(
            self.vblanks
                .map_or((vblank, vblank), |(first, _)| (first, vblank)),
        );
        // SyncQPCTime times the vblank SyncRefreshCount counts; the present appeared at
        // PresentRefreshCount, which can be an earlier or later one.
        let refreshes = frame
            .PresentRefreshCount
            .wrapping_sub(frame.SyncRefreshCount) as i32;
        let shown_ticks = match refreshes {
            0 => Some(frame.SyncQPCTime as f64),
            _ => self
                .refresh_ticks()
                .map(|period| frame.SyncQPCTime as f64 + f64::from(refreshes) * period),
        };
        let displayed_us = shown_ticks.map(|ticks| {
            let ago_us = (now_ticks as f64 - ticks).max(0.0) * 1e6 / self.ticks_per_second as f64;
            now_us.saturating_sub(ago_us as u64)
        });
        while let Some((count, shown)) = self.on_the_way.front() {
            if count.wrapping_sub(frame.PresentCount) as i32 > 0 {
                break;
            }
            if let Some(displayed_us) = displayed_us.filter(|_| *count == frame.PresentCount) {
                stats.displayed(shown, displayed_us);
            }
            self.on_the_way.pop_front();
        }
    }

    /// Ticks between vblanks, once vblanks were reported a while apart.
    fn refresh_ticks(&self) -> Option<f64> {
        let ((first_count, first_ticks), (last_count, last_ticks)) = self.vblanks?;
        let refreshes = last_count.wrapping_sub(first_count);
        let span = last_ticks - first_ticks;
        (refreshes > 0 && span > self.ticks_per_second / 10)
            .then(|| span as f64 / f64::from(refreshes))
    }

    /// The display's refresh rate.
    fn refresh_hz(&self) -> Option<f64> {
        self.refresh_ticks()
            .map(|period| self.ticks_per_second as f64 / period)
    }
}
