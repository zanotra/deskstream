//! Decoding with D3D11VA and presenting through a DXGI flip-model swap chain, for the shared
//! render loop.

use std::collections::VecDeque;

use anyhow::{Context, Result};
use deskstream_net::SessionClock;
use deskstream_proto::control::Codec;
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
use super::overlay::Overlay;
use crate::geometry::letterbox;
use crate::overlay::Image;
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
}

impl WinPipeline {
    /// Presents on the display's refresh with `vsync`, else at once.
    pub fn new(device: Device, window: WindowHandle, codec: Codec, vsync: bool) -> Result<Self> {
        let screen = Screen::new(&device, window, vsync)?;
        let decoder = Decoder::new(&device.device, codec)?;
        let converter = Converter::new(&device.device, &device.context)?;
        Ok(Self {
            screen,
            decoder,
            converter,
            overlay: None,
            display_times: DisplayTimes::new()?,
            device,
        })
    }
}

impl Pipeline for WinPipeline {
    type Picture = Picture;

    fn codec(&self) -> Codec {
        self.decoder.codec
    }

    fn restart(&mut self, codec: Codec) -> Result<()> {
        self.decoder = Decoder::new(&self.device.device, codec)?;
        Ok(())
    }

    fn decode(&mut self, data: &[u8], keyframe: bool) -> Result<Option<Picture>> {
        let mut newest = None;
        self.decoder
            .decode(data, keyframe, &mut |picture| newest = Some(picture))?;
        Ok(newest)
    }

    fn flush(&mut self) {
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
    ) -> Result<bool> {
        if !overlays.is_empty() && self.overlay.is_none() {
            self.overlay = Some(Overlay::new(&self.device)?);
        }
        let overlay = self
            .overlay
            .as_mut()
            .filter(|_| !overlays.is_empty())
            .map(|overlay| (overlay, overlays));
        self.screen
            .present(window, picture, &mut self.converter, overlay)
    }

    fn presented(&mut self, shown: Shown) {
        self.display_times.presented(&self.screen.swap_chain, shown);
    }

    fn collect(&mut self, clock: &SessionClock, stats: &mut Stats) {
        self.display_times
            .collect(&self.screen.swap_chain, clock, stats);
    }

    fn refresh_hz(&self) -> Option<f64> {
        self.display_times.refresh_hz()
    }
}

struct Screen {
    swap_chain: IDXGISwapChain1,
    size: (u32, u32),
    tearing: bool,
    vsync: bool,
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
            // Alt+Enter belongs to the device.
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            // One frame in flight: queueing more would add a frame of latency each.
            dxgi.cast::<IDXGIDevice1>()?.SetMaximumFrameLatency(1)?;
            let desc = swap_chain.GetDesc1()?;
            Ok(Self {
                swap_chain,
                size: (desc.Width, desc.Height),
                tearing,
                vsync,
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
            if let Some((overlay, images)) = overlay {
                overlay.draw(&back, images)?;
            }
            // On the refresh, the present waits for it and cannot tear; at once, it shows as
            // soon as it can, tearing where the display allows.
            let (interval, flags) = if self.vsync {
                (1, DXGI_PRESENT(0))
            } else if self.tearing {
                (0, DXGI_PRESENT_ALLOW_TEARING)
            } else {
                (0, DXGI_PRESENT(0))
            };
            self.swap_chain
                .Present(interval, flags)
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
    /// Whether `GetFrameStatistics` reported scan-out times on the last check, to log transitions
    /// between Independent Flip and DWM composition once.
    direct_flip: Option<bool>,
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
            direct_flip: None,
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
                self.direct_flip = None;
                return;
            }
            Err(error) => {
                if self.direct_flip != Some(false) {
                    self.direct_flip = Some(false);
                    tracing::debug!(
                        code = ?error.code(),
                        "DXGI frame statistics unavailable (window composed by DWM)"
                    );
                }
                return;
            }
        }
        // Zero until the first present reaches the screen.
        if frame.PresentCount == 0 || frame.SyncQPCTime == 0 {
            return;
        }
        if self.direct_flip != Some(true) {
            self.direct_flip = Some(true);
            tracing::debug!("DXGI frame statistics available (Independent Flip active)");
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
                stats.displayed(shown, displayed_us, ScreenTime::Reported);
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
