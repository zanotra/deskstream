//! Lucide's icons (ISC) for the overlay, from the same path data as the launcher's, stroked in
//! Lucide's 24-unit grid at 2 units.

use svgtypes::{SimplePathSegment, SimplifyingPathParser};
use tiny_skia::{LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};

use super::Color;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Alert,
    Clipboard,
    Mic,
    Monitor,
    Volume,
}

impl Icon {
    fn data(self) -> &'static str {
        match self {
            Self::Alert => {
                "M21.73 18l-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3M12 9v4M12 17h.01"
            }
            Self::Clipboard => {
                "M9 2h6a1 1 0 0 1 1 1v2a1 1 0 0 1-1 1H9a1 1 0 0 1-1-1V3a1 1 0 0 1 1-1zM16 4h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2"
            }
            Self::Mic => {
                "M12 19v3M19 10v2a7 7 0 0 1-14 0v-2M12 2a3 3 0 0 1 3 3v7a3 3 0 0 1-6 0V5a3 3 0 0 1 3-3z"
            }
            Self::Monitor => {
                "M4 3h16a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2zM8 21h8M12 17v4"
            }
            Self::Volume => {
                "M11 4.702a.705.705 0 0 0-1.203-.498L6.413 7.587A1.4 1.4 0 0 1 5.416 8H3a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2.416a1.4 1.4 0 0 1 .997.413l3.383 3.384A.705.705 0 0 0 11 19.298zM16 9a5 5 0 0 1 0 6M19.364 18.364a9 9 0 0 0 0-12.728"
            }
        }
    }

    /// Strokes the icon in a square of `size` pixels whose top left is `(x, y)`.
    pub fn draw(self, pixmap: &mut Pixmap, x: f32, y: f32, size: f32, color: Color) {
        let mut path = PathBuilder::new();
        for segment in SimplifyingPathParser::from(self.data()) {
            // The data above is fixed and parsed by the tests; a bad segment draws nothing.
            let Ok(segment) = segment else { return };
            match segment {
                SimplePathSegment::MoveTo { x, y } => path.move_to(x as f32, y as f32),
                SimplePathSegment::LineTo { x, y } => path.line_to(x as f32, y as f32),
                SimplePathSegment::Quadratic { x1, y1, x, y } => {
                    path.quad_to(x1 as f32, y1 as f32, x as f32, y as f32);
                }
                SimplePathSegment::CurveTo {
                    x1,
                    y1,
                    x2,
                    y2,
                    x,
                    y,
                } => path.cubic_to(
                    x1 as f32, y1 as f32, x2 as f32, y2 as f32, x as f32, y as f32,
                ),
                SimplePathSegment::ClosePath => path.close(),
            }
        }
        let Some(path) = path.finish() else { return };
        let scale = size / 24.0;
        let mut paint = Paint::default();
        paint.set_color_rgba8(color.r, color.g, color.b, color.a);
        paint.anti_alias = true;
        let stroke = Stroke {
            width: 2.0,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pixmap.stroke_path(
            &path,
            &paint,
            &stroke,
            Transform::from_row(scale, 0.0, 0.0, scale, x, y),
            None,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_parses_and_draws() {
        for icon in [
            Icon::Alert,
            Icon::Clipboard,
            Icon::Mic,
            Icon::Monitor,
            Icon::Volume,
        ] {
            assert!(
                SimplifyingPathParser::from(icon.data()).all(|segment| segment.is_ok()),
                "{icon:?}"
            );
            let mut pixmap = Pixmap::new(24, 24).unwrap();
            icon.draw(&mut pixmap, 0.0, 0.0, 24.0, Color::rgb(0xfa, 0xfa, 0xfa));
            assert!(
                pixmap.pixels().iter().any(|pixel| pixel.alpha() > 0),
                "{icon:?} drew nothing"
            );
        }
    }
}
