//! Decoding with D3D11VA and presenting through a DXGI flip-model swap chain, for the shared
//! render loop.

use std::collections::VecDeque;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use deskstream_net::SessionClock;
use deskstream_proto::control::Codec;
use tokio::sync::Notify;
use windows::Win32::Foundation::{HANDLE, HWND, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_UNSPECIFIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_FRAME_STATISTICS_DISJOINT, DXGI_ERROR_NOT_CURRENTLY_AVAILABLE,
    DXGI_FEATURE_PRESENT_ALLOW_TEARING, DXGI_FRAME_STATISTICS, DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT,
    DXGI_PRESENT_ALLOW_TEARING, DXGI_SCALING_NONE, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
    DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIDevice1,
    IDXGIFactory2, IDXGIFactory5, IDXGISwapChain1, IDXGISwapChain2,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::WaitForSingleObject;
use windows_core::{BOOL, Interface};

use super::convert::{Converter, texture_size};
use super::d3d::Device;
use super::decoder::{Decoder, Picture};
use super::gpu_time::GpuTimer;
use super::overlay::Overlay;
use crate::geometry::letterbox;
use crate::overlay::Image;
use crate::refresh::{Pacer, Refreshes};
use crate::render::Pipeline;
use crate::stats::{ScreenTime, Shown, Stats};

/// A window handle the render thread may use. DXGI allows presenting to a window from any thread.
#[derive(Clone, Copy)]
pub struct WindowHandle(pub isize);

pub struct WinPipeline {
    device: Device,
    screen: Screen,
    decoder: Decoder,
    converter: Converter,
    /// Made when first shown, so it never delays the first picture.
    overlay: Option<Overlay>,
    display_times: DisplayTimes,
    gpu_timer: GpuTimer,
}

impl WinPipeline {
    /// Presents on the display's refresh with `vsync`, else at once.
    pub fn new(device: Device, window: WindowHandle, codec: Codec, vsync: bool) -> Result<Self> {
        let screen = Screen::new(&device, window, vsync)?;
        let decoder = Decoder::new(&device.device, codec)?;
        let converter = Converter::new(&device.device, &device.context)?;
        let gpu_timer = GpuTimer::new(&device.device, &device.context);
        Ok(Self {
            screen,
            decoder,
            converter,
            overlay: None,
            display_times: DisplayTimes::new()?,
            gpu_timer,
            device,
        })
    }
}

impl Pipeline for WinPipeline {
    type Picture = Picture;

    fn arm_display_release(&mut self) -> Option<Arc<Notify>> {
        let room = self.screen.room.as_mut()?;
        room.signal = Arc::new(Notify::new());
        Some(Arc::clone(&room.signal))
    }

    fn hold_until(&self) -> Option<Instant> {
        self.screen.room.as_ref()?;
        self.display_times.hold_until()
    }

    fn codec(&self) -> Codec {
        self.decoder.codec
    }

    fn restart(&mut self, codec: Codec) -> Result<()> {
        self.gpu_timer.cancel();
        self.converter.clear_inputs();
        self.decoder = Decoder::new(&self.device.device, codec)?;
        Ok(())
    }

    fn decode(&mut self, data: &[u8], keyframe: bool) -> Result<Option<Picture>> {
        self.gpu_timer.begin();
        let mut newest = None;
        if let Err(error) = self
            .decoder
            .decode(data, keyframe, &mut |picture| newest = Some(picture))
        {
            self.gpu_timer.cancel();
            return Err(error);
        }
        if newest.is_none() {
            self.gpu_timer.cancel();
        } else if self.screen.room.is_some() {
            // The picture may wait for the display. Without this the GPU could leave it undecoded
            // until it is presented, with no time left.
            // SAFETY: a live immediate context, used on this thread only.
            unsafe { self.device.context.Flush() };
        }
        Ok(newest)
    }

    fn flush(&mut self) {
        self.gpu_timer.cancel();
        self.decoder.flush();
    }

    fn size(picture: &Picture) -> (u32, u32) {
        let visible = picture.format.visible;
        (
            (visible.right - visible.left) as u32,
            (visible.bottom - visible.top) as u32,
        )
    }

    fn present(
        &mut self,
        window: (u32, u32),
        picture: Option<&Picture>,
        overlays: &[&Image],
    ) -> Result<Option<Duration>> {
        if !overlays.is_empty() && self.overlay.is_none() {
            match Overlay::new(&self.device) {
                Ok(overlay) => self.overlay = Some(overlay),
                Err(error) => {
                    self.gpu_timer.cancel();
                    return Err(error);
                }
            }
        }
        let overlay = self
            .overlay
            .as_mut()
            .filter(|_| !overlays.is_empty())
            .map(|overlay| (overlay, overlays));
        if self.screen.room.is_some() {
            // What the picture waited for the display is no work of the GPU's.
            self.gpu_timer.restart();
            self.display_times.aim();
        }
        let result = self.screen.present(
            window,
            picture,
            &mut self.converter,
            overlay,
            &mut self.gpu_timer,
        );
        if result.is_err() {
            self.gpu_timer.cancel();
        }
        result
    }

    fn presented(&mut self, shown: Shown) {
        self.display_times.presented(&self.screen.swap_chain, shown);
    }

    fn collect(&mut self, clock: &SessionClock, stats: &mut Stats) {
        self.display_times
            .collect(&self.screen.swap_chain, clock, stats);
        if let Some(longest) = self.gpu_timer.collect(clock.now_us(), stats) {
            self.display_times.pacer.worked(longest.as_secs_f64());
        }
    }

    fn refresh_hz(&self) -> Option<f64> {
        self.display_times.refresh_hz()
    }
}

struct Screen {
    swap_chain: IDXGISwapChain1,
    size: (u32, u32),
    /// What the swap chain was made with, which resizing it must repeat.
    flags: DXGI_SWAP_CHAIN_FLAG,
    tearing: bool,
    /// With VSync, when the display takes another picture.
    room: Option<Room>,
}

/// Says when the swap chain has room for another picture, so that the render thread goes on
/// decoding meanwhile. Without it, `Present` would block until then.
struct Room {
    /// Counts the pictures the swap chain has room for.
    count: Arc<OwnedHandle>,
    /// Signalled when there is room again after the next picture presented.
    signal: Arc<Notify>,
    /// Asks the waiting thread to signal once there is. The thread ends with it.
    presented: mpsc::Sender<Arc<Notify>>,
}

impl Room {
    /// As long as the render loop waits before it presents anyway.
    const LONGEST_MS: u32 = 100;

    fn new(swap_chain: &IDXGISwapChain1) -> Result<Self> {
        let swap_chain: IDXGISwapChain2 = swap_chain.cast()?;
        // SAFETY: COM calls on a live swap chain made with the waitable flag; the handle it
        // returns is the caller's to close.
        let count = unsafe {
            // One frame in flight, as without VSync.
            swap_chain.SetMaximumFrameLatency(1)?;
            let handle = swap_chain.GetFrameLatencyWaitableObject();
            anyhow::ensure!(
                !handle.is_invalid(),
                "the swap chain gave no handle to wait on"
            );
            Arc::new(OwnedHandle::from_raw_handle(handle.0))
        };
        let (presented, waits) = mpsc::channel::<Arc<Notify>>();
        let waited = Arc::clone(&count);
        std::thread::Builder::new()
            .name("deskstream-refresh".into())
            .spawn(move || {
                crate::raise_thread_priority();
                for signal in waits {
                    if take(&waited, Self::LONGEST_MS) {
                        signal.notify_one();
                    }
                }
            })
            .context("could not start waiting for the display")?;
        Ok(Self {
            count,
            signal: Arc::new(Notify::new()),
            presented,
        })
    }

    /// Every present must take one from the count. The first one has nothing to wait for, and
    /// a wait given up on leaves one that would let a later picture go too soon.
    fn before_present(&self) {
        while take(&self.count, 0) {}
    }

    fn after_present(&self) {
        // Fails only once the thread is gone; the render loop then goes on by its own time limit.
        let _ = self.presented.send(Arc::clone(&self.signal));
    }
}

/// Takes one from the semaphore `count`, waiting for it up to `longest_ms`.
fn take(count: &OwnedHandle, longest_ms: u32) -> bool {
    // SAFETY: the handle stays open for the call.
    unsafe { WaitForSingleObject(HANDLE(count.as_raw_handle()), longest_ms) == WAIT_OBJECT_0 }
}

impl Screen {
    fn new(device: &Device, window: WindowHandle, vsync: bool) -> Result<Self> {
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
            let flags = if vsync {
                DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT
            } else if tearing {
                DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING
            } else {
                DXGI_SWAP_CHAIN_FLAG(0)
            };
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                // Three buffers with frame latency 1 lets tearing and Independent Flip stay free
                // of backbuffer stalls without queueing frames.
                BufferCount: 3,
                Scaling: DXGI_SCALING_NONE,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_UNSPECIFIED,
                Flags: flags.0 as u32,
                ..Default::default()
            };
            let swap_chain = factory
                .CreateSwapChainForHwnd(&device.device, hwnd, &desc, None, None)
                .context("could not create the window's swap chain")?;
            // Alt+Enter belongs to the device.
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            // One frame in flight: queueing more would add a frame of latency each.
            dxgi.cast::<IDXGIDevice1>()?.SetMaximumFrameLatency(1)?;
            let room = vsync.then(|| Room::new(&swap_chain)).transpose()?;
            let desc = swap_chain.GetDesc1()?;
            Ok(Self {
                swap_chain,
                size: (desc.Width, desc.Height),
                flags,
                tearing,
                room,
            })
        }
    }

    /// Draws `picture` scaled into the window and shows it; says whether anything was shown.
    fn present(
        &mut self,
        window: (u32, u32),
        picture: Option<&Picture>,
        converter: &mut Converter,
        overlay: Option<(&mut Overlay, &[&Image])>,
        gpu_timer: &mut GpuTimer,
    ) -> Result<Option<Duration>> {
        if window.0 == 0 || window.1 == 0 {
            gpu_timer.cancel();
            return Ok(None);
        }
        // SAFETY: ResizeBuffers requires releasing all views of the old buffers first.
        unsafe {
            if window != self.size {
                converter.clear_outputs();
                self.swap_chain
                    .ResizeBuffers(0, window.0, window.1, DXGI_FORMAT_UNKNOWN, self.flags)
                    .context("could not resize the window's buffers")?;
                self.size = window;
            }
            let Some(picture) = picture else {
                gpu_timer.cancel();
                return Ok(None);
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
            if let Some((overlay, images)) = overlay {
                overlay.draw(&back, images)?;
            }
            // Close the GPU timestamp query before Present flushes the command buffer; ending
            // after Present would defer the end timestamp until the next frame's flush.
            gpu_timer.end();
            // On the refresh, the present waits for it and cannot tear; at once, it shows as
            // soon as it can, tearing where the display allows.
            let (interval, flags) = if self.room.is_some() {
                (1, DXGI_PRESENT(0))
            } else if self.tearing {
                (0, DXGI_PRESENT_ALLOW_TEARING)
            } else {
                (0, DXGI_PRESENT(0))
            };
            if let Some(room) = &self.room {
                room.before_present();
            }
            let started = Instant::now();
            self.swap_chain
                .Present(interval, flags)
                .ok()
                .context("could not present")?;
            if let Some(room) = &self.room {
                room.after_present();
            }
            Ok(Some(started.elapsed()))
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlipState {
    IndependentFlip,
    Composed,
    Error(i32),
}

/// When presented frames reach the screen, from DXGI's frame statistics, and the display's
/// refresh rate. DXGI reports only the latest present it showed, so presents replaced on screen
/// before a report get no time.
struct DisplayTimes {
    /// Presents not reported yet, by present count, with the refresh each should make, in
    /// seconds of the performance counter.
    on_the_way: VecDeque<(u32, Shown, Option<f64>)>,
    /// The refresh the picture being drawn should make.
    target: Option<f64>,
    pacer: Pacer,
    /// Performance counter ticks per second, which the statistics count in.
    ticks_per_second: i64,
    /// The first vblank reported and the latest, as (refresh count, ticks).
    vblanks: Option<((u32, i64), (u32, i64))>,
    /// Whether `GetFrameStatistics` reported scan-out times (Independent Flip) or failed
    /// (DWM composition), to log state transitions once.
    flip_state: Option<FlipState>,
    /// Whether at least one frame has been presented, so pre-present polls do not log a false
    /// DWM transition.
    has_presented: bool,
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
            target: None,
            pacer: Pacer::default(),
            ticks_per_second: ticks_per_second.max(1),
            vblanks: None,
            flip_state: None,
            has_presented: false,
        })
    }

    /// The performance counter's time in seconds.
    fn now(&self) -> Option<f64> {
        let mut ticks = 0;
        // SAFETY: writes one integer.
        unsafe { QueryPerformanceCounter(&mut ticks) }.ok()?;
        Some(ticks as f64 / self.ticks_per_second as f64)
    }

    fn hold_until(&self) -> Option<Instant> {
        let now = self.now()?;
        let at = self.pacer.hold_until(now)?;
        Some(Instant::now() + Duration::from_secs_f64(at - now))
    }

    /// Notes that a picture goes out now.
    fn aim(&mut self) {
        self.target = self.now().and_then(|now| self.pacer.target(now));
    }

    /// Notes the frame `swap_chain` just presented.
    fn presented(&mut self, swap_chain: &IDXGISwapChain1, shown: Shown) {
        self.has_presented = true;
        // SAFETY: COM call on a live swap chain.
        let Ok(count) = (unsafe { swap_chain.GetLastPresentCount() }) else {
            return;
        };
        if self.on_the_way.len() == Self::KEPT {
            self.on_the_way.pop_front();
        }
        self.on_the_way
            .push_back((count, shown, self.target.take()));
    }

    /// Gives `stats` the screen time of the latest present shown, when it is one still waiting.
    /// DXGI may never have statistics for a window it composes; then nothing is recorded.
    fn collect(&mut self, swap_chain: &IDXGISwapChain1, clock: &SessionClock, stats: &mut Stats) {
        if !self.has_presented {
            return;
        }
        let mut frame = DXGI_FRAME_STATISTICS::default();
        // SAFETY: COM call on a live swap chain, into a local.
        match unsafe { swap_chain.GetFrameStatistics(&mut frame) } {
            Ok(()) => {}
            // The counters restarted, after a mode change for example: older samples no longer
            // relate to new ones.
            Err(error) if error.code() == DXGI_ERROR_FRAME_STATISTICS_DISJOINT => {
                self.vblanks = None;
                self.pacer.forget_refreshes();
                self.on_the_way.clear();
                self.flip_state = None;
                tracing::debug!("DXGI frame statistics disjoint; resetting");
                return;
            }
            Err(error) if error.code() == DXGI_ERROR_NOT_CURRENTLY_AVAILABLE => {
                if self.flip_state != Some(FlipState::Composed) {
                    self.flip_state = Some(FlipState::Composed);
                    tracing::info!("DXGI frame statistics unavailable (window composed by DWM)");
                }
                return;
            }
            Err(error) => {
                let code = error.code().0;
                if self.flip_state != Some(FlipState::Error(code)) {
                    self.flip_state = Some(FlipState::Error(code));
                    tracing::debug!(code = ?error.code(), "DXGI frame statistics failed");
                }
                return;
            }
        }
        // Zero until the first present reaches the screen.
        if frame.PresentCount == 0 || frame.SyncQPCTime == 0 {
            return;
        }
        if self.flip_state != Some(FlipState::IndependentFlip) {
            self.flip_state = Some(FlipState::IndependentFlip);
            tracing::info!("DXGI frame statistics available (Independent Flip active)");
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
        if let Some(period) = self.refresh_ticks() {
            let second = self.ticks_per_second as f64;
            self.pacer.refreshed(Refreshes {
                at: frame.SyncQPCTime as f64 / second,
                period: period / second,
            });
        }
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
        while let Some((count, shown, target)) = self.on_the_way.front() {
            if count.wrapping_sub(frame.PresentCount) as i32 > 0 {
                break;
            }
            if let Some(displayed_us) = displayed_us.filter(|_| *count == frame.PresentCount) {
                stats.displayed(shown, displayed_us, ScreenTime::Reported);
                if let (Some(target), Some(ticks)) = (target, shown_ticks) {
                    self.pacer
                        .shown(*target, ticks / self.ticks_per_second as f64);
                }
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
