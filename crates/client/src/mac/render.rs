//! Decoding with VideoToolbox and presenting through the window's CAMetalLayer, for the shared
//! render loop. Each drawable reports when it reached the screen, which times the display stage.
//! Some displays, such as the virtual displays tested, report no time; until one does, the time is
//! estimated as the window display's first refresh after the GPU finished the drawable.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use block2::RcBlock;
use deskstream_net::SessionClock;
use deskstream_proto::control::Codec;
use dispatch2::{DispatchQueue, MainThreadBound};
use objc2::MainThreadMarker;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::CFRetained;
use objc2_core_foundation::{CFData, CFType, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapInfo, CGColorRenderingIntent, CGColorSpace, CGDataProvider, CGImage, CGImageAlphaInfo,
    kCGColorSpaceSRGB,
};
use objc2_metal::{MTLCommandBuffer, MTLCommandQueue, MTLDrawable};
use objc2_quartz_core::{
    CACurrentMediaTime, CALayer, CAMetalDrawable, CAMetalLayer, CATransaction,
};

use tokio::sync::Notify;
use tracing::{info, warn};

use super::convert::Converter;
use super::decoder::{Decoder, Picture};
use crate::overlay;
use crate::refresh::{Aim, Pacer, Refreshes};
use crate::render::Pipeline;
use crate::stats::{ScreenTime, Shown, Stats};

/// The window's layers, which the window makes on the main thread and the render thread draws
/// into.
pub struct Layers {
    pub video: Retained<CAMetalLayer>,
    /// Layers for the overlay and the session menu, bottom first, each showing one drawing.
    pub overlays: Arc<MainThreadBound<Vec<Retained<CALayer>>>>,
    /// The display's refresh rate as macOS reports it.
    pub refresh_hz: Option<f64>,
    pub refreshed: Arc<Refreshed>,
}

/// The refreshes of the window's display, which its display link reports on the main thread.
pub struct Refreshed {
    refreshes: Mutex<LinkRefreshes>,
    /// Whether drawables say when they reached the screen, so nothing needs estimating.
    reported: AtomicBool,
    vsync: bool,
}

#[derive(Default)]
struct LinkRefreshes {
    latest: Option<Refreshes>,
    pacer: Pacer,
}

impl Refreshed {
    pub fn new(vsync: bool) -> Self {
        Self {
            refreshes: Mutex::default(),
            reported: AtomicBool::new(false),
            vsync,
        }
    }

    /// Whether anything still asks when the display refreshes.
    pub fn needed(&self) -> bool {
        self.vsync || !self.reported()
    }

    fn reported(&self) -> bool {
        self.reported.load(Ordering::Relaxed)
    }

    /// Records a refresh that began at `at`, with the next due at `next`, in host seconds.
    /// `fixed` says that the display keeps to one rate: on one that does not, a picture may show
    /// before the next refresh due, so none should wait for it.
    pub fn record(&self, at: f64, next: f64, fixed: bool) {
        let refreshes = Refreshes {
            at,
            period: next - at,
        };
        let mut known = self.refreshes();
        known.latest = Some(refreshes);
        if fixed {
            known.pacer.refreshed(refreshes);
        } else {
            known.pacer.forget_refreshes();
        }
    }

    fn latest(&self) -> Option<Refreshes> {
        if self.reported() {
            return None;
        }
        self.refreshes().latest
    }

    fn refreshes(&self) -> std::sync::MutexGuard<'_, LinkRefreshes> {
        self.refreshes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

// SAFETY: Core Animation lets a render thread take and present a CAMetalLayer's drawables and
// set its drawable size; everything else on it happens on the main thread before it moves. The
// overlay is only touched on the main thread through its MainThreadBound.
unsafe impl Send for Layers {}

pub struct MacPipeline {
    decoder: Decoder,
    converter: Converter,
    layers: Layers,
    drawable_size: (u32, u32),
    /// The version and opacity of the drawing each overlay layer shows, or None while it is
    /// hidden.
    overlays_shown: [Option<(u64, f32)>; OVERLAY_LAYERS],
    /// The drawable each frame went out in, oldest first, until the screen shows it, with the
    /// refresh it should make.
    on_the_way: VecDeque<(u64, Shown, Option<Aim>)>,
    /// The refresh the last drawable went for.
    aim: Option<Aim>,
    reports: Arc<Mutex<Reports>>,
    last_drawable: Option<u64>,
    /// Drawables committed for presenting.
    presents: u64,
    release: Option<Arc<Notify>>,
}

/// What Metal said of each drawable, by drawable ID, in host seconds.
#[derive(Default)]
struct Reports {
    drawables: HashMap<u64, Drawable>,
    /// Presented handlers that ran, how many of them gave a time, and how many times were
    /// estimated instead.
    called: u64,
    timed: u64,
    estimated: u64,
}

#[derive(Default)]
struct Drawable {
    /// When the GPU finished drawing it, with the display's last refresh then: a refresh read later
    /// may lie too far off, as when the next frame comes after a still second.
    finished: Option<(f64, Option<Refreshes>)>,
    /// When it reached the screen; 0 when macOS dropped it unseen or, on some displays, always.
    reached: Option<f64>,
}

impl Reports {
    /// The first few handlers are logged, to tell a handler that never runs from one without a
    /// time.
    const LOGGED: u64 = 5;

    fn reached(&mut self, id: u64, at: f64) {
        self.called += 1;
        self.timed += u64::from(at > 0.0);
        if self.called <= Self::LOGGED {
            let ago_ms = (CACurrentMediaTime() - at) * 1000.0;
            info!(
                "drawable {id} presented: presentedTime {at:.6} s, {}",
                if at > 0.0 {
                    format!("{ago_ms:.2} ms ago")
                } else {
                    "not shown".to_owned()
                }
            );
        }
        self.drawables.entry(id).or_default().reached = Some(at);
    }

    fn finished(&mut self, id: u64, at: f64, refreshes: Option<Refreshes>) {
        self.drawables.entry(id).or_default().finished = Some((at, refreshes));
    }

    /// When drawable `id` reached the screen, and whether that was reported or estimated: None
    /// while Metal has more to say, Some(None) when it showed no time.
    fn screen_time(&mut self, id: u64) -> Option<Option<(f64, ScreenTime)>> {
        let drawable = self.drawables.get(&id)?;
        let reached = drawable.reached?;
        if reached > 0.0 {
            return Some(Some((reached, ScreenTime::Reported)));
        }
        // Once the display has given a time, even for a redraw, one without a time never showed.
        if self.timed > 0 {
            return Some(None);
        }
        let (finished, refreshes) = drawable.finished?;
        let estimate = refreshes
            .and_then(|refreshes| refreshes.first_after(finished))
            .map(|at| (at, ScreenTime::Estimated));
        self.estimated += u64::from(estimate.is_some());
        Some(estimate)
    }
}

impl MacPipeline {
    /// A handful covers any delay the display adds.
    const KEPT: usize = 8;

    pub fn new(converter: Converter, layers: Layers, codec: Codec) -> Self {
        Self {
            decoder: Decoder::new(codec),
            converter,
            release: None,
            layers,
            drawable_size: (0, 0),
            overlays_shown: [None; OVERLAY_LAYERS],
            on_the_way: VecDeque::with_capacity(Self::KEPT),
            reports: Arc::default(),
            last_drawable: None,
            aim: None,
            presents: 0,
        }
    }

    /// Shows the overlay's and the menu's drawings, bottom first, on the main thread.
    fn show_overlays(&mut self, images: &[&overlay::Image]) {
        let mut changes = Vec::new();
        for (slot, shown) in self.overlays_shown.iter_mut().enumerate() {
            let image = images.get(slot);
            let wanted = image.map(|image| (image.version, image.opacity));
            if wanted == *shown {
                continue;
            }
            let change = match image {
                None => Change::Hide,
                Some(image) if shown.is_some_and(|(version, _)| version == image.version) => {
                    Change::Opacity(image.opacity)
                }
                Some(image) => Change::Show {
                    pixels: image.pixels.clone(),
                    size: (image.width, image.height),
                    at: (image.x, image.y),
                    scale: f64::from(image.scale),
                    opacity: image.opacity,
                },
            };
            *shown = wanted;
            changes.push((slot, change));
        }
        if changes.is_empty() {
            return;
        }
        let layers = Arc::clone(&self.layers.overlays);
        DispatchQueue::main().exec_async(move || {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let layers = layers.get(mtm);
            CATransaction::begin();
            // Without this the drawing fades between versions; the menu's fade is drawn here.
            CATransaction::setDisableActions(true);
            for (slot, change) in changes {
                if let Some(layer) = layers.get(slot) {
                    change.apply(layer);
                }
            }
            CATransaction::commit();
        });
    }

    /// Draws and shows a picture; `present` without the pool.
    fn draw(
        &mut self,
        window: (u32, u32),
        picture: Option<&Picture>,
        overlays: &[&overlay::Image],
    ) -> Result<Option<Duration>> {
        self.show_overlays(overlays);
        if window.0 == 0 || window.1 == 0 {
            return Ok(None);
        }
        if window != self.drawable_size {
            self.layers.video.setDrawableSize(CGSize {
                width: f64::from(window.0),
                height: f64::from(window.1),
            });
            self.drawable_size = window;
        }
        let Some(picture) = picture else {
            return Ok(None);
        };
        // None after a second without a free drawable, as once the window is hidden, which the
        // render loop may not know yet.
        let started = Instant::now();
        let Some(drawable) = self.layers.video.nextDrawable() else {
            return Ok(None);
        };
        let acquire = started.elapsed();
        let drawn_from = CACurrentMediaTime();
        self.aim = self
            .release
            .as_ref()
            .and_then(|_| self.layers.refreshed.refreshes().pacer.aim(drawn_from));
        let commands = self
            .converter
            .queue
            .commandBuffer()
            .context("Metal made no command buffer")?;
        let textures = self
            .converter
            .draw(&commands, picture, &drawable.texture())?;
        let id = drawable.drawableID() as u64;
        let reports = Arc::clone(&self.reports);
        let refreshed = Arc::clone(&self.layers.refreshed);
        let finished = RcBlock::new(
            move |commands: std::ptr::NonNull<ProtocolObject<dyn MTLCommandBuffer>>| {
                // The block owns the plane textures until the GPU is done reading them.
                let _ = &textures;
                // SAFETY: the command buffer is alive for the handler's call.
                let ended = unsafe { commands.as_ref() }.GPUEndTime();
                let refreshes = refreshed.latest();
                refreshed.refreshes().pacer.worked(ended - drawn_from);
                reports
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .finished(id, ended, refreshes);
            },
        );
        let reports = Arc::clone(&self.reports);
        let refreshed = Arc::clone(&self.layers.refreshed);
        // One sent for a refresh of its own holds nothing up. A composed window shows it only a
        // refresh after that, so waiting for it would leave out every second refresh.
        let signal = self.release.clone().filter(|_| self.aim.is_none());
        let report = RcBlock::new(
            move |drawable: std::ptr::NonNull<ProtocolObject<dyn MTLDrawable>>| {
                // A skipped drawable also frees a slot, even if it reports no time.
                if let Some(signal) = &signal {
                    signal.notify_one();
                }
                // SAFETY: the drawable is alive for the handler's call.
                let drawable = unsafe { drawable.as_ref() };
                let at = drawable.presentedTime();
                if at > 0.0 {
                    refreshed.reported.store(true, Ordering::Relaxed);
                }
                reports
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .reached(drawable.drawableID() as u64, at);
            },
        );
        let drawable: &ProtocolObject<dyn MTLDrawable> = ProtocolObject::from_ref(&*drawable);
        // SAFETY: Metal copies the blocks and calls them once each.
        unsafe {
            commands.addCompletedHandler(RcBlock::as_ptr(&finished));
            drawable.addPresentedHandler(RcBlock::as_ptr(&report));
        }
        self.last_drawable = Some(id);
        commands.presentDrawable(drawable);
        commands.commit();
        self.presents += 1;
        if self.presents.is_multiple_of(120) {
            self.converter.flush();
        }
        Ok(Some(acquire))
    }
}

impl Drop for MacPipeline {
    fn drop(&mut self) {
        let reports = self
            .reports
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        info!(
            "presented handlers: {} ran for {} drawables presented, {} with a screen time, {} \
             estimated",
            reports.called, self.presents, reports.timed, reports.estimated
        );
    }
}

impl Pipeline for MacPipeline {
    type Picture = Picture;

    fn arm_display_release(&mut self) -> Option<Arc<Notify>> {
        self.release = self
            .layers
            .video
            .displaySyncEnabled()
            .then(|| Arc::new(Notify::new()));
        self.release.clone()
    }

    fn waits_for_release(&self) -> bool {
        self.aim.is_none()
    }

    fn hold_until(&self) -> Option<Instant> {
        self.release.as_ref()?;
        let now = CACurrentMediaTime();
        let at = self.layers.refreshed.refreshes().pacer.hold_until(now)?;
        Some(Instant::now() + Duration::from_secs_f64(at - now))
    }

    fn codec(&self) -> Codec {
        self.decoder.codec
    }

    fn restart(&mut self, codec: Codec) -> Result<()> {
        self.decoder = Decoder::new(codec);
        Ok(())
    }

    fn decode(&mut self, data: &[u8], _keyframe: bool) -> Result<Option<Picture>> {
        self.decoder.decode(data)
    }

    fn flush(&mut self) {
        self.decoder.flush();
    }

    fn size(picture: &Picture) -> (u32, u32) {
        picture.size
    }

    fn present(
        &mut self,
        window: (u32, u32),
        picture: Option<&Picture>,
        overlays: &[&overlay::Image],
    ) -> Result<Option<Duration>> {
        // The render thread has no pool of its own, so Metal's autoreleased objects, the
        // drawable among them, would pile up until the session ends.
        autoreleasepool(|_| self.draw(window, picture, overlays))
    }

    fn presented(&mut self, shown: Shown) {
        let Some(id) = self.last_drawable.take() else {
            return;
        };
        if self.on_the_way.len() == Self::KEPT {
            self.on_the_way.pop_front();
        }
        if self.aim.is_some() {
            self.layers.refreshed.refreshes().pacer.awaits_report();
        }
        self.on_the_way.push_back((id, shown, self.aim));
    }

    fn collect(&mut self, clock: &SessionClock, stats: &mut Stats) {
        let mut reports = self
            .reports
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Read together, so the time since each presentation is measured on both clocks at once.
        let (now_us, now_s) = (clock.now_us(), CACurrentMediaTime());
        while let Some((id, shown, aim)) = self.on_the_way.front() {
            let Some(screen_time) = reports.screen_time(*id) else {
                break;
            };
            reports.drawables.remove(id);
            if let Some((at, how)) = screen_time {
                // An estimate can lie a refresh ahead of now.
                let ago_us = ((now_s - at) * 1e6) as i64;
                stats.displayed(shown, now_us.saturating_add_signed(-ago_us), how);
                // An estimate says when the picture should have shown, not whether it did.
                if let (Some(aim), ScreenTime::Reported) = (aim, how) {
                    self.layers.refreshed.refreshes().pacer.shown(*aim, at);
                }
            }
            self.on_the_way.pop_front();
        }
        // Drawables that only redrew the last picture, for a resize or the overlay, and frames
        // given up on, are not waited for.
        reports
            .drawables
            .retain(|id, _| self.on_the_way.iter().any(|(timed, ..)| timed == id));
    }

    fn refresh_hz(&self) -> Option<f64> {
        self.layers.refresh_hz
    }
}

/// The overlay and the session menu.
pub const OVERLAY_LAYERS: usize = 2;

/// A layer for a drawing over the video, hidden until there is one.
pub fn overlay_layer() -> Retained<CALayer> {
    let layer = CALayer::new();
    layer.setHidden(true);
    layer
}

/// What changes in one overlay layer.
enum Change {
    Hide,
    Opacity(f32),
    Show {
        pixels: Vec<u8>,
        size: (u32, u32),
        at: (i32, i32),
        scale: f64,
        opacity: f32,
    },
}

impl Change {
    fn apply(self, layer: &CALayer) {
        match self {
            Self::Hide => {
                layer.setHidden(true);
                // SAFETY: no contents is valid.
                unsafe { layer.setContents(None) };
            }
            Self::Opacity(opacity) => layer.setOpacity(opacity),
            Self::Show {
                pixels,
                size,
                at,
                scale,
                opacity,
            } => {
                let Some(bitmap) = bitmap(&pixels, size) else {
                    warn!(
                        "the overlay's {}x{} drawing made no CGImage",
                        size.0, size.1
                    );
                    layer.setHidden(true);
                    return;
                };
                // The video layer is flipped, so y counts down from the top.
                layer.setContentsScale(scale);
                layer.setFrame(CGRect::new(
                    CGPoint::new(f64::from(at.0) / scale, f64::from(at.1) / scale),
                    CGSize::new(f64::from(size.0) / scale, f64::from(size.1) / scale),
                ));
                let contents: &CFType = &bitmap;
                // SAFETY: a layer's contents may be a CGImage.
                unsafe { layer.setContents(Some(contents.as_ref())) };
                layer.setOpacity(opacity);
                layer.setHidden(false);
            }
        }
    }
}

/// A CGImage of premultiplied RGBA `pixels`, `size` pixels wide and high.
fn bitmap(pixels: &[u8], (width, height): (u32, u32)) -> Option<CFRetained<CGImage>> {
    // SAFETY: the name is a constant CoreGraphics defines.
    let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
    let provider = CGDataProvider::with_cf_data(Some(&CFData::from_bytes(pixels)))?;
    // SAFETY: the provider holds height rows of width RGBA pixels, and a null decode array means
    // none.
    unsafe {
        CGImage::new(
            width as usize,
            height as usize,
            8,
            32,
            width as usize * 4,
            Some(&space),
            CGBitmapInfo(CGImageAlphaInfo::PremultipliedLast.0),
            Some(&provider),
            std::ptr::null(),
            false,
            CGColorRenderingIntent::RenderingIntentDefault,
        )
    }
}
