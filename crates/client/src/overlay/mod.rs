//! What the session window draws over the picture: the stats, trouble warnings and brief
//! notices, in the launcher's graphite and chalk, drawn into one bitmap that each client puts in
//! its corner. Sizes are in the platform's own units, Windows DIPs or Mac points, times the
//! window's scale, so both clients draw it at the size of their system text whatever the window's
//! size.

mod icons;
mod menu;
use crate::text::{Face, Run, TextEngine};

pub use menu::View as MenuView;

use tiny_skia::{Paint, PathBuilder, Pixmap, Rect, Stroke, Transform};

use crate::settings::{Corner, Detail};
use crate::stats::{MicrophoneState, Reading, SoundState, Stage};
use icons::Icon;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Color {
    r: u8,
    g: u8,
    b: u8,
    a: u8,
}

impl Color {
    fn packed(self) -> u32 {
        u32::from_be_bytes([0, self.r, self.g, self.b])
    }

    const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }
}

// The launcher's dark theme. The overlay stays dark over any picture.
const CARD: Color = Color::rgb(0x17, 0x17, 0x17);
const BORDER: Color = Color::rgb(0x28, 0x28, 0x28);
const BORDER_STRONG: Color = Color::rgb(0x3a, 0x3a, 0x3a);
const FG: Color = Color::rgb(0xfa, 0xfa, 0xfa);
const MUTED_FG: Color = Color::rgb(0xa3, 0xa3, 0xa3);
const OK: Color = Color::rgb(0x4f, 0xbf, 0x86);
const WARN: Color = Color::rgb(0xe8, 0xb5, 0x4a);
const WARN_SURFACE: Color = Color::rgb(0x33, 0x26, 0x0a);
const WARN_BORDER: Color = Color::rgb(0x5a, 0x44, 0x13);
const ERROR: Color = Color::rgb(0xf0, 0x72, 0x6b);

/// Text sizes, in units.
const TEXT: f32 = 12.0;
const NOTICE_TEXT: f32 = 13.0;
const FOOT: f32 = 11.0;
/// From the window's edge, between cards, and a card's corner radius, in units.
const MARGIN: f32 = 8.0;
const GAP: f32 = 6.0;
const RADIUS: f32 = 10.0;

/// What the overlay says.
#[derive(Default, PartialEq)]
pub struct Content {
    pub stats: Option<Stats>,
    /// Trouble with the network or this computer, shown even with the stats hidden.
    pub warning: Option<String>,
    /// A brief notice, such as the clipboard starting to be shared.
    pub notice: Option<String>,
}

/// The stats, as numbers; the overlay words and arranges them.
#[derive(PartialEq)]
pub struct Stats {
    pub detail: Detail,
    /// The host's display shown: its name, its number from 1, and how many the host has.
    pub display: Option<(String, usize, usize)>,
    pub format: &'static str,
    pub size: (u32, u32),
    pub reading: Reading,
    pub round_trip_ms: Option<f64>,
    pub sound: SoundState,
    pub microphone: MicrophoneState,
    /// Whether the clipboard is shared, and its line; None when this client shares none.
    pub clipboard: Option<(bool, String)>,
}

/// A drawn overlay: premultiplied RGBA rows, and where its top left goes in the window, in
/// pixels.
pub struct Image {
    pub pixels: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub x: i32,
    pub y: i32,
    /// Pixels per unit it was drawn at.
    pub scale: f32,
    /// How opaque to show it, from 0 to 1.
    pub opacity: f32,
    /// Changes with each drawing, so a client uploads it once.
    pub version: u64,
}

/// Draws the overlay, keeping the glyphs it rasterized for the next refresh.
pub struct Painter {
    text: TextEngine,
    version: u64,
}

impl Default for Painter {
    fn default() -> Self {
        Self::new()
    }
}

impl Painter {
    pub fn new() -> Self {
        Self {
            text: TextEngine::default(),
            version: 0,
        }
    }

    /// Draws `content` for its `corner` of a window of `window` pixels at `scale` pixels per
    /// unit; None when it says nothing.
    pub fn paint(
        &mut self,
        content: &Content,
        corner: Corner,
        window: (u32, u32),
        scale: f32,
    ) -> Option<Image> {
        let scale = scale.max(0.5);
        let mut cards = Vec::new();
        if let Some(stats) = &content.stats {
            cards.push(match stats.detail {
                Detail::Compact => self.compact(stats, scale),
                Detail::Full => self.full(stats, scale),
            });
        }
        if let Some(warning) = &content.warning {
            cards.push(self.notice(warning, true, scale));
        }
        if let Some(notice) = &content.notice {
            cards.push(self.notice(notice, false, scale));
        }
        if cards.is_empty() {
            return None;
        }
        let gap = (GAP * scale).round();
        let margin = (MARGIN * scale).round();
        let stacked = |cards: &[Card]| {
            cards.iter().map(|card| card.height).sum::<f32>() + gap * (cards.len() - 1) as f32
        };
        // In a window too short for the full stats, the line keeps the notices in view.
        if let Some(stats) = &content.stats
            && stats.detail == Detail::Full
            && stacked(&cards) > window.1 as f32 - 2.0 * margin
        {
            cards[0] = self.compact(stats, scale);
        }
        // The stats stay nearest their corner.
        let bottom = matches!(corner, Corner::BottomLeft | Corner::BottomRight);
        let right = matches!(corner, Corner::TopRight | Corner::BottomRight);
        if bottom {
            cards.reverse();
        }
        let width = cards
            .iter()
            .map(|card| card.width)
            .fold(0.0, f32::max)
            .ceil();
        let height = stacked(&cards);
        let mut pixmap = Pixmap::new(width as u32, height.ceil() as u32)?;
        let mut top = 0.0;
        for card in &cards {
            let left = if right { width - card.width } else { 0.0 };
            for op in &card.ops {
                self.draw(&mut pixmap, op, left, top, scale);
            }
            top += card.height + gap;
        }
        let margin = margin as i32;
        let (window_width, window_height) = (window.0 as i32, window.1 as i32);
        let (image_width, image_height) = (pixmap.width() as i32, pixmap.height() as i32);
        let x = if right {
            (window_width - image_width - margin).max(0)
        } else {
            margin
        };
        let y = if bottom {
            (window_height - image_height - margin).max(0)
        } else {
            margin
        };
        self.version += 1;
        Some(Image {
            width: pixmap.width(),
            height: pixmap.height(),
            pixels: pixmap.take(),
            x,
            y,
            scale,
            opacity: 1.0,
            version: self.version,
        })
    }

    /// One line: the display, the format, the rates and the round trip.
    fn compact(&mut self, stats: &Stats, scale: f32) -> Card {
        let text = &mut self.text;
        let height = (30.0 * scale).round();
        let mut line = Line::new(10.0 * scale, height / 2.0, scale);
        if let Some((name, number, count)) = &stats.display {
            line.icon(Icon::Monitor, MUTED_FG);
            line.gap(6.0);
            line.text(text, Face::Medium, name, FG);
            line.gap(4.0);
            line.text(
                text,
                Face::Regular,
                &format!("{number} of {count}"),
                MUTED_FG,
            );
            line.gap(12.0);
        }
        line.text(text, Face::Mono, stats.format, MUTED_FG);
        line.gap(12.0);
        line.reading(text, &stats.reading.fps.to_string(), "fps", FG);
        line.gap(12.0);
        line.reading(text, &format!("{:.1}", stats.reading.megabits), "Mb/s", FG);
        line.gap(12.0);
        line.reading(text, &ms(stats.reading.stage(Stage::Total)), "ms total", FG);
        line.gap(12.0);
        line.reading(
            text,
            &ms(stats.round_trip_ms),
            "ms round trip",
            health(stats.round_trip_ms),
        );
        if let Some((true, _)) = &stats.clipboard {
            line.gap(12.0);
            line.icon(Icon::Clipboard, MUTED_FG);
        }
        let width = (line.x + 10.0 * scale).ceil();
        let mut ops = vec![Op::panel(width, height, CARD, BORDER_STRONG)];
        ops.append(&mut line.ops);
        Card { width, height, ops }
    }

    /// A card in three groups: the stream and its rates, each stage, then sound, the microphone
    /// and the clipboard.
    fn full(&mut self, stats: &Stats, scale: f32) -> Card {
        let pad = (12.0 * scale).round();
        let row = 19.0 * scale;
        let text = &mut self.text;
        let mut column = Column::new(pad, (10.0 * scale).round(), scale);
        if let Some((name, number, count)) = &stats.display {
            column.row(row, |line| {
                line.text(text, Face::Medium, name, FG);
                line.gap(4.0);
                line.text(
                    text,
                    Face::Regular,
                    &format!("{number} of {count}"),
                    MUTED_FG,
                );
            });
        }
        let size = format!("{} · {}×{}", stats.format, stats.size.0, stats.size.1);
        column.row(row, |line| line.text(text, Face::Mono, &size, MUTED_FG));
        column.space(4.0);
        column.row(row, |line| {
            line.reading(text, &stats.reading.fps.to_string(), "fps", FG);
            line.gap(14.0);
            line.reading(text, &format!("{:.1}", stats.reading.megabits), "Mb/s", FG);
            line.gap(14.0);
            let round_trip = ms(stats.round_trip_ms);
            line.reading(
                text,
                &round_trip,
                "ms round trip",
                health(stats.round_trip_ms),
            );
        });
        column.rule(8.0);
        for &(stage, median) in &stats.reading.stages {
            let sum = matches!(stage, Stage::Total | Stage::Glass);
            let mut name = stage_name(stage).to_owned();
            if stats.reading.estimated && matches!(stage, Stage::Display | Stage::Glass) {
                name.push('*');
            }
            let value = if sum && median.is_some() {
                format!("{} ms", ms(median))
            } else {
                ms(median)
            };
            let (face, color, value_face) = if sum {
                (Face::Medium, FG, Face::MonoSemiBold)
            } else {
                (Face::Regular, MUTED_FG, Face::Mono)
            };
            column.pair(text, row, (face, &name, color), (value_face, &value, FG));
        }
        if let Some(gpu_ms) = stats.reading.gpu_ms {
            column.pair(
                text,
                row,
                (Face::Regular, "GPU", MUTED_FG),
                (Face::Mono, &ms(gpu_ms), FG),
            );
        }
        let (host, here) = stats.reading.dropped;
        column.pair(
            text,
            row,
            (Face::Regular, "Dropped (host, here)", MUTED_FG),
            (Face::Mono, &format!("{host}, {here}"), FG),
        );
        if stats.reading.estimated {
            column.row(16.0 * scale, |line| {
                line.size = FOOT;
                let note = "* Estimated: first refresh after the GPU finished";
                line.text(text, Face::Regular, note, MUTED_FG);
            });
        }
        column.rule(8.0);
        match stats.sound {
            SoundState::Playing(playing) => {
                let latency_ms = playing.latency_us.map(|us| us as f64 / 1000.0);
                let queued_ms = playing.queued_us as f64 / 1000.0;
                let (lost, ran_dry) = (playing.concealed, playing.underruns);
                column.pair(
                    text,
                    row,
                    (Face::Regular, "Sound", MUTED_FG),
                    (Face::Mono, &with_ms(latency_ms), FG),
                );
                let times = if ran_dry == 1 { "time" } else { "times" };
                let foot =
                    format!("Queued {queued_ms:.1} ms, lost {lost}, ran dry {ran_dry} {times}");
                column.row(16.0 * scale, |line| {
                    line.size = FOOT;
                    line.text(text, Face::Regular, &foot, MUTED_FG);
                });
            }
            SoundState::Off => column.state(text, row, Icon::Volume, "Sound off"),
            SoundState::Muted => column.state(text, row, Icon::Volume, "Sound muted"),
            SoundState::NoDevice => column.state(
                text,
                row,
                Icon::Volume,
                "Sound waiting for an output device",
            ),
        }
        let microphone = match stats.microphone {
            MicrophoneState::Off => "Microphone off",
            MicrophoneState::Muted => "Microphone muted",
            MicrophoneState::NoDevice => "Microphone waiting for an input device",
            MicrophoneState::On => "Microphone on",
        };
        column.state(text, row, Icon::Mic, microphone);
        if let Some((_, line)) = &stats.clipboard {
            column.state(text, row, Icon::Clipboard, line);
        }
        let width = (column.widest.max(268.0 * scale - 2.0 * pad) + 2.0 * pad).ceil();
        let height = (column.y + (10.0 * scale).round()).ceil();
        let mut ops = vec![Op::panel(width, height, CARD, BORDER_STRONG)];
        for op in column.ops {
            ops.push(match op {
                // Rules run the card's whole width, and values sit against its right padding.
                Op::Rule { y, color, .. } => Op::Rule { y, width, color },
                Op::Text {
                    run,
                    x: Placed::Right(right_pad),
                    baseline,
                    color,
                } => Op::Text {
                    x: Placed::Left(width - right_pad - run.width),
                    run,
                    baseline,
                    color,
                },
                op => op,
            });
        }
        Card { width, height, ops }
    }

    /// A one-line card: amber for trouble, graphite for a passing notice.
    fn notice(&mut self, words: &str, trouble: bool, scale: f32) -> Card {
        let height = (32.0 * scale).round();
        let mut line = Line::new(10.0 * scale, height / 2.0, scale);
        line.size = NOTICE_TEXT;
        let (icon, icon_color, text_color, fill, border) = if trouble {
            (Icon::Alert, WARN, WARN, WARN_SURFACE, WARN_BORDER)
        } else {
            (Icon::Clipboard, MUTED_FG, FG, CARD, BORDER_STRONG)
        };
        line.icon_sized(icon, 14.0, icon_color);
        line.gap(8.0);
        line.text(&mut self.text, Face::Regular, words, text_color);
        let width = (line.x + 12.0 * scale).ceil();
        let mut ops = vec![Op::panel(width, height, fill, border)];
        ops.append(&mut line.ops);
        Card { width, height, ops }
    }

    fn draw(&mut self, pixmap: &mut Pixmap, op: &Op, left: f32, top: f32, scale: f32) {
        match op {
            Op::Panel {
                width,
                height,
                fill,
                border,
            } => panel(pixmap, left, top, *width, *height, scale, *fill, *border),
            Op::Rule { y, width, color } => {
                let thickness = scale.round().max(1.0);
                if let Some(rect) = Rect::from_xywh(left, top + y.round(), *width, thickness) {
                    pixmap.fill_rect(rect, &paint(*color), Transform::identity(), None);
                }
            }
            Op::Text {
                run,
                x,
                baseline,
                color,
            } => {
                let Placed::Left(x) = x else { return };
                self.text.draw(
                    pixmap,
                    run,
                    left + x.round(),
                    top + baseline,
                    color.packed(),
                );
            }
            Op::Icon { icon, x, y, size } => {
                icon.0
                    .draw(pixmap, left + x.round(), top + y.round(), *size, icon.1);
            }
        }
    }
}

struct Card {
    width: f32,
    height: f32,
    ops: Vec<Op>,
}

/// A text's left edge, or its distance from the card's right edge until the card's width is
/// known.
#[derive(Clone, Copy)]
enum Placed {
    Left(f32),
    Right(f32),
}

enum Op {
    Panel {
        width: f32,
        height: f32,
        fill: Color,
        border: Color,
    },
    Rule {
        y: f32,
        width: f32,
        color: Color,
    },
    Text {
        run: Run,
        x: Placed,
        baseline: f32,
        color: Color,
    },
    Icon {
        icon: (Icon, Color),
        x: f32,
        y: f32,
        size: f32,
    },
}

impl Op {
    fn panel(width: f32, height: f32, fill: Color, border: Color) -> Self {
        Self::Panel {
            width,
            height,
            fill,
            border,
        }
    }
}

/// Text and icons placed left to right, centred on a line whose middle is at `middle`.
struct Line {
    x: f32,
    middle: f32,
    scale: f32,
    /// The text size, in units.
    size: f32,
    ops: Vec<Op>,
}

impl Line {
    fn new(x: f32, middle: f32, scale: f32) -> Self {
        Self {
            x,
            middle,
            scale,
            size: TEXT,
            ops: Vec::new(),
        }
    }

    fn gap(&mut self, units: f32) {
        self.x += units * self.scale;
    }

    fn text(&mut self, text: &mut TextEngine, face: Face, words: &str, color: Color) {
        let size = self.size * self.scale;
        let run = text.shape(face, size, words);
        let width = run.width;
        self.ops.push(Op::Text {
            baseline: self.middle + run.cap_height / 2.0,
            run,
            x: Placed::Left(self.x),
            color,
        });
        self.x += width;
    }

    /// A figure in mono followed by its unit in words, 3 units apart.
    fn reading(&mut self, text: &mut TextEngine, figure: &str, unit: &str, color: Color) {
        self.text(text, Face::MonoSemiBold, figure, color);
        self.gap(3.0);
        self.text(text, Face::Regular, unit, MUTED_FG);
    }

    fn icon(&mut self, icon: Icon, color: Color) {
        self.icon_sized(icon, TEXT, color);
    }

    fn icon_sized(&mut self, icon: Icon, units: f32, color: Color) {
        let size = units * self.scale;
        self.ops.push(Op::Icon {
            icon: (icon, color),
            x: self.x,
            y: self.middle - size / 2.0,
            size,
        });
        self.x += size;
    }
}

/// Lines stacked top to bottom inside a card's padding.
struct Column {
    pad: f32,
    y: f32,
    scale: f32,
    widest: f32,
    ops: Vec<Op>,
}

impl Column {
    fn new(pad: f32, top: f32, scale: f32) -> Self {
        Self {
            pad,
            y: top,
            scale,
            widest: 0.0,
            ops: Vec::new(),
        }
    }

    /// A line `height` tall, filled by `build`.
    fn row(&mut self, height: f32, build: impl FnOnce(&mut Line)) {
        let mut line = Line::new(self.pad, self.y + height / 2.0, self.scale);
        build(&mut line);
        self.widest = self.widest.max(line.x - self.pad);
        self.y += height;
        self.ops.append(&mut line.ops);
    }

    fn space(&mut self, units: f32) {
        self.y += units * self.scale;
    }

    /// A hairline across the card with `units` above and below it.
    fn rule(&mut self, units: f32) {
        self.space(units);
        self.ops.push(Op::Rule {
            y: self.y,
            width: 0.0,
            color: BORDER,
        });
        self.space(units);
    }

    /// A label at the left and a value against the right edge.
    fn pair(
        &mut self,
        text: &mut TextEngine,
        height: f32,
        (face, label, color): (Face, &str, Color),
        (value_face, value, value_color): (Face, &str, Color),
    ) {
        let (pad, scale) = (self.pad, self.scale);
        self.row(height, |line| {
            line.text(text, face, label, color);
            let size = TEXT * scale;
            let run = text.shape(value_face, size, value);
            // At least 16 units between the label and its value.
            line.x += 16.0 * scale + run.width;
            line.ops.push(Op::Text {
                baseline: line.middle + run.cap_height / 2.0,
                run,
                x: Placed::Right(pad),
                color: value_color,
            });
        });
    }

    /// An icon and a sentence in Chalk Dust, for sound, the microphone and the clipboard.
    fn state(&mut self, text: &mut TextEngine, height: f32, icon: Icon, words: &str) {
        self.row(height, |line| {
            line.icon(icon, MUTED_FG);
            line.gap(6.0);
            line.text(text, Face::Regular, words, MUTED_FG);
        });
    }
}

fn stage_name(stage: Stage) -> &'static str {
    match stage {
        Stage::Encode => "Capture and encode",
        Stage::Queue => "Host queue",
        Stage::Network => "Network",
        Stage::Transfer => "Transfer",
        Stage::Wait => "Client queue",
        Stage::Decode => "Decode",
        Stage::Refresh => "Refresh wait",
        Stage::Present => "Draw and present",
        Stage::Total => "Total",
        Stage::Display => "Display",
        Stage::Glass => "Glass to glass",
    }
}

/// A time to a tenth of a millisecond, or a dash before there is one.
fn ms(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_owned(), |ms| format!("{ms:.1}"))
}

fn with_ms(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_owned(), |ms| format!("{ms:.1} ms"))
}

/// The launcher's tone for a round trip: healthy under 15 ms, slow under 50, too slow after.
fn health(round_trip_ms: Option<f64>) -> Color {
    match round_trip_ms {
        Some(ms) if ms < 15.0 => OK,
        Some(ms) if ms < 50.0 => WARN,
        Some(_) => ERROR,
        None => FG,
    }
}

fn paint(color: Color) -> Paint<'static> {
    let mut paint = Paint::default();
    paint.set_color_rgba8(color.r, color.g, color.b, color.a);
    paint.anti_alias = true;
    paint
}

/// A rounded card with a hairline inside its edge, whole pixels thick.
#[allow(clippy::too_many_arguments)]
fn panel(
    pixmap: &mut Pixmap,
    left: f32,
    top: f32,
    width: f32,
    height: f32,
    scale: f32,
    fill: Color,
    border: Color,
) {
    let thickness = scale.round().max(1.0);
    let radius = RADIUS * scale;
    if let Some(path) = rounded(left, top, width, height, radius) {
        pixmap.fill_path(
            &path,
            &paint(fill),
            tiny_skia::FillRule::Winding,
            Transform::identity(),
            None,
        );
    }
    let inset = thickness / 2.0;
    if let Some(path) = rounded(
        left + inset,
        top + inset,
        width - thickness,
        height - thickness,
        radius - inset,
    ) {
        let stroke = Stroke {
            width: thickness,
            ..Stroke::default()
        };
        pixmap.stroke_path(&path, &paint(border), &stroke, Transform::identity(), None);
    }
}

fn rounded(left: f32, top: f32, width: f32, height: f32, radius: f32) -> Option<tiny_skia::Path> {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn compact() -> Content {
        Content {
            stats: Some(Stats {
                detail: Detail::Compact,
                display: Some(("Built-in".to_owned(), 1, 2)),
                format: "HEVC",
                size: (2560, 1440),
                reading: Reading {
                    fps: 60,
                    megabits: 33.1,
                    stages: Stage::ALL.iter().map(|stage| (*stage, Some(0.6))).collect(),
                    gpu_ms: None,
                    estimated: false,
                    dropped: (0, 0),
                },
                round_trip_ms: Some(0.8),
                sound: SoundState::Off,
                microphone: MicrophoneState::Off,
                clipboard: None,
            }),
            warning: None,
            notice: Some("Clipboard shared with Mac Studio".to_owned()),
        }
    }

    /// Sizes are in units, so a window at twice the pixels per unit gets an overlay twice as
    /// large in pixels, the same size to the eye, in its corner.
    #[test]
    fn overlay_scales_with_the_window() {
        let mut painter = Painter::new();
        let window = (2560, 1440);
        let one = painter
            .paint(&compact(), Corner::BottomRight, window, 1.0)
            .unwrap();
        let two = painter
            .paint(&compact(), Corner::BottomRight, window, 2.0)
            .unwrap();
        assert!(
            one.width.abs_diff(two.width / 2) <= 2,
            "{} {}",
            one.width,
            two.width
        );
        assert!(
            one.height.abs_diff(two.height / 2) <= 2,
            "{} {}",
            one.height,
            two.height
        );
        for image in [&one, &two] {
            let margin = (MARGIN * image.scale) as i32;
            assert_eq!(image.x + image.width as i32, 2560 - margin);
            assert_eq!(image.y + image.height as i32, 1440 - margin);
        }
        assert!(two.version > one.version);
    }

    /// A window too short for the full stats gets the line, so the notice under it shows.
    #[test]
    fn a_short_window_gets_the_stats_line() {
        let mut content = compact();
        if let Some(stats) = &mut content.stats {
            stats.detail = Detail::Full;
        }
        let mut painter = Painter::new();
        let tall = painter
            .paint(&content, Corner::TopLeft, (1280, 720), 1.0)
            .unwrap();
        let short = painter
            .paint(&content, Corner::TopLeft, (1280, 720), 2.0)
            .unwrap();
        assert!(tall.height > 300, "{}", tall.height);
        assert!(short.height + 16 <= 720, "{}", short.height);
    }

    #[test]
    fn full_overlay_adds_gpu_row_only_when_gpu_samples_exist() {
        let mut without_gpu = compact();
        without_gpu.notice = None;
        if let Some(stats) = &mut without_gpu.stats {
            stats.detail = Detail::Full;
            stats.reading.gpu_ms = None;
        }
        let mut with_gpu = compact();
        with_gpu.notice = None;
        if let Some(stats) = &mut with_gpu.stats {
            stats.detail = Detail::Full;
            stats.reading.gpu_ms = Some(Some(1.4));
        }
        let mut painter = Painter::new();
        let base = painter
            .paint(&without_gpu, Corner::TopLeft, (1280, 720), 1.0)
            .unwrap();
        let gpu = painter
            .paint(&with_gpu, Corner::TopLeft, (1280, 720), 1.0)
            .unwrap();
        assert!(
            gpu.height > base.height,
            "expected GPU row to add height: without={} with={}",
            base.height,
            gpu.height
        );
    }
}
