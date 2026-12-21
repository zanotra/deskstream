//! Software text shared by the launcher and session overlay.

use std::collections::HashMap;

use swash::scale::{Render, ScaleContext, Source};
use swash::shape::ShapeContext;
use swash::zeno::{Format, Vector};
use tiny_skia::{Pixmap, PremultipliedColorU8};

mod fonts;
pub use fonts::{Face, check_system_fonts};

/// A line of shaped glyphs: each glyph and its pen position from the line's start.
pub struct Run {
    face: Face,
    size: f32,
    glyphs: Vec<(u16, f32)>,
    pub width: f32,
    pub cap_height: f32,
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

/// Each window owns its glyph masks and releases them on close.
pub struct TextEngine {
    shaper: ShapeContext,
    scaler: ScaleContext,
    masks: HashMap<GlyphKey, Option<Mask>>,
}

impl Default for TextEngine {
    fn default() -> Self {
        Self {
            shaper: ShapeContext::new(),
            scaler: ScaleContext::new(),
            masks: HashMap::new(),
        }
    }
}

impl TextEngine {
    /// Shapes `text` in `face` at `size` pixels, kerning included.
    pub fn shape(&mut self, face: Face, size: f32, text: &str) -> Run {
        let font = face.font();
        let size = face.pixels(size);
        let mut shaper = self
            .shaper
            .builder(font.face)
            .normalized_coords(&font.coords)
            .size(size)
            .build();
        let cap_height = shaper.metrics().cap_height;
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
            // Older fonts may omit the cap height in OS/2.
            cap_height: if cap_height > 0. {
                cap_height
            } else {
                size * 0.7
            },
        }
    }

    /// Draws `run` with its pen starting at `x` on the `baseline`, in `0xRRGGBB`.
    pub fn draw(&mut self, pixmap: &mut Pixmap, run: &Run, x: f32, baseline: f32, color: u32) {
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
            if self.masks.len() >= 4096 {
                self.masks.clear();
            }
            let scaler = &mut self.scaler;
            let mask = self.masks.entry(key).or_insert_with(|| {
                let font = run.face.font();
                let mut scaler = scaler
                    .builder(font.face)
                    .normalized_coords(&font.coords)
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
fn blend(pixmap: &mut Pixmap, mask: &Mask, left: i32, top: i32, color: u32) {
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
            let alpha = u32::from(mask.alpha[(row * mask.width as i32 + column) as usize]);
            if alpha == 0 {
                continue;
            }
            let index = (y * width + x) as usize;
            let under = pixels[index];
            let over = |source: u8, below: u8| {
                ((u32::from(source) * alpha + u32::from(below) * (255 - alpha)) / 255) as u8
            };
            let mixed = PremultipliedColorU8::from_rgba(
                over((color >> 16) as u8, under.red()),
                over((color >> 8) as u8, under.green()),
                over(color as u8, under.blue()),
                (alpha + u32::from(under.alpha()) * (255 - alpha) / 255) as u8,
            );
            if let Some(mixed) = mixed {
                pixels[index] = mixed;
            }
        }
    }
}

impl TextEngine {
    pub fn width(&mut self, face: Face, size: f32, text: &str) -> f32 {
        self.shape(face, size, text).width
    }
    pub fn fit(&mut self, face: Face, size: f32, text: &str, width: f32) -> usize {
        let mut lo = 0;
        let mut hi = text.len();
        while lo < hi {
            let mid = text.ceil_char_boundary((lo + hi).div_ceil(2));
            if self.width(face, size, &text[..mid]) <= width {
                lo = mid;
            } else {
                hi = text.floor_char_boundary(mid - 1);
            }
        }
        lo
    }
    pub fn elide(&mut self, face: Face, size: f32, text: &str, width: f32) -> Run {
        let full = self.shape(face, size, text);
        if full.width <= width {
            return full;
        }
        let dots = self.width(face, size, "...");
        if dots > width {
            return self.shape(face, size, "");
        }
        let end = self.fit(face, size, text, width - dots);
        self.shape(face, size, &format!("{}...", &text[..end]))
    }
    pub fn wrap<'a>(
        &mut self,
        face: Face,
        size: f32,
        mut text: &'a str,
        width: f32,
    ) -> Vec<&'a str> {
        let mut lines = Vec::new();
        while !text.is_empty() {
            let line = text.split_once('\n').map_or(text, |(first, _)| first);
            if line.is_empty() {
                text = &text[1..];
                continue;
            }
            if self.width(face, size, line) <= width {
                lines.push(line);
                text = text[line.len()..].trim_start();
                continue;
            }
            let mut end = self
                .fit(face, size, line, width)
                .max(line.ceil_char_boundary(1));
            if end < text.len()
                && !text[end..].starts_with(char::is_whitespace)
                && let Some(space) = text[..end].rfind(char::is_whitespace)
                && space > 0
            {
                end = space;
            }
            lines.push(&text[..end]);
            text = text[end..].trim_start();
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measurements_follow_the_rendered_face_at_fractional_and_double_scale() {
        check_system_fonts().unwrap();
        let mut text = TextEngine::default();
        for face in [
            Face::Regular,
            Face::Medium,
            Face::SemiBold,
            Face::Mono,
            Face::MonoSemiBold,
        ] {
            let label = "Mac 12.3";
            let width = text.width(face, 14., label);
            for scale in [1., 1.25, 2.] {
                let run = text.shape(face, 14. * scale, label);
                assert!((run.width - width * scale).abs() < 0.1);
                assert!(run.glyphs.iter().all(|g| g.0 != 0));
                let mut pixels = Pixmap::new(320, 64).unwrap();
                text.draw(&mut pixels, &run, 4., 32. + run.cap_height / 2., 0xffffff);
                let ink = |pixel: &PremultipliedColorU8| pixel.alpha() > 0;
                let top = pixels.pixels().iter().position(ink).unwrap() / 320;
                let bottom = pixels.pixels().iter().rposition(ink).unwrap() / 320;
                assert!(
                    ((top + bottom) as f32 / 2. - 32.).abs() < 2.,
                    "{face:?} at {scale}x"
                );
            }
        }
    }
}
