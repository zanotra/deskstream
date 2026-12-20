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
        // Stable font keys let swash reuse its shaping and scaler caches across draws.
        static FONTS: [std::sync::OnceLock<FontRef<'static>>; 5] =
            [const { std::sync::OnceLock::new() }; 5];
        *FONTS[self as usize]
            .get_or_init(|| FontRef::from_index(self.data(), 0).expect("a bundled font"))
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

/// Each window owns its glyph masks and releases them on close.
pub struct TextEngine {
    shaper: ShapeContext,
    scaler: ScaleContext,
    masks: HashMap<GlyphKey, Option<Mask>>,
}

impl TextEngine {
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
            if self.masks.len() >= 4096 {
                self.masks.clear();
            }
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
            let alpha = coverage;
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
impl TextEngine {
    pub fn field_start(&mut self, edit: &super::TextEditState, rect: super::Rect) -> f32 {
        let face = if matches!(edit.field, super::Field::Number(_)) {
            Face::Mono
        } else {
            Face::Regular
        };
        let pen = self.width(face, 14., &edit.text[..edit.cursor]);
        if face == Face::Mono {
            return (rect.right() - 10. - self.width(face, 14., &edit.text))
                .max(rect.x + 10. - (pen - rect.w + 22.).max(0.));
        }
        rect.x + 10. - (pen - rect.w + 22.).max(0.)
    }
}
