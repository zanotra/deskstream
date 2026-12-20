//! Watches the Mac's pointer and reports its shape, so the client can draw the pointer itself
//! and it moves at the client's speed instead of waiting for video.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use deskstream_net::CursorSink;
use deskstream_proto::control::{CursorImage, MAX_CURSOR_SIDE};
use objc2::rc::{Retained, autoreleasepool};
use objc2_app_kit::NSCursor;
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGColorSpace, CGContext, CGImageAlphaInfo, CGImageByteOrderInfo,
    kCGColorSpaceSRGB,
};
use objc2_foundation::{NSPoint, NSRect};
use tracing::{debug, warn};

use crate::cursor_image;

const POLL: Duration = Duration::from_millis(8);

unsafe extern "C-unwind" {
    /// Changes whenever any app sets a pointer. Private, but stable for years and used by other
    /// remote desktops; if it stopped changing, shapes would only stop updating.
    fn CGSCurrentCursorSeed() -> i32;
}

/// The pointer of whichever app is in front. Deprecated without a replacement, and documented
/// to return nil in some future macOS, when the host falls back to drawing the pointer into
/// the video.
#[allow(deprecated)]
fn system_cursor() -> Option<Retained<NSCursor>> {
    NSCursor::currentSystemCursor()
}

pub struct CursorMonitor {
    stop: Arc<AtomicBool>,
    /// Video pixels per point, as `f64` bits, which changes with the display streamed.
    scale: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl CursorMonitor {
    /// Starts reporting the pointer to `sink`, drawn at `scale` video pixels per point. None
    /// when this macOS does not tell other apps its pointer.
    pub fn start(scale: f64, sink: CursorSink) -> Option<Self> {
        system_cursor()?;
        let stop = Arc::new(AtomicBool::new(false));
        let scale = Arc::new(AtomicU64::new(scale.to_bits()));
        let (stopped, scaled) = (Arc::clone(&stop), Arc::clone(&scale));
        let thread = std::thread::Builder::new()
            .name("deskstream-cursor".into())
            .spawn(move || watch(&scaled, &sink, &stopped))
            .inspect_err(|error| warn!(%error, "could not start watching the pointer"))
            .ok()?;
        Some(Self {
            stop,
            scale,
            thread: Some(thread),
        })
    }

    /// Draws the pointer at `scale` video pixels per point from now on, sending it again.
    pub fn set_scale(&self, scale: f64) {
        if self.scale.swap(scale.to_bits(), Ordering::AcqRel) != scale.to_bits()
            && let Some(thread) = &self.thread
        {
            thread.thread().unpark();
        }
    }
}

impl Drop for CursorMonitor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            // A panicked watcher has already stopped reporting; nothing else depends on it.
            let _ = thread.join();
        }
    }
}

fn watch(scale: &AtomicU64, sink: &CursorSink, stop: &AtomicBool) {
    let mut drawn = None;
    let mut changed = Instant::now();
    while !stop.load(Ordering::Acquire) {
        // SAFETY: takes no arguments and only reads a counter.
        let current = (
            unsafe { CGSCurrentCursorSeed() },
            scale.load(Ordering::Acquire),
        );
        if drawn != Some(current) {
            match autoreleasepool(|_| read(f64::from_bits(current.1))) {
                Some(image) => {
                    sink.update(image);
                    drawn = Some(current);
                    changed = Instant::now();
                }
                // Left unrecorded, so the next poll tries again.
                None => debug!("the system pointer was not available"),
            }
        }
        // After a second of inactivity, ramp up to 50 ms over the next second.
        let idle = changed.elapsed().as_secs_f64() - 1.0;
        std::thread::park_timeout(POLL + Duration::from_millis(42).mul_f64(idle.clamp(0.0, 1.0)));
    }
}

/// The pointer as the client should draw it: Some(None) while it is hidden, None when macOS
/// did not say.
fn read(scale: f64) -> Option<Option<CursorImage>> {
    let cursor = system_cursor()?;
    let image = cursor.image();
    let size = image.size();
    let hot = cursor.hotSpot();
    let side = |points: f64| {
        (points * scale)
            .round()
            .clamp(1.0, f64::from(MAX_CURSOR_SIDE))
    };
    let (width, height) = (side(size.width) as usize, side(size.height) as usize);

    let mut rect = NSRect::new(NSPoint::new(0.0, 0.0), size);
    // SAFETY: `rect` is a valid in-out rectangle; no context or hints.
    let picture = unsafe { image.CGImageForProposedRect_context_hints(&mut rect, None, None) }?;
    // SAFETY: framework constant.
    let space = CGColorSpace::with_name(Some(unsafe { kCGColorSpaceSRGB }))?;
    let mut rgba = vec![0u8; width * height * 4];
    // SAFETY: `rgba` holds `height` rows of `width * 4` bytes and outlives the context, which
    // is dropped before it is read.
    let context = unsafe {
        CGBitmapContextCreate(
            rgba.as_mut_ptr().cast(),
            width,
            height,
            8,
            width * 4,
            Some(&space),
            CGImageAlphaInfo::PremultipliedLast.0 | CGImageByteOrderInfo::Order32Big.0,
        )
    }?;
    CGContext::draw_image(
        Some(&context),
        CGRect::new(
            CGPoint::new(0.0, 0.0),
            CGSize::new(width as f64, height as f64),
        ),
        Some(&picture),
    );
    drop(context);
    // The hotspot counts from the top left, like the rows Core Graphics wrote. It scales by the
    // size actually reached, which the cap may have held back.
    let hot = (
        (hot.x * width as f64 / size.width).round().max(0.0) as u16,
        (hot.y * height as f64 / size.height).round().max(0.0) as u16,
    );
    Some(cursor_image::from_premultiplied(
        width as u16,
        height as u16,
        hot,
        rgba,
    ))
}
