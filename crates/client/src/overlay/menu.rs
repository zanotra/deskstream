//! The session menu's button and panel, painted like the overlay from the menu's layout.

use tiny_skia::{Pixmap, Rect as Pixels, Transform};

use super::icons::{self, Icon};
use super::text::{Face, Text};
use super::{BORDER, BORDER_STRONG, CARD, Color, FG, Image, MUTED_FG, Painter, paint, rounded};
use deskstream_proto::control::DisplayId;

use crate::menu::{
    ACTION, ACTION_GAP, BUTTON, INSET, Item, Layout, Looks, Part, Point, Rect, Status, Toggle,
    WIDTH,
};
use crate::settings::Mode;

const MUTED: Color = Color::rgb(0x26, 0x26, 0x26);
/// A hovered row, a step above the card so an off switch's track still shows on it.
const CHIP: Color = Color::rgb(0x1f, 0x1f, 0x1f);
const FIELD: Color = Color::rgb(0x12, 0x12, 0x12);
const SELECTED: Color = Color::rgb(0x52, 0x52, 0x52);
const FOCUS: Color = Color::rgb(0xa3, 0xa3, 0xa3);
const PRIMARY: Color = Color::rgb(0xe5, 0xe5, 0xe5);
const PRIMARY_FG: Color = Color::rgb(0x17, 0x17, 0x17);
const PANEL_RADIUS: f32 = 14.0;

/// The note on the panel's last row. A Mac writes the chord in its own symbols, which also fit.
const NOTE: &str = if cfg!(target_os = "macos") {
    "\u{2303}\u{2325}\u{21e7} with a key"
} else {
    "Ctrl+Alt+Shift with a key"
};

/// What to paint: the button in its window, and the open panel with what it offers.
pub struct View<'a> {
    pub button: Rect,
    pub looks: Looks,
    pub panel: Option<(Point, &'a Layout, &'a Status)>,
}

/// Draws in a pixmap whose top left is `origin` in the window, at `scale` pixels per unit.
struct Canvas<'a> {
    pixmap: &'a mut Pixmap,
    text: &'a mut Text,
    origin: (f32, f32),
    scale: f32,
}

impl Canvas<'_> {
    /// `rect`, in units from `at`, in pixels in the pixmap.
    fn place(&self, at: Point, rect: Rect) -> (f32, f32, f32, f32) {
        let x = ((at.x + rect.x) * self.scale - self.origin.0).round();
        let y = ((at.y + rect.y) * self.scale - self.origin.1).round();
        (
            x,
            y,
            (rect.width * self.scale).round(),
            (rect.height * self.scale).round(),
        )
    }

    /// A rounded box with a hairline inside its edge, when it has a border.
    fn round(
        &mut self,
        at: Point,
        rect: Rect,
        radius: f32,
        fill: Option<Color>,
        border: Option<Color>,
    ) {
        let (x, y, width, height) = self.place(at, rect);
        let radius = radius * self.scale;
        if let Some(fill) = fill
            && let Some(path) = rounded(x, y, width, height, radius)
        {
            self.pixmap.fill_path(
                &path,
                &paint(fill),
                tiny_skia::FillRule::Winding,
                Transform::identity(),
                None,
            );
        }
        if let Some(border) = border {
            let thickness = self.scale.round().max(1.0);
            let inset = thickness / 2.0;
            if let Some(path) = rounded(
                x + inset,
                y + inset,
                width - thickness,
                height - thickness,
                radius - inset,
            ) {
                let stroke = tiny_skia::Stroke {
                    width: thickness,
                    ..tiny_skia::Stroke::default()
                };
                self.pixmap.stroke_path(
                    &path,
                    &paint(border),
                    &stroke,
                    Transform::identity(),
                    None,
                );
            }
        }
    }

    fn fill(&mut self, at: Point, rect: Rect, color: Color) {
        let (x, y, width, height) = self.place(at, rect);
        if let Some(rect) = Pixels::from_xywh(x, y, width, height) {
            self.pixmap
                .fill_rect(rect, &paint(color), Transform::identity(), None);
        }
    }

    /// `words` with the left of the first glyph at `x` and its middle at `middle`, in units from
    /// `at`, cut short with an ellipsis to fit `room` units; returns its width in units.
    fn words(
        &mut self,
        at: Point,
        (x, middle): (f32, f32),
        (face, size): (Face, f32),
        words: &str,
        color: Color,
        room: f32,
    ) -> f32 {
        let size = size * self.scale;
        let room = room * self.scale;
        let mut run = self.text.shape(face, size, words);
        let mut kept: Vec<char> = words.chars().collect();
        while run.width > room && !kept.is_empty() {
            kept.pop();
            let cut: String = kept.iter().collect::<String>().trim_end().to_owned() + "\u{2026}";
            run = self.text.shape(face, size, &cut);
        }
        let (x, middle, ..) = self.place(
            at,
            Rect {
                x,
                y: middle,
                ..Rect::default()
            },
        );
        let baseline = (middle + Text::cap_height(face, size) / 2.0).round();
        self.text.draw(self.pixmap, &run, x, baseline, color);
        run.width / self.scale
    }

    fn width(&mut self, (face, size): (Face, f32), words: &str) -> f32 {
        self.text.shape(face, size * self.scale, words).width / self.scale
    }

    fn icon(&mut self, at: Point, icon: Icon, (x, middle): (f32, f32), size: f32, color: Color) {
        let (x, y, size, _) = self.place(
            at,
            Rect {
                x,
                y: middle - size / 2.0,
                width: size,
                height: size,
            },
        );
        icon.draw(self.pixmap, x, y, size, color);
    }
}

impl Painter {
    /// Draws the menu's button, and its panel when it is open, at `scale` pixels per unit.
    pub fn paint_menu(&mut self, view: &View, scale: f32) -> Option<Image> {
        let scale = scale.max(0.5);
        let mut bounds = view.button;
        if let Some((at, layout, _)) = view.panel {
            let (left, top) = (bounds.x.min(at.x), bounds.y.min(at.y));
            let right = (bounds.x + bounds.width).max(at.x + WIDTH);
            let bottom = (bounds.y + bounds.height).max(at.y + layout.height);
            bounds = Rect {
                x: left,
                y: top,
                width: right - left,
                height: bottom - top,
            };
        }
        let origin = ((bounds.x * scale).floor(), (bounds.y * scale).floor());
        let width = ((bounds.x + bounds.width) * scale).ceil() - origin.0;
        let height = ((bounds.y + bounds.height) * scale).ceil() - origin.1;
        let mut pixmap = Pixmap::new(width as u32, height as u32)?;
        let mut canvas = Canvas {
            pixmap: &mut pixmap,
            text: &mut self.text,
            origin,
            scale,
        };
        button(&mut canvas, view.button, view.looks);
        if let Some((at, layout, status)) = view.panel {
            panel(&mut canvas, at, layout, status, view.looks);
        }
        self.version += 1;
        Some(Image {
            width: pixmap.width(),
            height: pixmap.height(),
            pixels: pixmap.take(),
            x: origin.0 as i32,
            y: origin.1 as i32,
            scale,
            opacity: 1.0,
            version: self.version,
        })
    }
}

fn button(canvas: &mut Canvas, rect: Rect, looks: Looks) {
    let at = Point { x: 0.0, y: 0.0 };
    let fill = if looks.hover || looks.dragging {
        MUTED
    } else {
        CARD
    };
    let border = if looks.dragging || looks.open {
        SELECTED
    } else {
        BORDER_STRONG
    };
    canvas.round(at, rect, 10.0, Some(fill), Some(border));
    let side = 18.0;
    let (x, y, size, _) = canvas.place(
        at,
        Rect {
            x: rect.x + (BUTTON - side) / 2.0,
            y: rect.y + (BUTTON - side) / 2.0,
            width: side,
            height: side,
        },
    );
    icons::mark(canvas.pixmap, x, y, size);
}

fn panel(canvas: &mut Canvas, at: Point, layout: &Layout, status: &Status, looks: Looks) {
    let whole = Rect {
        x: 0.0,
        y: 0.0,
        width: WIDTH,
        height: layout.height,
    };
    canvas.round(at, whole, PANEL_RADIUS, Some(CARD), Some(BORDER_STRONG));
    let marked = |item: Item| looks.hovered_item == Some(item) || looks.focus == Some(item);
    for part in &layout.parts {
        match part {
            Part::Title { at: title } => {
                let room = WIDTH - 2.0 * INSET;
                let name = (title.x, title.y + 14.0);
                canvas.words(at, name, (Face::SemiBold, 14.0), &status.host, FG, room);
                let stream = (title.x, title.y + 30.0);
                canvas.words(
                    at,
                    stream,
                    (Face::Mono, 12.0),
                    &status.stream,
                    MUTED_FG,
                    room,
                );
            }
            Part::Rule { y } => {
                let thickness = 1.0 / canvas.scale * canvas.scale.round().max(1.0);
                let line = Rect {
                    x: 0.0,
                    y: y.floor(),
                    width: WIDTH,
                    height: thickness,
                };
                canvas.fill(at, line, BORDER);
            }
            Part::Label { at: label, text } => {
                let place = (label.x, label.y + 11.0);
                canvas.words(at, place, (Face::Medium, 12.0), text, MUTED_FG, WIDTH);
            }
            Part::Well { rect } => {
                canvas.round(at, *rect, 10.0, Some(FIELD), Some(BORDER_STRONG));
            }
            Part::Field { rect, open } => {
                let lit = *open || looks.focus == Some(Item::Displays);
                field(
                    canvas,
                    at,
                    *rect,
                    *open,
                    status,
                    lit,
                    marked(Item::Displays),
                );
            }
            Part::List { rect } => {
                canvas.round(at, *rect, 10.0, Some(CARD), Some(BORDER_STRONG));
            }
            Part::ListRule { rect } => canvas.fill(at, *rect, BORDER),
            Part::Option {
                rect,
                item,
                on,
                columns,
            } => {
                // The row stays lit while the pointer is on one of its actions.
                let hovered = looks.hovered_item.is_some_and(|hovered| {
                    hovered == *item || row_of(*item).is_some_and(|id| row_of(hovered) == Some(id))
                });
                option(canvas, at, *rect, *item, (*on, *columns), status, hovered);
                if looks.focus == Some(*item) {
                    canvas.round(at, *rect, 7.0, None, Some(FOCUS));
                }
            }
            Part::Action { rect, item } => {
                let lit = looks.hovered_item == Some(*item);
                // Over a hovered row's fill too, which a chip of that fill would vanish into.
                if lit {
                    canvas.round(at, *rect, 6.0, Some(BORDER_STRONG), None);
                }
                let icon = match item {
                    Item::Remove(_) => Icon::Trash,
                    _ => Icon::AppWindow,
                };
                let middle = (
                    rect.x + (rect.width - 16.0) / 2.0,
                    rect.y + rect.height / 2.0,
                );
                let shown = lit || looks.focus == Some(*item);
                canvas.icon(at, icon, middle, 16.0, if shown { FG } else { MUTED_FG });
                if looks.focus == Some(*item) {
                    canvas.round(at, *rect, 6.0, None, Some(FOCUS));
                }
            }
            Part::Choice { rect, item, on } => {
                choice(canvas, at, *rect, *item, *on, marked(*item));
                if looks.focus == Some(*item) {
                    canvas.round(at, *rect, 7.0, None, Some(FOCUS));
                }
            }
            Part::Toggle { rect, toggle, on } => {
                toggle_row(
                    canvas,
                    at,
                    *rect,
                    *toggle,
                    *on,
                    marked(Item::Toggle(*toggle)),
                );
                if looks.focus == Some(Item::Toggle(*toggle)) {
                    canvas.round(at, inset(*rect), 7.0, None, Some(FOCUS));
                }
            }
            Part::Note { at: note, width } => {
                canvas.words(
                    at,
                    (note.x, note.y),
                    (Face::Regular, 11.0),
                    NOTE,
                    MUTED_FG,
                    *width,
                );
            }
            Part::Disconnect { rect } => {
                let hovered = marked(Item::Disconnect);
                let fill = hovered.then_some(MUTED);
                canvas.round(at, *rect, 10.0, fill, Some(BORDER_STRONG));
                let middle = rect.y + rect.height / 2.0;
                canvas.icon(at, Icon::LogOut, (rect.x + 10.0, middle), 16.0, FG);
                let words = (rect.x + 32.0, middle);
                canvas.words(
                    at,
                    words,
                    (Face::Medium, 14.0),
                    "Disconnect",
                    FG,
                    rect.width,
                );
                if looks.focus == Some(Item::Disconnect) {
                    canvas.round(at, *rect, 10.0, None, Some(FOCUS));
                }
            }
        }
    }
}

/// A video choice in its well, lit when chosen.
fn choice(canvas: &mut Canvas, at: Point, rect: Rect, item: Item, on: bool, hovered: bool) {
    let words = match item {
        Item::Video(Mode::Quality) => "Quality",
        Item::Video(Mode::Latency) => "Low latency",
        _ => return,
    };
    if on {
        canvas.round(at, rect, 7.0, Some(MUTED), Some(BORDER_STRONG));
    }
    let color = if on || hovered { FG } else { MUTED_FG };
    let face = (Face::Medium, 12.0);
    let room = rect.width - 12.0;
    let width = canvas.width(face, words).min(room);
    let x = rect.x + (rect.width - width) / 2.0;
    let middle = rect.y + rect.height / 2.0;
    canvas.words(at, (x, middle), face, words, color, room);
}

fn display_name(status: &Status, id: DisplayId) -> &str {
    status
        .displays
        .iter()
        .find(|(listed, _)| *listed == id)
        .map_or("Display", |(_, name)| name.as_str())
}

/// The display dropdown's field: the display shown, its place among them and a chevron, lit
/// while its list is open or it has the keyboard.
fn field(
    canvas: &mut Canvas,
    at: Point,
    rect: Rect,
    open: bool,
    status: &Status,
    lit: bool,
    hovered: bool,
) {
    let border = if lit {
        FOCUS
    } else if hovered {
        SELECTED
    } else {
        BORDER_STRONG
    };
    canvas.round(at, rect, 10.0, Some(FIELD), Some(border));
    let middle = rect.y + rect.height / 2.0;
    canvas.icon(at, Icon::Monitor, (rect.x + 10.0, middle), 16.0, MUTED_FG);
    let chevron = if open {
        Icon::ChevronUp
    } else {
        Icon::ChevronDown
    };
    let chevron_x = rect.x + rect.width - 8.0 - 16.0;
    canvas.icon(at, chevron, (chevron_x, middle), 16.0, MUTED_FG);
    let mut end = chevron_x - 8.0;
    let shown = status.shown.and_then(|shown| {
        let place = status.displays.iter().position(|(id, _)| *id == shown)?;
        Some((shown, place))
    });
    if let Some((_, place)) = shown {
        let of = format!("{} of {}", place + 1, status.displays.len());
        let face = (Face::Mono, 12.0);
        let width = canvas.width(face, &of);
        end -= width;
        canvas.words(at, (end, middle), face, &of, MUTED_FG, width + 1.0);
        end -= 8.0;
    }
    let name = shown.map_or("Display", |(id, _)| display_name(status, id));
    let x = rect.x + 34.0;
    canvas.words(at, (x, middle), (Face::Regular, 14.0), name, FG, end - x);
}

/// A row of the open list: a display, checked when shown, or New display.
/// The display whose row an item is or acts on.
fn row_of(item: Item) -> Option<DisplayId> {
    match item {
        Item::Display(id) | Item::OpenWindow(id) | Item::Remove(id) => Some(id),
        _ => None,
    }
}

/// A row of the display list, `on` when its display is shown, its name clear of `columns` of
/// actions.
fn option(
    canvas: &mut Canvas,
    at: Point,
    rect: Rect,
    item: Item,
    (on, columns): (bool, usize),
    status: &Status,
    hovered: bool,
) {
    if hovered {
        canvas.round(at, rect, 7.0, Some(MUTED), None);
    }
    let middle = rect.y + rect.height / 2.0;
    let slot = (rect.x + 8.0, middle);
    let words = match item {
        Item::Display(id) => {
            if on {
                canvas.icon(at, Icon::Check, slot, 16.0, FG);
            }
            display_name(status, id)
        }
        Item::NewDisplay => {
            canvas.icon(at, Icon::Plus, slot, 16.0, MUTED_FG);
            "New display"
        }
        _ => return,
    };
    let color = if on { FG } else { MUTED_FG };
    let x = rect.x + 32.0;
    canvas.words(
        at,
        (x, middle),
        (Face::Regular, 14.0),
        words,
        color,
        rect.width - 40.0 - (ACTION + ACTION_GAP) * columns as f32,
    );
}

/// A row's highlight, clear of the panel's edges.
fn inset(rect: Rect) -> Rect {
    Rect {
        x: rect.x + 4.0,
        width: rect.width - 8.0,
        ..rect
    }
}

fn toggle_row(canvas: &mut Canvas, at: Point, rect: Rect, toggle: Toggle, on: bool, hovered: bool) {
    if hovered {
        canvas.round(at, inset(rect), 7.0, Some(CHIP), None);
    }
    let middle = rect.y + rect.height / 2.0;
    let icon = match toggle {
        Toggle::Fullscreen => Icon::Maximize,
        Toggle::Stats => Icon::Activity,
        Toggle::Sound => Icon::Volume,
        Toggle::Microphone => Icon::Mic,
        Toggle::Clipboard => Icon::Clipboard,
    };
    canvas.icon(at, icon, (INSET, middle), 16.0, MUTED_FG);
    let label = (INSET + 26.0, middle);
    canvas.words(at, label, (Face::Regular, 14.0), toggle.label(), FG, 180.0);
    // The switch at the right, and its shortcut's key before it.
    let track = Rect {
        x: WIDTH - INSET - 36.0,
        y: middle - 10.0,
        width: 36.0,
        height: 20.0,
    };
    let key = toggle.key();
    let key_width = canvas.width((Face::Regular, 12.0), key);
    let key_at = (track.x - 10.0 - 7.0 - key_width / 2.0, middle);
    canvas.words(at, key_at, (Face::Regular, 12.0), key, MUTED_FG, 20.0);
    let (fill, knob, knob_x) = if on {
        (PRIMARY, PRIMARY_FG, track.x + 19.0)
    } else {
        (MUTED, MUTED_FG, track.x + 3.0)
    };
    canvas.round(at, track, 10.0, Some(fill), None);
    let knob_rect = Rect {
        x: knob_x,
        y: track.y + 3.0,
        width: 14.0,
        height: 14.0,
    };
    canvas.round(at, knob_rect, 7.0, Some(knob), None);
}
