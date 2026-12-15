//! The decode and present thread: takes frames from the session as they arrive, decodes each on
//! the GPU and presents it at once, so the only queue is the session's own few frames. It also
//! times each frame and draws the stats overlay.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use macstream_net::client::InputSender;
use macstream_net::{SessionClock, VideoFrame};
use macstream_proto::control::StreamInfo;
use tokio::sync::{Notify, mpsc};
use tracing::{debug, warn};
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_UNSPECIFIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_FEATURE_PRESENT_ALLOW_TEARING, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT,
    DXGI_PRESENT_ALLOW_TEARING, DXGI_SCALING_NONE, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIDevice1, IDXGIFactory2, IDXGIFactory5,
    IDXGISwapChain1,
};
use windows::Win32::System::Com::COINIT_MULTITHREADED;
use windows_core::{BOOL, Interface};

use super::convert::{Converter, texture_size};
use super::d3d::Device;
use super::decoder::{Decoder, Picture};
use super::overlay::Overlay;
use crate::geometry::letterbox;
use crate::stats::{Shown, Stats, Summary};

/// How often the overlay's numbers change, slow enough to read.
const OVERLAY_REFRESH: Duration = Duration::from_millis(500);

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
    pub frames: mpsc::Receiver<VideoFrame>,
    pub input: InputSender,
    pub clock: Arc<SessionClock>,
    pub video_bytes: Arc<AtomicU64>,
    pub stream: StreamInfo,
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
            let mut stats = Stats::new(clock.now_us());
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
    } = feed;
    super::start_media(COINIT_MULTITHREADED)?;
    let mut screen = Screen::new(&device, window)?;
    let mut decoder = Decoder::new(&device.device, stream.codec, (stream.width, stream.height))?;
    let mut converter = Converter::new(&device.device, &device.context)?;
    // Made when first shown, so it never delays the first picture.
    let mut overlay = None;
    let mut overlay_text = String::new();
    let mut overlay_written = None;
    let mut was_visible = false;
    let mut last: Option<Picture> = None;
    let mut waiting_for_keyframe = true;
    let mut presented = 0u64;
    loop {
        let wake = runtime.block_on(async {
            tokio::select! {
                frame = frames.recv() => Wake::Frame(frame),
                () = shared.wake.notified() => Wake::Poke,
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
                stats.arrived(
                    frame.number,
                    &frame.timing,
                    decode_start_us,
                    video_bytes.load(Ordering::Relaxed),
                );
                if frame.codec != decoder.codec {
                    decoder = Decoder::new(&device.device, frame.codec, shared.video_size())?;
                    waiting_for_keyframe = true;
                }
                if waiting_for_keyframe && !frame.keyframe {
                    debug!(number = frame.number, "not shown: waiting for a keyframe");
                    stats.not_shown();
                    continue;
                }
                let mut newest = None;
                let decoded = decoder.decode(
                    &frame.data,
                    frame.timing.sent_us,
                    frame.keyframe,
                    &mut |picture| {
                        newest = Some(picture);
                    },
                );
                if let Err(error) = decoded {
                    warn!("{error:#}; waiting for a keyframe");
                    decoder.flush();
                    input.request_keyframe();
                    waiting_for_keyframe = true;
                    stats.not_shown();
                    continue;
                }
                waiting_for_keyframe = false;
                let Some(picture) = newest else {
                    debug!(
                        number = frame.number,
                        "not shown: the decoder gave no picture"
                    );
                    stats.not_shown();
                    continue;
                };
                let visible = picture.format.visible;
                shared.sizes().video = (
                    (visible.right - visible.left) as u32,
                    (visible.bottom - visible.top) as u32,
                );
                last = Some(picture);
                timed = Some(Shown {
                    timing: frame.timing,
                    sent_us: clock.from_host(frame.timing.sent_us),
                    keyframe: frame.keyframe,
                    decode_start_us,
                    decoded_us: clock.now_us(),
                    presented_us: 0,
                });
            }
        }
        let visible = shared.stats_visible();
        if visible != was_visible {
            was_visible = visible;
            overlay_written = None;
        }
        let now = clock.now_us();
        let stale = overlay_written
            .is_none_or(|written: u64| now >= written + OVERLAY_REFRESH.as_micros() as u64);
        if visible && stale {
            overlay_text = stats.overlay(now, clock.round_trip_us());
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
                tracing::debug!("first picture presented");
            }
            if let Some(mut shown) = timed {
                shown.presented_us = clock.now_us();
                stats.shown(&shown);
            }
        } else if timed.is_some() {
            debug!("not shown: the window has no area");
            stats.not_shown();
        }
    }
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
