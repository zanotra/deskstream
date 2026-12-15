use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGDisplayCopyDisplayMode, CGDisplayMode, CGMainDisplayID,
};

#[derive(Clone, Copy, Debug)]
pub struct Display {
    pub id: CGDirectDisplayID,
    /// The display's backing size in pixels, twice the points on a Retina display.
    pub pixels: (u32, u32),
    pub refresh_hz: f64,
}

pub fn main_display() -> Display {
    let id = CGMainDisplayID();
    let bounds = CGDisplayBounds(id);
    let mode = CGDisplayCopyDisplayMode(id);
    let mode = mode.as_deref();
    let (mut width, mut height) = (
        CGDisplayMode::pixel_width(mode) as u32,
        CGDisplayMode::pixel_height(mode) as u32,
    );
    if width == 0 || height == 0 {
        (width, height) = (bounds.size.width as u32, bounds.size.height as u32);
    }
    Display {
        id,
        pixels: (width, height),
        refresh_hz: CGDisplayMode::refresh_rate(mode),
    }
}
