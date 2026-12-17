//! The overlay's text: the launcher's fonts, shaped and rasterized here, so every client draws
//! the same glyphs as the launcher, which Slint also draws with swash.

use std::collections::HashMap;

use swash::FontRef;
use swash::scale::{Render, ScaleContext, Source};
use swash::shape::ShapeContext;
use swash::zeno::{Format, Vector};
use tiny_skia::{Pixmap, PremultipliedColorU8};

use super::Color;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Face {
    Regular,
    Medium,
    SemiBold,
    Mono,
    MonoSemiBold,
}

impl Face {
    fn data(self) -> &'static [u8] {
        match self {
            Self::Regular => include_bytes!("../../../../assets/fonts/Inter-Regular.ttf"),
            Self::Medium => include_bytes!("../../../../assets/fonts/Inter-Medium.ttf"),
            Self::SemiBold => include_bytes!("../../../../assets/fonts/Inter-SemiBold.ttf"),
            Self::Mono => include_bytes!("../../../../assets/fonts/JetBrainsMono-Regular.ttf"),
            Self::MonoSemiBold => {
                include_bytes!("../../../../assets/fonts/JetBrainsMono-SemiBold.ttf")
            }
        }
    }

    fn font(self) -> FontRef<'static> {
        // The fonts are part of the binary, and the tests read each one.
        FontRef::from_index(self.data(), 0).expect("a bundled font")
    }
}

/// A line of shaped glyphs: each glyph and its pen position from the line's start.
pub struct Run {
    face: Face,
    size: f32,
    glyphs: Vec<(u16, f32)>,
    pub width: f32,
}

/// A glyph's coverage mask, placed against its pen position and baseline.
struct Mask {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    alpha: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct GlyphKey {
    face: Face,
    size_bits: u32,
    glyph: u16,
    /// The pen's position within its pixel, in quarters.
    quarter: u8,
}

/// Shapes and draws text, keeping each glyph it rasterized, so the overlay's next refresh only
/// rasterizes figures it has not drawn before.
pub struct Text {
    shaper: ShapeContext,
    scaler: ScaleContext,
    masks: HashMap<GlyphKey, Option<Mask>>,
}

impl Text {
    pub fn new() -> Self {
        Self {
            shaper: ShapeContext::new(),
            scaler: ScaleContext::new(),
            masks: HashMap::new(),
        }
    }

    /// Shapes `text` in `face` at `size` pixels, kerning included.
    pub fn shape(&mut self, face: Face, size: f32, text: &str) -> Run {
        let mut shaper = self.shaper.builder(face.font()).size(size).build();
        shaper.add_str(text);
        let mut glyphs = Vec::new();
        let mut pen = 0.0;
        shaper.shape_with(|cluster| {
            for glyph in cluster.glyphs {
                glyphs.push((glyph.id, pen + glyph.x));
                pen += glyph.advance;
            }
        });
        Run {
            face,
            size,
            glyphs,
            width: pen,
        }
    }

    /// How far a capital rises above the baseline in `face` at `size` pixels, to centre a line on
    /// its capitals rather than on space kept for accents.
    pub fn cap_height(face: Face, size: f32) -> f32 {
        face.font().metrics(&[]).scale(size).cap_height
    }

    /// Draws `run` with its pen starting at `x` on the `baseline`, in `color`.
    pub fn draw(&mut self, pixmap: &mut Pixmap, run: &Run, x: f32, baseline: f32, color: Color) {
        let baseline = baseline.round() as i32;
        for &(glyph, offset) in &run.glyphs {
            let pen = x + offset;
            let mut whole = pen.floor();
            let mut quarter = ((pen - whole) * 4.0).round() as u8;
            if quarter == 4 {
                whole += 1.0;
                quarter = 0;
            }
            let key = GlyphKey {
                face: run.face,
                size_bits: run.size.to_bits(),
                glyph,
                quarter,
            };
            let scaler = &mut self.scaler;
            let mask = self.masks.entry(key).or_insert_with(|| {
                let mut scaler = scaler
                    .builder(run.face.font())
                    .size(run.size)
                    .hint(true)
                    .build();
                Render::new(&[Source::Outline])
                    .format(Format::Alpha)
                    .offset(Vector::new(f32::from(quarter) / 4.0, 0.0))
                    .render(&mut scaler, glyph)
                    .map(|image| Mask {
                        left: image.placement.left,
                        top: image.placement.top,
                        width: image.placement.width,
                        height: image.placement.height,
                        alpha: image.data,
                    })
            });
            if let Some(mask) = mask {
                blend(
                    pixmap,
                    mask,
                    whole as i32 + mask.left,
                    baseline - mask.top,
                    color,
                );
            }
        }
    }
}

/// Lays `mask` over the pixmap at `(left, top)` in `color`, clipped to the pixmap.
fn blend(pixmap: &mut Pixmap, mask: &Mask, left: i32, top: i32, color: Color) {
    let (width, height) = (pixmap.width() as i32, pixmap.height() as i32);
    let pixels = pixmap.pixels_mut();
    for row in 0..mask.height as i32 {
        let y = top + row;
        if !(0..height).contains(&y) {
            continue;
        }
        for column in 0..mask.width as i32 {
            let x = left + column;
            if !(0..width).contains(&x) {
                continue;
            }
            let coverage = u32::from(mask.alpha[(row * mask.width as i32 + column) as usize]);
            if coverage == 0 {
                continue;
            }
            let alpha = coverage * u32::from(color.a) / 255;
            let index = (y * width + x) as usize;
            let under = pixels[index];
            let over = |source: u8, below: u8| {
                ((u32::from(source) * alpha + u32::from(below) * (255 - alpha)) / 255) as u8
            };
            let mixed = PremultipliedColorU8::from_rgba(
                over(color.r, under.red()),
                over(color.g, under.green()),
                over(color.b, under.blue()),
                (alpha + u32::from(under.alpha()) * (255 - alpha) / 255) as u8,
            );
            if let Some(mixed) = mixed {
                pixels[index] = mixed;
            }
        }
    }
}
