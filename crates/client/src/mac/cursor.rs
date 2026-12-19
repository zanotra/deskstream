//! The host's pointer as this Mac's cursor, and where the cursor shows in the session view.

use std::ptr::{self, NonNull};

use deskstream_proto::control::CursorImage;
use objc2::AllocAnyThread;
use objc2::rc::Retained;
use objc2_app_kit::{NSBitmapFormat, NSBitmapImageRep, NSCursor, NSDeviceRGBColorSpace, NSImage};
use objc2_foundation::{NSPoint, NSRect, NSSize};

/// The host's pointer as a cursor at `factor` window pixels per pointer pixel, on a display of
/// `backing` pixels per point.
pub fn cursor(image: &CursorImage, factor: f64, backing: f64) -> Option<Retained<NSCursor>> {
    let scaled = image.scaled(factor);
    let (width, height) = (usize::from(scaled.width), usize::from(scaled.height));
    if width == 0 || height == 0 || scaled.rgba.len() != width * height * 4 {
        return None;
    }
    // SAFETY: null planes make the rep allocate its own buffer of the size given, which is then
    // filled row by row from the image; the colour space name is a framework constant.
    let rep = unsafe {
        let rep = NSBitmapImageRep::initWithBitmapDataPlanes_pixelsWide_pixelsHigh_bitsPerSample_samplesPerPixel_hasAlpha_isPlanar_colorSpaceName_bitmapFormat_bytesPerRow_bitsPerPixel(
            NSBitmapImageRep::alloc(),
            ptr::null_mut(),
            width as isize,
            height as isize,
            8,
            4,
            true,
            false,
            NSDeviceRGBColorSpace,
            NSBitmapFormat::AlphaNonpremultiplied,
            (width * 4) as isize,
            32,
        )?;
        let pixels = NonNull::new(rep.bitmapData())?;
        ptr::copy_nonoverlapping(scaled.rgba.as_ptr(), pixels.as_ptr(), scaled.rgba.len());
        rep
    };
    let points = NSSize::new(width as f64 / backing, height as f64 / backing);
    rep.setSize(points);
    let picture = NSImage::initWithSize(NSImage::alloc(), points);
    picture.addRepresentation(&rep);
    let hot = NSPoint::new(
        f64::from(scaled.hot_x) / backing,
        f64::from(scaled.hot_y) / backing,
    );
    Some(NSCursor::initWithImage_hotSpot(
        NSCursor::alloc(),
        &picture,
        hot,
    ))
}

/// A cursor that shows nothing, for when the host hides its pointer.
pub fn invisible_cursor() -> Retained<NSCursor> {
    let clear = CursorImage {
        width: 1,
        height: 1,
        hot_x: 0,
        hot_y: 0,
        rgba: vec![0; 4],
    };
    cursor(&clear, 1.0, 1.0).unwrap_or_else(NSCursor::arrowCursor)
}

/// The parts of `outer` outside `hole`: up to four rectangles, above, below and to each side.
pub fn around(outer: NSRect, hole: NSRect) -> Vec<NSRect> {
    let (left, top) = (outer.origin.x, outer.origin.y);
    let (right, bottom) = (left + outer.size.width, top + outer.size.height);
    let hole_left = hole.origin.x.clamp(left, right);
    let hole_right = (hole.origin.x + hole.size.width).clamp(left, right);
    let hole_top = hole.origin.y.clamp(top, bottom);
    let hole_bottom = (hole.origin.y + hole.size.height).clamp(top, bottom);
    let rect = |x0: f64, y0: f64, x1: f64, y1: f64| {
        NSRect::new(NSPoint::new(x0, y0), NSSize::new(x1 - x0, y1 - y0))
    };
    [
        rect(left, top, right, hole_top),
        rect(left, hole_bottom, right, bottom),
        rect(left, hole_top, hole_left, hole_bottom),
        rect(hole_right, hole_top, right, hole_bottom),
    ]
    .into_iter()
    .filter(|part| part.size.width > 0.0 && part.size.height > 0.0)
    .collect()
}
