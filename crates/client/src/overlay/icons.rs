//! Lucide's icons (ISC) for the overlay and menu, from the same path data as the launcher's,
//! stroked in Lucide's 24-unit grid at 2 units, and the app's mark.

use svgtypes::{SimplePathSegment, SimplifyingPathParser};
use tiny_skia::{FillRule, LineCap, LineJoin, Paint, Path, PathBuilder, Pixmap, Stroke, Transform};

use super::Color;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    Activity,
    Alert,
    AppWindow,
    Check,
    ChevronDown,
    ChevronUp,
    Clipboard,
    LogOut,
    Maximize,
    Mic,
    Monitor,
    Plus,
    Trash,
    Volume,
}

impl Icon {
    fn data(self) -> &'static str {
        match self {
            Self::Activity => {
                "M22 12h-2.48a2 2 0 0 0-1.93 1.46l-2.35 8.36a.25.25 0 0 1-.48 0L9.24 2.18a.25.25 0 0 0-.48 0l-2.35 8.36A2 2 0 0 1 4.49 12H2"
            }
            Self::Alert => {
                "M21.73 18l-8-14a2 2 0 0 0-3.48 0l-8 14A2 2 0 0 0 4 21h16a2 2 0 0 0 1.73-3M12 9v4M12 17h.01"
            }
            Self::AppWindow => {
                "M4 4h16a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2zM14 4v4M18 4v4M2 8h20"
            }
            Self::Check => "M20 6 9 17l-5-5",
            Self::ChevronDown => "m6 9 6 6 6-6",
            Self::ChevronUp => "m18 15-6-6-6 6",
            Self::Clipboard => {
                "M9 2h6a1 1 0 0 1 1 1v2a1 1 0 0 1-1 1H9a1 1 0 0 1-1-1V3a1 1 0 0 1 1-1zM16 4h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2"
            }
            Self::LogOut => "M16 17l5-5-5-5M21 12H9M9 21H5a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h4",
            Self::Maximize => {
                "M8 3H5a2 2 0 0 0-2 2v3M21 8V5a2 2 0 0 0-2-2h-3M3 16v3a2 2 0 0 0 2 2h3M16 21h3a2 2 0 0 0 2-2v-3"
            }
            Self::Mic => {
                "M12 19v3M19 10v2a7 7 0 0 1-14 0v-2M12 2a3 3 0 0 1 3 3v7a3 3 0 0 1-6 0V5a3 3 0 0 1 3-3z"
            }
            Self::Monitor => {
                "M4 3h16a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2zM8 21h8M12 17v4"
            }
            Self::Plus => "M5 12h14M12 5v14",
            Self::Trash => {
                "M10 11v6M14 11v6M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6M3 6h18M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"
            }
            Self::Volume => {
                "M11 4.702a.705.705 0 0 0-1.203-.498L6.413 7.587A1.4 1.4 0 0 1 5.416 8H3a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2.416a1.4 1.4 0 0 1 .997.413l3.383 3.384A.705.705 0 0 0 11 19.298zM16 9a5 5 0 0 1 0 6M19.364 18.364a9 9 0 0 0 0-12.728"
            }
        }
    }

    /// Strokes the icon in a square of `size` pixels whose top left is `(x, y)`.
    pub fn draw(self, pixmap: &mut Pixmap, x: f32, y: f32, size: f32, color: Color) {
        stroke(pixmap, self.data(), 24.0, 2.0, (x, y, size), color);
    }
}

/// The mark's brackets, from `crates/launcher/ui/icon-small.svg`, which draws the mark for small
/// sizes.
const MARK: &str =
    "M28 12H16a4 4 0 0 0-4 4v24a4 4 0 0 0 4 4h4m16 8h12a4 4 0 0 0 4-4V24a4 4 0 0 0-4-4h-4";

/// The app's mark: two chalk brackets around a green square in a 64-unit grid, fitted to a
/// square of `size` pixels whose top left is `(x, y)`.
pub fn mark(pixmap: &mut Pixmap, x: f32, y: f32, size: f32) {
    // The brackets reach from 8 to 56 with their stroke, so 48 units fill the square.
    let (grid, origin) = (48.0, 8.0);
    let scale = size / grid;
    let place = (x - origin * scale, y - origin * scale, 64.0 * scale);
    stroke(pixmap, MARK, 64.0, 8.0, place, super::FG);
    if let Some(square) = super::rounded(24.0, 24.0, 16.0, 16.0, 4.0) {
        pixmap.fill_path(
            &square,
            &paint(super::OK),
            FillRule::Winding,
            Transform::from_row(place.2 / 64.0, 0.0, 0.0, place.2 / 64.0, place.0, place.1),
            None,
        );
    }
}

fn paint(color: Color) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color_rgba8(color.r, color.g, color.b, color.a);
    paint.anti_alias = true;
    paint
}

/// Strokes path `data` drawn in a `grid` units square at `width` units, scaled into the square
/// `(x, y, size)` in pixels.
fn stroke(
    pixmap: &mut Pixmap,
    data: &str,
    grid: f32,
    width: f32,
    (x, y, size): (f32, f32, f32),
    color: Color,
) {
    let Some(path) = parse(data) else { return };
    let scale = size / grid;
    let stroke = Stroke {
        width,
        line_cap: LineCap::Round,
        line_join: LineJoin::Round,
        ..Stroke::default()
    };
    pixmap.stroke_path(
        &path,
        &paint(color),
        &stroke,
        Transform::from_row(scale, 0.0, 0.0, scale, x, y),
        None,
    );
}

fn parse(data: &str) -> Option<Path> {
    let mut path = PathBuilder::new();
    for segment in SimplifyingPathParser::from(data) {
        // The data above is fixed and parsed by the tests; a bad segment draws nothing.
        let Ok(segment) = segment else { return None };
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
    path.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_icon_parses_and_draws() {
        for icon in [
            Icon::Activity,
            Icon::Alert,
            Icon::Check,
            Icon::ChevronDown,
            Icon::ChevronUp,
            Icon::Clipboard,
            Icon::LogOut,
            Icon::Maximize,
            Icon::Mic,
            Icon::Monitor,
            Icon::Plus,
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
        assert!(SimplifyingPathParser::from(MARK).all(|segment| segment.is_ok()));
    }
}
