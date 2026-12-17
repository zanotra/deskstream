//! Decoding with VideoToolbox and presenting through the window's CAMetalLayer, for the shared
//! render loop. Each drawable reports when it reached the screen, which times the display stage.
//! Some displays, such as the virtual displays tested, report no time; until one does, the time is
//! estimated as the window display's first refresh after the GPU finished the drawable.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use block2::RcBlock;
use dispatch2::{DispatchQueue, MainThreadBound};
use macstream_net::SessionClock;
use macstream_proto::control::Codec;
use objc2::MainThreadMarker;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_core_foundation::{CGRect, CGSize};
use objc2_foundation::NSString;
use objc2_metal::{MTLCommandBuffer, MTLCommandQueue, MTLDrawable};
use objc2_quartz_core::{
    CACurrentMediaTime, CAMetalDrawable, CAMetalLayer, CATextLayer, CATransaction,
};

use tracing::info;

use super::convert::{Converter, Device};
use super::decoder::{Decoder, Picture};
use crate::refresh::Refreshes;
use crate::render::Pipeline;
use crate::settings::Corner;
use crate::stats::{ScreenTime, Shown, Stats};

/// The window's layers, which the window makes on the main thread and the render thread draws
/// into.
pub struct Layers {
    pub video: Retained<CAMetalLayer>,
    pub overlay: Arc<MainThreadBound<Retained<CATextLayer>>>,
    /// The display's refresh rate as macOS reports it.
    pub refresh_hz: Option<f64>,
    pub refreshed: Arc<Refreshed>,
}

/// The last refresh of the window's display, which its display link reports on the main thread.
#[derive(Default)]
pub struct Refreshed(Mutex<Option<Refreshes>>);

impl Refreshed {
    /// Records a refresh that began at `at`, with the next due at `next`, in host seconds.
    pub fn record(&self, at: f64, next: f64) {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Refreshes {
            at,
            period: next - at,
        });
    }

    fn latest(&self) -> Option<Refreshes> {
        *self
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

// SAFETY: Core Animation lets a render thread take and present a CAMetalLayer's drawables and
// set its drawable size; everything else on it happens on the main thread before it moves. The
// overlay is only touched on the main thread through its MainThreadBound.
unsafe impl Send for Layers {}

/// The overlay's height per line, width per character (Menlo's advance at 12 points) and margin,
/// in points.
const LINE: f64 = 15.0;
const COLUMN: f64 = 7.2;
const MARGIN: f64 = 8.0;

pub struct MacPipeline {
    decoder: Decoder,
    converter: Converter,
    layers: Layers,
    drawable_size: (u32, u32),
    corner: Corner,
    /// The overlay's text and the window size it was placed for, while it shows.
    overlay_shown: Option<(String, (u32, u32))>,
    /// The drawable each frame went out in, oldest first, until the screen shows it.
    on_the_way: VecDeque<(u64, Shown)>,
    reports: Arc<Mutex<Reports>>,
    last_drawable: Option<u64>,
    /// Drawables committed for presenting.
    presents: u64,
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

    /// Puts the overlay in `corner`.
    pub fn new(device: &Device, layers: Layers, codec: Codec, corner: Corner) -> Result<Self> {
        Ok(Self {
            decoder: Decoder::new(codec),
            converter: Converter::new(device)?,
            layers,
            drawable_size: (0, 0),
            corner,
            overlay_shown: None,
            on_the_way: VecDeque::with_capacity(Self::KEPT),
            reports: Arc::default(),
            last_drawable: None,
            presents: 0,
        })
    }

    /// Shows `text` in the overlay's corner of a window of `window` pixels, or hides it, on the
    /// main thread.
    fn show_overlay(&mut self, window: (u32, u32), text: Option<&str>) {
        let shown = text.map(|text| (text, window));
        if self
            .overlay_shown
            .as_ref()
            .map(|(text, at)| (text.as_str(), *at))
            == shown
        {
            return;
        }
        self.overlay_shown = shown.map(|(text, at)| (text.to_owned(), at));
        let overlay = Arc::clone(&self.layers.overlay);
        let text = text.map(str::to_owned);
        let corner = self.corner;
        DispatchQueue::main().exec_async(move || {
            let Some(mtm) = MainThreadMarker::new() else {
                return;
            };
            let layer = overlay.get(mtm);
            CATransaction::begin();
            // Without this the text fades between values.
            CATransaction::setDisableActions(true);
            match &text {
                Some(text) => {
                    let lines = text.lines().count() as f64;
                    let columns = text.lines().map(|line| line.chars().count()).max();
                    let mut frame = layer.frame();
                    frame.size.height = lines * LINE + MARGIN;
                    frame.size.width = columns.unwrap_or(0) as f64 * COLUMN + MARGIN;
                    // The video layer is flipped, so y counts down from the top.
                    if let Some(window) = layer.superlayer() {
                        let bounds = window.bounds();
                        frame.origin.x = match corner {
                            Corner::TopLeft | Corner::BottomLeft => MARGIN,
                            Corner::TopRight | Corner::BottomRight => {
                                (bounds.size.width - frame.size.width - MARGIN).max(0.0)
                            }
                        };
                        frame.origin.y = match corner {
                            Corner::TopLeft | Corner::TopRight => MARGIN,
                            Corner::BottomLeft | Corner::BottomRight => {
                                (bounds.size.height - frame.size.height - MARGIN).max(0.0)
                            }
                        };
                    }
                    layer.setFrame(frame);
                    // SAFETY: a text layer takes an NSString.
                    unsafe { layer.setString(Some(&NSString::from_str(text))) };
                    layer.setHidden(false);
                }
                None => layer.setHidden(true),
            }
            CATransaction::commit();
        });
    }

    /// Draws and shows a picture; `present` without the pool.
    fn draw(
        &mut self,
        window: (u32, u32),
        picture: Option<&Picture>,
        overlay: Option<&str>,
    ) -> Result<bool> {
        self.show_overlay(window, overlay);
        if window.0 == 0 || window.1 == 0 {
            return Ok(false);
        }
        if window != self.drawable_size {
            self.layers.video.setDrawableSize(CGSize {
                width: f64::from(window.0),
                height: f64::from(window.1),
            });
            self.drawable_size = window;
        }
        let Some(picture) = picture else {
            return Ok(false);
        };
        // None after a second without a free drawable, as while the window is hidden.
        let Some(drawable) = self.layers.video.nextDrawable() else {
            return Ok(false);
        };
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
                reports
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .finished(id, ended, refreshes);
            },
        );
        let reports = Arc::clone(&self.reports);
        let report = RcBlock::new(
            move |drawable: std::ptr::NonNull<ProtocolObject<dyn MTLDrawable>>| {
                // SAFETY: the drawable is alive for the handler's call.
                let drawable = unsafe { drawable.as_ref() };
                reports
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .reached(drawable.drawableID() as u64, drawable.presentedTime());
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
        Ok(true)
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
        overlay: Option<&str>,
    ) -> Result<bool> {
        // The render thread has no pool of its own, so Metal's autoreleased objects, the
        // drawable among them, would pile up until the session ends.
        autoreleasepool(|_| self.draw(window, picture, overlay))
    }

    fn presented(&mut self, shown: Shown) {
        let Some(id) = self.last_drawable.take() else {
            return;
        };
        if self.on_the_way.len() == Self::KEPT {
            self.on_the_way.pop_front();
        }
        self.on_the_way.push_back((id, shown));
    }

    fn collect(&mut self, clock: &SessionClock, stats: &mut Stats) {
        let mut reports = self
            .reports
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Read together, so the time since each presentation is measured on both clocks at once.
        let (now_us, now_s) = (clock.now_us(), CACurrentMediaTime());
        while let Some((id, shown)) = self.on_the_way.front() {
            let Some(screen_time) = reports.screen_time(*id) else {
                break;
            };
            reports.drawables.remove(id);
            if let Some((at, how)) = screen_time {
                // An estimate can lie a refresh ahead of now.
                let ago_us = ((now_s - at) * 1e6) as i64;
                stats.displayed(shown, now_us.saturating_add_signed(-ago_us), how);
            }
            self.on_the_way.pop_front();
        }
        // Drawables that only redrew the last picture, for a resize or the overlay, and frames
        // given up on, are not waited for.
        reports
            .drawables
            .retain(|id, _| self.on_the_way.iter().any(|(timed, _)| timed == id));
    }

    fn refresh_hz(&self) -> Option<f64> {
        self.layers.refresh_hz
    }
}

/// The overlay's layer: monospaced white text on translucent black, placed in its corner of a
/// layer with flipped geometry when shown, hidden until then.
pub fn overlay_layer(scale: f64) -> Retained<CATextLayer> {
    let layer = CATextLayer::new();
    // SAFETY: a text layer takes a font name as its font.
    unsafe {
        layer.setFont(Some(&objc2_core_foundation::CFString::from_static_str(
            "Menlo",
        )))
    };
    layer.setFontSize(12.0);
    layer.setForegroundColor(Some(&objc2_core_graphics::CGColor::new_generic_gray(
        1.0, 1.0,
    )));
    layer.setBackgroundColor(Some(&objc2_core_graphics::CGColor::new_generic_gray(
        0.0, 0.6,
    )));
    layer.setContentsScale(scale);
    layer.setFrame(CGRect::new(
        objc2_core_foundation::CGPoint::new(MARGIN, MARGIN),
        CGSize::new(420.0, LINE),
    ));
    layer.setHidden(true);
    layer
}
