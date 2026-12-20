use super::icons::{paint, parse};
use super::view::Interaction;
use super::*;
use tiny_skia::{FillRule, LineCap, LineJoin, PathBuilder, Pixmap, Stroke, Transform};

#[derive(Clone, Copy, Debug)]
pub(super) struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}
impl Rect {
    pub fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }
    pub fn contains(self, x: f32, y: f32) -> bool {
        (self.x..self.x + self.w).contains(&x) && (self.y..self.y + self.h).contains(&y)
    }
    pub fn inset(self, d: f32) -> Self {
        Self::new(self.x + d, self.y + d, self.w - 2. * d, self.h - 2. * d)
    }
    pub fn cy(self) -> f32 {
        self.y + self.h / 2.
    }
    pub fn right(self) -> f32 {
        self.x + self.w
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Style {
    Primary,
    Normal,
    Danger,
    Disabled,
}

pub(super) struct Frame<'a> {
    pub pixels: &'a mut Pixmap,
    pub text: &'a mut TextEngine,
    pub s: &'a ViewState,
    pub input: &'a Interaction,
    pub p: Palette,
    pub hits: Vec<HitBox>,
    pub w: f32,
    pub h: f32,
    pub scale: f32,
    pub x: f32,
    pub room: f32,
    pub bottom: f32,
    pub spinning: bool,
    pub fixed: bool,
    angle: f32,
}

impl<'a> Frame<'a> {
    pub fn new(
        pixels: &'a mut Pixmap,
        text: &'a mut TextEngine,
        s: &'a ViewState,
        input: &'a Interaction,
        scale: f32,
        angle: f32,
    ) -> Self {
        let w = pixels.width() as f32 / scale;
        let h = pixels.height() as f32 / scale;
        let room = w.min(640.) - 32.;
        let p = Palette::for_light(s.light_theme);
        pixels.fill(tiny_skia::Color::from_rgba8(
            (p.bg >> 16) as u8,
            (p.bg >> 8) as u8,
            p.bg as u8,
            255,
        ));
        let footer = matches!(s.page, Page::Hosts | Page::Settings)
            || s.page == Page::Setup && s.setup_step != SetupStep::Role;
        Self {
            pixels,
            text,
            s,
            input,
            p,
            hits: Vec::new(),
            w,
            h,
            scale,
            x: (w - room) / 2.,
            room,
            bottom: h - if footer { 56. } else { 0. },
            spinning: false,
            fixed: false,
            angle,
        }
    }
    pub fn rect(&mut self, r: Rect, radius: f32, c: Color) {
        if r.y > self.h || r.y + r.h < 0. || r.h <= 0. || r.w <= 0. {
            return;
        }
        if let Some(path) = rounded(r.x, r.y, r.w, r.h, radius) {
            self.pixels.fill_path(
                &path,
                &paint(c),
                FillRule::Winding,
                Transform::from_scale(self.scale, self.scale),
                None,
            );
        }
    }
    pub fn panel(&mut self, r: Rect, radius: f32, border: Color, bg: Color) {
        self.rect(r, radius, border);
        self.rect(r.inset(1.), radius - 1., bg);
    }
    pub fn rule(&mut self, y: f32) {
        self.rect(Rect::new(self.x, y, self.room, 1.), 0., self.p.border);
    }
    pub fn path(
        &mut self,
        data: &str,
        origin: (f32, f32),
        unit: f32,
        width: f32,
        c: Color,
        angle: f32,
    ) {
        let Some(path) = parse(data) else { return };
        let (sin, cos) = angle.sin_cos();
        let k = unit * self.scale;
        let x = origin.0 * self.scale + 12. * k * (1. - cos + sin);
        let y = origin.1 * self.scale + 12. * k * (1. - cos - sin);
        let transform = Transform::from_row(k * cos, k * sin, -k * sin, k * cos, x, y);
        if width == 0. {
            self.pixels
                .fill_path(&path, &paint(c), FillRule::Winding, transform, None);
        } else {
            self.pixels.stroke_path(
                &path,
                &paint(c),
                &Stroke {
                    width,
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..Default::default()
                },
                transform,
                None,
            );
        }
    }
    pub fn icon(&mut self, g: Glyph, x: f32, cy: f32, size: f32, c: Color) {
        let y = cy - size / 2.;
        if g == Glyph::None || y + size < 0. || y > self.h {
            return;
        }
        let angle = if g == Glyph::Loader {
            self.spinning |= y + size > 40. && y < self.bottom;
            self.angle
        } else {
            0.
        };
        self.path(
            g.data(),
            (x, y),
            size / 24.,
            if size >= 20. { 36. / size } else { 2. },
            c,
            angle,
        );
    }
    pub fn line(
        &mut self,
        position: (f32, f32),
        width: f32,
        t: &str,
        face: Face,
        size: f32,
        c: Color,
    ) {
        let (x, y) = position;
        if y < -size || y > self.h + size || width <= 0. {
            return;
        }
        let size = size * self.scale;
        let run = self.text.elide(face, size, t, width * self.scale);
        self.text.draw(
            self.pixels,
            &run,
            x * self.scale,
            y * self.scale + TextEngine::cap_height(face, size) / 2.,
            c,
        );
    }
    pub fn center(&mut self, r: Rect, t: &str, face: Face, size: f32, c: Color) {
        let dx = ((r.w - self.text.width(face, size, t)) / 2.).max(0.);
        self.line((r.x + dx, r.cy()), r.w, t, face, size, c);
    }
    pub fn paragraph(&mut self, x: f32, y: f32, w: f32, t: &str, size: f32, c: Color) -> f32 {
        let mut top = y;
        for line in self.text.wrap(Face::Regular, size, t, w) {
            self.line((x, top + (size + 4.) / 2.), w, line, Face::Regular, size, c);
            top += size + 4.;
        }
        top
    }
    pub fn hit(&mut self, r: Rect, id: impl Into<FocusId>) -> bool {
        let id = id.into();
        let hover = self.input.hover.as_ref() == Some(&id);
        self.hits.push(HitBox {
            id,
            rect: r,
            fixed: self.fixed,
        });
        hover
    }
    pub fn tool(&mut self, x: f32, y: f32, g: Glyph, id: impl Into<FocusId>) {
        let r = Rect::new(x, y, 32., 32.);
        let hover = self.hit(r, id);
        if hover {
            self.rect(r, 8., self.p.muted);
        }
        self.icon(
            g,
            x + 8.,
            y + 16.,
            16.,
            if hover { self.p.fg } else { self.p.muted_fg },
        );
    }
    pub fn button_width(&mut self, t: &str, g: Glyph) -> f32 {
        self.text.width(Face::Medium, 14., t).ceil() + if g == Glyph::None { 28. } else { 46. }
    }
    /// Right-align and return the left edge, for horizontal action groups.
    pub fn button(
        &mut self,
        right: f32,
        y: f32,
        t: &str,
        g: Glyph,
        style: Style,
        id: impl Into<FocusId>,
    ) -> f32 {
        let w = self.button_width(t, g);
        let r = Rect::new(right - w, y, w, 32.);
        let hover = style != Style::Disabled && self.hit(r, id);
        let p = self.p;
        let c = match style {
            Style::Primary => {
                self.rect(r, 10., if hover { p.primary_hover } else { p.primary });
                p.primary_fg
            }
            Style::Disabled => {
                self.rect(r, 10., p.muted);
                p.muted_fg
            }
            Style::Danger | Style::Normal => {
                let danger = style == Style::Danger;
                self.panel(
                    r,
                    10.,
                    if danger {
                        p.error_border
                    } else {
                        p.border_strong
                    },
                    if hover { p.muted } else { p.card },
                );
                if danger { p.error } else { p.fg }
            }
        };
        self.icon(g, r.x + 10., r.cy(), 16., c);
        self.line(
            (r.x + if g == Glyph::None { 14. } else { 32. }, r.cy()),
            w,
            t,
            Face::Medium,
            14.,
            c,
        );
        r.x
    }
    pub fn tones(&self, tone: Tone) -> (Color, Color, Color) {
        let p = self.p;
        match tone {
            Tone::Neutral => (p.chip_text, p.chip_border, p.chip_surface),
            Tone::Error => (p.error, p.error_border, p.error_surface),
            Tone::Warn => (p.warn, p.warn_border, p.warn_surface),
            Tone::Ok => (p.ok, p.ok_border, p.ok_surface),
        }
    }
    pub fn chip_width(&mut self, t: &str, g: Glyph) -> f32 {
        self.text.width(Face::SemiBold, 11., t).ceil() + if g == Glyph::None { 16. } else { 30. }
    }
    pub fn chip(&mut self, x: f32, cy: f32, t: &str, g: Glyph, tone: Tone) {
        let w = self.chip_width(t, g);
        let (ink, border, bg) = self.tones(tone);
        self.panel(Rect::new(x, cy - 10., w, 20.), 4., border, bg);
        self.icon(g, x + 6., cy, 12., ink);
        self.line(
            (x + if g == Glyph::None { 8. } else { 22. }, cy),
            w,
            t,
            Face::SemiBold,
            11.,
            ink,
        );
    }
    pub fn notice(&mut self, y: f32, t: &str) -> f32 {
        if t.is_empty() {
            return y;
        }
        let w = self.room - 78.;
        let h = (self.text.wrap(Face::Regular, 14., t, w).len() as f32 * 18. + 20.).max(48.);
        self.panel(
            Rect::new(self.x, y, self.room, h),
            10.,
            self.p.error_border,
            self.p.error_surface,
        );
        self.icon(Glyph::Alert, self.x + 12., y + h / 2., 16., self.p.error);
        self.paragraph(self.x + 36., y + 10., w, t, 14., self.p.error);
        self.tool(
            self.x + self.room - 36.,
            y + h / 2. - 16.,
            Glyph::Close,
            FocusId::Dismiss,
        );
        y + h + 12.
    }
}
pub(super) fn rounded(
    left: f32,
    top: f32,
    width: f32,
    height: f32,
    radius: f32,
) -> Option<tiny_skia::Path> {
    let radius = radius.min(width / 2.0).min(height / 2.0).max(0.0);
    // The distance along each side to a cubic's control point for a quarter circle.
    let k = radius * 0.552_284_8;
    let (right, bottom) = (left + width, top + height);
    let mut path = PathBuilder::new();
    path.move_to(left + radius, top);
    path.line_to(right - radius, top);
    path.cubic_to(
        right - radius + k,
        top,
        right,
        top + radius - k,
        right,
        top + radius,
    );
    path.line_to(right, bottom - radius);
    path.cubic_to(
        right,
        bottom - radius + k,
        right - radius + k,
        bottom,
        right - radius,
        bottom,
    );
    path.line_to(left + radius, bottom);
    path.cubic_to(
        left + radius - k,
        bottom,
        left,
        bottom - radius + k,
        left,
        bottom - radius,
    );
    path.line_to(left, top + radius);
    path.cubic_to(
        left,
        top + radius - k,
        left + radius - k,
        top,
        left + radius,
        top,
    );
    path.close();
    path.finish()
}
