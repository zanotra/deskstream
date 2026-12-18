//! The session menu: a small button over the picture that opens a panel of the session's
//! controls. This is its state, its layout in units and what the pointer and keys do to it; the
//! window routes events here and acts on what comes back, and the render thread paints it.
//!
//! Units are Windows DIPs or Mac points, as for the overlay. Points are from the window's top
//! left.

use std::time::{Duration, Instant};

use macstream_proto::control::DisplayId;

use crate::held::Shortcut;

/// The button's side.
pub const BUTTON: f32 = 28.0;
/// The panel's width.
pub const WIDTH: f32 = 312.0;
/// How far the button and panel keep from the window's edges, and the panel from the button.
const EDGE: f32 = 8.0;
/// The button comes to full strength when the pointer is this close to it.
const NEAR: f32 = 96.0;
/// A press on the button that moves this far is a drag.
const DRAG: f32 = 4.0;
/// The button's opacity at rest.
const REST: f32 = 0.3;
const FADE: Duration = Duration::from_millis(120);

/// The panel's rows, in units: its padding, the title, a rule, a label, a line of choices, an
/// item and the last row.
const PAD: f32 = 6.0;
const TITLE: f32 = 48.0;
const RULE: f32 = 13.0;
const LABEL: f32 = 24.0;
const CHOICES: f32 = 36.0;
/// The display dropdown's field and the space under it, the gaps around its open list, the
/// list's padding, an option and the rule before New display.
const FIELD: f32 = 32.0;
const FIELD_GAP: f32 = 6.0;
const LIST_GAP: (f32, f32) = (4.0, 8.0);
const LIST_PAD: f32 = 4.0;
const OPTION: f32 = 32.0;
/// A display row's action: a square centred in the row, and the room either side of it.
pub const ACTION: f32 = 24.0;
pub const ACTION_GAP: f32 = 4.0;
const LIST_RULE: f32 = 9.0;
const ITEM: f32 = 32.0;
const END: f32 = 40.0;
/// The inset of rows from the panel's sides.
pub const INSET: f32 = 14.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl Rect {
    pub fn contains(&self, point: Point) -> bool {
        point.x >= self.x
            && point.y >= self.y
            && point.x < self.x + self.width
            && point.y < self.y + self.height
    }

    /// How far `point` is from the rectangle; 0 inside it.
    fn distance(&self, point: Point) -> f32 {
        let dx = (self.x - point.x)
            .max(point.x - (self.x + self.width))
            .max(0.0);
        let dy = (self.y - point.y)
            .max(point.y - (self.y + self.height))
            .max(0.0);
        dx.hypot(dy)
    }
}

/// The two ways to stream the video.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Video {
    Quality,
    Latency,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Toggle {
    Fullscreen,
    Stats,
    Sound,
    Microphone,
    Clipboard,
}

impl Toggle {
    /// The shortcut that does the same.
    pub fn shortcut(self) -> Shortcut {
        match self {
            Self::Fullscreen => Shortcut::ToggleFullscreen,
            Self::Stats => Shortcut::ToggleStats,
            Self::Sound => Shortcut::ToggleMute,
            Self::Microphone => Shortcut::ToggleMicrophone,
            Self::Clipboard => Shortcut::ToggleClipboard,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Fullscreen => "Full screen",
            Self::Stats => "Stats",
            Self::Sound => "Sound",
            Self::Microphone => "Microphone",
            Self::Clipboard => "Share the clipboard",
        }
    }

    /// The key that does the same with Ctrl+Alt+Shift.
    pub fn key(self) -> &'static str {
        match self {
            Self::Fullscreen => "\u{21b5}",
            Self::Stats => "S",
            Self::Sound => "M",
            Self::Microphone => "N",
            Self::Clipboard => "C",
        }
    }
}

/// Something in the panel that acts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    /// The display dropdown's field, which opens and closes its list.
    Displays,
    Display(DisplayId),
    /// Shows a display in a window of its own, from its row's action.
    OpenWindow(DisplayId),
    /// Removes a display the host made for this client, from its row's action.
    Remove(DisplayId),
    /// A display the host makes for the session.
    NewDisplay,
    Video(Video),
    Toggle(Toggle),
    Disconnect,
}

/// The displays a session's menu can offer.
#[derive(Clone, Copy, Debug, Default)]
pub struct Offers {
    /// Choosing among the host's displays.
    pub displays: bool,
    /// A display the host makes for the session.
    pub new_display: bool,
    /// Opening a display in a window of its own.
    pub windows: bool,
    /// Removing a display the host made for this client.
    pub remove: bool,
}

/// What the menu offers, from the session as it is now.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Status {
    /// The device's name.
    pub host: String,
    /// The stream in a few words: its format, size and rate.
    pub stream: String,
    /// The host's displays by id and name, and the one shown; empty when this client cannot
    /// switch them.
    pub displays: Vec<(DisplayId, String)>,
    pub shown: Option<DisplayId>,
    /// The displays that can open in a window of their own: shown in no window, while the
    /// session has room for another.
    pub open_new: Vec<DisplayId>,
    /// The displays the host made for this client, which it may remove.
    pub removable: Vec<DisplayId>,
    /// Whether the host can make a display for the session.
    pub new_display: bool,
    /// The video choices offered and the one in use; None when the client offers none, and no
    /// choice in use when the session's settings match neither.
    pub video: Option<Option<Video>>,
    /// The toggles this session has, and whether each is on.
    pub toggles: Vec<(Toggle, bool)>,
}

/// One part of the panel, where it sits from the panel's top left.
#[derive(Clone, Debug, PartialEq)]
pub enum Part {
    Title {
        at: Point,
    },
    Rule {
        y: f32,
    },
    Label {
        at: Point,
        text: &'static str,
    },
    /// The well a line of choices sits in.
    Well {
        rect: Rect,
    },
    /// The display dropdown's field, showing the display shown now.
    Field {
        rect: Rect,
        open: bool,
    },
    /// The dropdown's open list, which its options and rule sit in.
    List {
        rect: Rect,
    },
    /// A display in the open list, or New display. A display's row ends in its actions.
    Option {
        rect: Rect,
        item: Item,
        on: bool,
        /// How many action columns from the row's end its name keeps clear of.
        columns: usize,
    },
    /// One of a display row's actions, over the row's right end.
    Action {
        rect: Rect,
        item: Item,
    },
    /// The rule before New display.
    ListRule {
        rect: Rect,
    },
    Choice {
        rect: Rect,
        item: Item,
        on: bool,
    },
    Toggle {
        rect: Rect,
        toggle: Toggle,
        on: bool,
    },
    /// The note on the last row, with the room it has before Disconnect.
    Note {
        at: Point,
        width: f32,
    },
    Disconnect {
        rect: Rect,
    },
}

/// The panel laid out for a status.
#[derive(Clone, Debug, PartialEq)]
pub struct Layout {
    pub height: f32,
    /// What the display dropdown's open list adds to the height.
    pub list: f32,
    pub parts: Vec<Part>,
}

impl Layout {
    /// The panel for `status`, with the display dropdown's list open when `list` holds.
    pub fn new(status: &Status, list: bool) -> Self {
        let mut parts = Vec::new();
        let mut list_height = 0.0;
        let mut y = PAD;
        parts.push(Part::Title {
            at: Point { x: INSET, y },
        });
        y += TITLE;
        parts.push(Part::Rule { y: y + RULE / 2.0 });
        y += RULE;
        if !status.displays.is_empty() {
            parts.push(Part::Label {
                at: Point { x: INSET, y },
                text: "Display",
            });
            y += LABEL;
            let width = WIDTH - 2.0 * INSET;
            parts.push(Part::Field {
                rect: Rect {
                    x: INSET,
                    y,
                    width,
                    height: FIELD,
                },
                open: list,
            });
            y += FIELD;
            if list {
                let field_end = y;
                y += LIST_GAP.0;
                let top = y;
                // The list goes under its rows, once its height is known.
                let under = parts.len();
                y += LIST_PAD;
                let row = |y: f32| Rect {
                    x: INSET + LIST_PAD,
                    y,
                    width: width - 2.0 * LIST_PAD,
                    height: OPTION,
                };
                // Each kind of action keeps its column down the list: Remove at the row's end,
                // and the window's left of it when any row can be removed.
                let listed =
                    |ids: &[DisplayId]| status.displays.iter().any(|(id, _)| ids.contains(id));
                let window_column = usize::from(listed(&status.removable));
                for (id, _) in &status.displays {
                    let rect = row(y);
                    let column = |at: usize| Rect {
                        x: rect.x + rect.width - (ACTION_GAP + ACTION) * (at + 1) as f32,
                        y: rect.y + (OPTION - ACTION) / 2.0,
                        width: ACTION,
                        height: ACTION,
                    };
                    let actions: Vec<(usize, Item)> = [
                        status
                            .open_new
                            .contains(id)
                            .then_some((window_column, Item::OpenWindow(*id))),
                        status
                            .removable
                            .contains(id)
                            .then_some((0, Item::Remove(*id))),
                    ]
                    .into_iter()
                    .flatten()
                    .collect();
                    parts.push(Part::Option {
                        rect,
                        item: Item::Display(*id),
                        on: status.shown == Some(*id),
                        columns: actions.iter().map(|(at, _)| at + 1).max().unwrap_or(0),
                    });
                    // In reading order, left to right.
                    for (at, item) in actions {
                        parts.push(Part::Action {
                            rect: column(at),
                            item,
                        });
                    }
                    y += OPTION;
                }
                if status.new_display {
                    parts.push(Part::ListRule {
                        rect: Rect {
                            height: 1.0,
                            y: y + (LIST_RULE / 2.0).floor(),
                            ..row(y)
                        },
                    });
                    y += LIST_RULE;
                    parts.push(Part::Option {
                        rect: row(y),
                        item: Item::NewDisplay,
                        on: false,
                        columns: 0,
                    });
                    y += OPTION;
                }
                y += LIST_PAD;
                parts.insert(
                    under,
                    Part::List {
                        rect: Rect {
                            x: INSET,
                            y: top,
                            width,
                            height: y - top,
                        },
                    },
                );
                y += LIST_GAP.1;
                list_height = y - field_end - FIELD_GAP;
            } else {
                y += FIELD_GAP;
            }
        }
        if let Some(chosen) = status.video {
            parts.push(Part::Label {
                at: Point { x: INSET, y },
                text: "Video",
            });
            y += LABEL;
            let well = Rect {
                x: INSET,
                y,
                width: WIDTH - 2.0 * INSET,
                height: CHOICES - 6.0,
            };
            parts.push(Part::Well { rect: well });
            let videos = [Video::Quality, Video::Latency];
            let width = (well.width - 4.0) / videos.len() as f32;
            for (at, video) in videos.into_iter().enumerate() {
                parts.push(Part::Choice {
                    rect: Rect {
                        x: well.x + 2.0 + width * at as f32,
                        y: well.y + 2.0,
                        width,
                        height: well.height - 4.0,
                    },
                    item: Item::Video(video),
                    on: chosen == Some(video),
                });
            }
            y += CHOICES;
        }
        if !status.toggles.is_empty() {
            parts.push(Part::Rule { y: y + RULE / 2.0 });
            y += RULE;
            for &(toggle, on) in &status.toggles {
                parts.push(Part::Toggle {
                    rect: Rect {
                        x: 0.0,
                        y,
                        width: WIDTH,
                        height: ITEM,
                    },
                    toggle,
                    on,
                });
                y += ITEM;
            }
        }
        parts.push(Part::Rule { y: y + RULE / 2.0 });
        y += RULE;
        let disconnect = Rect {
            x: WIDTH - INSET - 124.0,
            y: y + 4.0,
            width: 124.0,
            height: END - 8.0,
        };
        parts.push(Part::Note {
            at: Point {
                x: INSET,
                y: y + END / 2.0,
            },
            width: disconnect.x - INSET - 8.0,
        });
        parts.push(Part::Disconnect { rect: disconnect });
        y += END;
        Self {
            height: y + PAD,
            list: list_height,
            parts,
        }
    }

    /// What acts at `point`, from the panel's top left: a row's action before the row.
    fn item_at(&self, point: Point) -> Option<Item> {
        let action = self.parts.iter().find_map(|part| match part {
            Part::Action { rect, item } if rect.contains(point) => Some(*item),
            _ => None,
        });
        action.or_else(|| {
            self.parts.iter().find_map(|part| match part {
                Part::Field { rect, .. } if rect.contains(point) => Some(Item::Displays),
                Part::Choice { rect, item, .. } | Part::Option { rect, item, .. }
                    if rect.contains(point) =>
                {
                    Some(*item)
                }
                Part::Toggle { rect, toggle, .. } if rect.contains(point) => {
                    Some(Item::Toggle(*toggle))
                }
                Part::Disconnect { rect } if rect.contains(point) => Some(Item::Disconnect),
                _ => None,
            })
        })
    }

    /// Everything that acts, each with the line it is on, in reading order.
    fn items(&self) -> Vec<(Item, f32)> {
        self.parts
            .iter()
            .filter_map(|part| match part {
                Part::Field { rect, .. } => Some((Item::Displays, rect.y)),
                // An action takes its row's line, so Left and Right walk into it and back.
                Part::Choice { rect, item, .. } | Part::Option { rect, item, .. } => {
                    Some((*item, rect.y))
                }
                Part::Action { rect, item } => Some((*item, rect.y - (OPTION - ACTION) / 2.0)),
                Part::Toggle { rect, toggle, .. } => Some((Item::Toggle(*toggle), rect.y)),
                Part::Disconnect { rect } => Some((Item::Disconnect, rect.y)),
                _ => None,
            })
            .collect()
    }
}

/// Keys that move about an open menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Left,
    Right,
    /// Enter or Space.
    Act,
    /// Esc.
    Close,
}

impl Key {
    /// The key with this USB HID usage, if the menu uses it.
    pub fn from_usage(usage: u16) -> Option<Self> {
        Some(match usage {
            0x52 => Self::Up,
            0x51 => Self::Down,
            0x50 => Self::Left,
            0x4f => Self::Right,
            // Enter, Space and the keypad's Enter.
            0x28 | 0x2c | 0x58 => Self::Act,
            0x29 => Self::Close,
            _ => return None,
        })
    }
}

/// What the window does with a pointer or key event the menu saw.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Outcome {
    /// Not the menu's: send it to the host.
    Host,
    /// The menu's; nothing else to do.
    Taken,
    /// The menu's: do what `Item` stands for.
    Act(Item),
    /// The menu's: the button was dragged, and its centre is now at this fraction of the window.
    Placed((f32, f32)),
}

/// A press on the button, and where it started.
#[derive(Clone, Copy, Debug)]
struct Press {
    from: Point,
    /// Where the button's centre was, and whether the press moved far enough to drag it.
    centre: Point,
    dragging: bool,
}

#[derive(Clone, Copy, Debug)]
struct Fade {
    from: f32,
    to: f32,
    since: Instant,
}

/// The menu's state, which the window changes on input and the render thread paints.
#[derive(Debug)]
pub struct Menu {
    /// Where the button's centre sits, as a fraction of the window; None for the top centre.
    at: Option<(f32, f32)>,
    /// Where a drag has the button's centre now, in units.
    dragged: Option<Point>,
    open: bool,
    /// Whether the display dropdown's list is open.
    list: bool,
    /// Whether the button shows while the menu is closed; the shortcut opens it either way.
    show_button: bool,
    pointer: Option<Point>,
    press: Option<Press>,
    /// The item the keyboard is on.
    focus: Option<Item>,
    fade: Fade,
    /// Fades take no time when the system asks for less motion.
    fade_time: Duration,
    /// The panel as last painted: its top left in units, and its layout.
    placed: Option<(Point, Layout)>,
}

impl Menu {
    /// A menu with its button at `at`, a fraction of the window, or the top centre, shown while
    /// closed only with `show_button`.
    pub fn new(at: Option<(f32, f32)>, show_button: bool, reduced_motion: bool) -> Self {
        Self {
            at: at.filter(|(x, y)| (0.0..=1.0).contains(x) && (0.0..=1.0).contains(y)),
            dragged: None,
            open: false,
            list: false,
            show_button,
            pointer: None,
            press: None,
            focus: None,
            fade: Fade {
                from: REST,
                to: REST,
                since: Instant::now(),
            },
            fade_time: if reduced_motion { Duration::ZERO } else { FADE },
            placed: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Whether the display dropdown's list is open, which the panel's layout follows.
    pub fn list_open(&self) -> bool {
        self.list
    }

    /// Whether anything shows: the button, unless it is turned off and the menu is closed.
    pub fn shows(&self) -> bool {
        self.show_button || self.open
    }

    /// Whether `point` is on the button, which counts only while it shows and the panel, when
    /// placed over it, does not cover it.
    fn on_button(&self, point: Point, window: (f32, f32)) -> bool {
        self.shows() && !self.over_panel(point) && self.button(window).contains(point)
    }

    /// Whether the button is pressed, and may be dragging.
    pub fn pressed(&self) -> bool {
        self.press.is_some()
    }

    /// Where the button is in a window of `window` units.
    pub fn button(&self, window: (f32, f32)) -> Rect {
        let centre = self.dragged.unwrap_or_else(|| match self.at {
            Some((x, y)) => Point {
                x: x * window.0,
                y: y * window.1,
            },
            None => Point {
                x: window.0 / 2.0,
                y: EDGE + BUTTON / 2.0,
            },
        });
        let clamp = |centre: f32, size: f32| {
            let low = EDGE + BUTTON / 2.0;
            let high = (size - EDGE - BUTTON / 2.0).max(low);
            centre.clamp(low, high) - BUTTON / 2.0
        };
        Rect {
            x: clamp(centre.x, window.0).round(),
            y: clamp(centre.y, window.1).round(),
            width: BUTTON,
            height: BUTTON,
        }
    }

    /// Where a panel `height` units tall goes in a window of `window` units: below the button,
    /// or above it when there is no room below. With room on neither side it goes as low as fits,
    /// over the button, so all of it stays in reach.
    pub fn panel_at(&self, window: (f32, f32), height: f32) -> Point {
        let button = self.button(window);
        let x = (button.x + BUTTON / 2.0 - WIDTH / 2.0)
            .min(window.0 - EDGE - WIDTH)
            .max(EDGE);
        let below = button.y + BUTTON + EDGE;
        let above = button.y - EDGE - height;
        let lowest = window.1 - EDGE - height;
        let y = if below <= lowest || above < EDGE {
            below.min(lowest).max(EDGE)
        } else {
            above
        };
        Point {
            x: x.round(),
            y: y.round(),
        }
    }

    /// Where to paint `layout`: by the button as if its list were closed, moved up only as far
    /// as the open list needs, so the list unrolls in place.
    pub fn place_panel(&self, window: (f32, f32), layout: &Layout) -> Point {
        let closed = self.panel_at(window, layout.height - layout.list);
        Point {
            x: closed.x,
            y: closed
                .y
                .min(window.1 - EDGE - layout.height)
                .max(EDGE)
                .round(),
        }
    }

    /// Notes the panel the render thread painted, at `at`, for the pointer to find.
    pub fn painted(&mut self, at: Point, layout: Layout) {
        self.placed = Some((at, layout));
    }

    /// The button's state for painting: hovered, pressed or dragged, and open.
    pub fn looks(&self, window: (f32, f32)) -> Looks {
        let over = self
            .pointer
            .is_some_and(|pointer| self.on_button(pointer, window));
        Looks {
            hover: over && self.press.is_none(),
            dragging: self.press.is_some_and(|press| press.dragging),
            open: self.open,
            hovered_item: if self.open {
                self.pointer.and_then(|pointer| self.item_at(pointer))
            } else {
                None
            },
            focus: self.focus.filter(|_| self.open),
            list: self.list && self.open,
        }
    }

    /// What the window shows of the menu, to tell whether an event changed it.
    pub fn seen(&self, window: (f32, f32)) -> (Rect, Looks, f32) {
        (self.button(window), self.looks(window), self.fade.to)
    }

    /// The button's opacity at `now`.
    pub fn opacity(&self, now: Instant) -> f32 {
        let Fade { from, to, since } = self.fade;
        if self.fade_time.is_zero() {
            return to;
        }
        let done = (now.saturating_duration_since(since).as_secs_f32()
            / self.fade_time.as_secs_f32())
        .min(1.0);
        // Eases out: quick at first, settling at the end.
        let eased = 1.0 - (1.0 - done).powi(3);
        from + (to - from) * eased
    }

    /// When the fade under way ends, or None when the button is still.
    pub fn fading_until(&self, now: Instant) -> Option<Instant> {
        let end = self.fade.since + self.fade_time;
        (self.fade.from != self.fade.to && now < end).then_some(end)
    }

    fn item_at(&self, point: Point) -> Option<Item> {
        let (at, layout) = self.placed.as_ref()?;
        layout.item_at(Point {
            x: point.x - at.x,
            y: point.y - at.y,
        })
    }

    fn over_panel(&self, point: Point) -> bool {
        self.open
            && self.placed.as_ref().is_some_and(|(at, layout)| {
                Rect {
                    x: at.x,
                    y: at.y,
                    width: WIDTH,
                    height: layout.height,
                }
                .contains(point)
            })
    }

    /// Brings the button to full strength while it is near the pointer, pressed or open, and
    /// back to rest otherwise. The window calls it after every change.
    pub fn refade(&mut self, window: (f32, f32), now: Instant) {
        // A hidden button has nothing to fade.
        if !self.shows() {
            self.fade = Fade {
                from: REST,
                to: REST,
                since: now,
            };
            return;
        }
        let near = self.open
            || self.press.is_some()
            || self
                .pointer
                .is_some_and(|pointer| self.button(window).distance(pointer) <= NEAR);
        let to = if near { 1.0 } else { REST };
        if to != self.fade.to {
            self.fade = Fade {
                from: self.opacity(now),
                to,
                since: now,
            };
        }
    }

    /// The pointer moved to `point` in a window of `window` units.
    pub fn moved(&mut self, point: Point, window: (f32, f32), now: Instant) -> Outcome {
        self.pointer = Some(point);
        let outcome = match &mut self.press {
            Some(press) => {
                let moved = (point.x - press.from.x).hypot(point.y - press.from.y);
                press.dragging |= moved > DRAG;
                if press.dragging {
                    self.dragged = Some(Point {
                        x: press.centre.x + point.x - press.from.x,
                        y: press.centre.y + point.y - press.from.y,
                    });
                }
                Outcome::Taken
            }
            None if self.open => Outcome::Taken,
            None => Outcome::Host,
        };
        self.refade(window, now);
        outcome
    }

    /// The pointer left the window.
    pub fn left(&mut self, window: (f32, f32), now: Instant) {
        self.pointer = None;
        self.refade(window, now);
    }

    /// The main button went down or up at `point`. Other buttons and the wheel go through
    /// [`Menu::other`].
    pub fn click(&mut self, point: Point, down: bool, window: (f32, f32), now: Instant) -> Outcome {
        self.pointer = Some(point);
        let button = self.button(window);
        let outcome = if down {
            if self.on_button(point, window) {
                self.press = Some(Press {
                    from: point,
                    centre: Point {
                        x: button.x + BUTTON / 2.0,
                        y: button.y + BUTTON / 2.0,
                    },
                    dragging: false,
                });
                Outcome::Taken
            } else if self.open {
                if !self.over_panel(point) {
                    self.close();
                }
                Outcome::Taken
            } else {
                Outcome::Host
            }
        } else if let Some(press) = self.press.take() {
            if press.dragging {
                let centre = self.button(window);
                self.dragged = None;
                let at = (
                    (centre.x + BUTTON / 2.0) / window.0,
                    (centre.y + BUTTON / 2.0) / window.1,
                );
                self.at = Some(at);
                Outcome::Placed(at)
            } else {
                self.toggle();
                Outcome::Taken
            }
        } else if self.open {
            match self.item_at(point) {
                Some(item) => self.act(item),
                None => Outcome::Taken,
            }
        } else {
            Outcome::Host
        };
        self.refade(window, now);
        outcome
    }

    /// Another button or the wheel at `point`: the menu's over the button or while it is open.
    pub fn other(&self, point: Point, window: (f32, f32)) -> Outcome {
        if self.open || self.press.is_some() || self.on_button(point, window) {
            Outcome::Taken
        } else {
            Outcome::Host
        }
    }

    /// Whether the pointer at `point` shows as this machine's arrow rather than the host's.
    pub fn arrow(&self, point: Point, window: (f32, f32)) -> bool {
        self.open || self.press.is_some() || self.on_button(point, window)
    }

    /// Opens the menu, or closes it.
    pub fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.open = true;
            self.focus = None;
            // Placed afresh by the button, once painted.
            self.placed = None;
        }
    }

    /// Closes the menu and lets go of the button, whose release may never come once the window
    /// loses focus.
    pub fn close(&mut self) {
        self.open = false;
        self.list = false;
        self.focus = None;
        self.press = None;
        self.dragged = None;
    }

    /// Closes the display list, giving the keyboard back to its field when it was in the list.
    fn close_list(&mut self) {
        self.list = false;
        if matches!(
            self.focus,
            Some(Item::Display(_) | Item::OpenWindow(_) | Item::Remove(_) | Item::NewDisplay)
        ) {
            self.focus = Some(Item::Displays);
        }
    }

    /// A key while the menu is open.
    pub fn key(&mut self, key: Key) -> Outcome {
        if !self.open {
            return Outcome::Host;
        }
        if key == Key::Close {
            // The list closes first, then the menu.
            if self.list {
                self.close_list();
            } else {
                self.close();
            }
            return Outcome::Taken;
        }
        let Some((_, layout)) = &self.placed else {
            return Outcome::Taken;
        };
        let items = layout.items();
        let at = self
            .focus
            .and_then(|focus| items.iter().position(|(item, _)| *item == focus));
        let line = |at: usize| items[at].1;
        let moved = match (key, at) {
            (Key::Act, Some(at)) => return self.act(items[at].0),
            // Close went above.
            (Key::Act | Key::Close, _) => return Outcome::Taken,
            (_, None) => Some(0),
            (Key::Left, Some(at)) => (at > 0 && line(at - 1) == line(at)).then(|| at - 1),
            (Key::Right, Some(at)) => {
                (at + 1 < items.len() && line(at + 1) == line(at)).then_some(at + 1)
            }
            // The first item on the next line, or the last item on the line before.
            (Key::Down, Some(at)) => (at + 1..items.len()).find(|&next| line(next) > line(at)),
            (Key::Up, Some(at)) => {
                (0..at)
                    .rev()
                    .find(|&before| line(before) < line(at))
                    .map(|before| {
                        (0..=before)
                            .find(|&first| line(first) == line(before))
                            .unwrap_or(before)
                    })
            }
        };
        if let Some(moved) = moved.filter(|&moved| moved < items.len()) {
            self.focus = Some(items[moved].0);
        }
        Outcome::Taken
    }

    /// The display field opens or closes its list. Anything else closes the list; choosing a
    /// display, the video or Disconnect closes the menu too, while a toggle leaves it open to
    /// show its new state.
    fn act(&mut self, item: Item) -> Outcome {
        match item {
            Item::Displays => {
                if self.list {
                    self.close_list();
                } else {
                    self.list = true;
                }
                return Outcome::Taken;
            }
            Item::Toggle(_) => self.close_list(),
            _ => self.close(),
        }
        Outcome::Act(item)
    }
}

/// How the button and panel look now.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Looks {
    pub hover: bool,
    pub dragging: bool,
    pub open: bool,
    pub hovered_item: Option<Item>,
    pub focus: Option<Item>,
    /// Whether the display dropdown's list is open.
    pub list: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: (f32, f32) = (1280.0, 720.0);

    fn status() -> Status {
        Status {
            host: "Mac Studio".to_owned(),
            stream: "HEVC 4:4:4 · 2560×1440 · 60 fps".to_owned(),
            displays: vec![
                (DisplayId(1), "Built-in".to_owned()),
                (DisplayId(2), "Studio Display".to_owned()),
            ],
            shown: Some(DisplayId(1)),
            open_new: vec![DisplayId(2)],
            removable: Vec::new(),
            new_display: true,
            video: Some(Some(Video::Quality)),
            toggles: vec![(Toggle::Fullscreen, false), (Toggle::Stats, true)],
        }
    }

    /// What the render thread does with the menu on each frame.
    fn paint(menu: &mut Menu, status: &Status, window: (f32, f32)) {
        let layout = Layout::new(status, menu.list_open());
        let at = menu.place_panel(window, &layout);
        menu.painted(at, layout);
    }

    /// A menu as the render thread leaves it after painting `status`.
    fn painted(status: &Status) -> Menu {
        let mut menu = Menu::new(None, true, true);
        paint(&mut menu, status, WINDOW);
        menu
    }

    /// A click at `point`, pressed and let go.
    fn click(menu: &mut Menu, point: Point) -> Outcome {
        let now = Instant::now();
        assert_eq!(menu.click(point, true, WINDOW, now), Outcome::Taken);
        menu.click(point, false, WINDOW, now)
    }

    fn centre(rect: Rect) -> Point {
        Point {
            x: rect.x + rect.width / 2.0,
            y: rect.y + rect.height / 2.0,
        }
    }

    fn rect_of(menu: &Menu, wanted: Item) -> Rect {
        let (at, layout) = menu.placed.as_ref().unwrap();
        let rect = layout
            .parts
            .iter()
            .find_map(|part| match part {
                Part::Choice { rect, item, .. } | Part::Option { rect, item, .. }
                    if *item == wanted =>
                {
                    Some(*rect)
                }
                Part::Field { rect, .. } if wanted == Item::Displays => Some(*rect),
                Part::Toggle { rect, toggle, .. } if Item::Toggle(*toggle) == wanted => Some(*rect),
                Part::Disconnect { rect } if wanted == Item::Disconnect => Some(*rect),
                _ => None,
            })
            .unwrap();
        Rect {
            x: rect.x + at.x,
            y: rect.y + at.y,
            ..rect
        }
    }

    #[test]
    fn the_button_starts_at_the_top_centre_and_stays_in_the_window() {
        let menu = Menu::new(None, true, true);
        let button = menu.button(WINDOW);
        assert_eq!((button.x, button.y), (626.0, 8.0));
        let menu = Menu::new(Some((1.0, 1.0)), true, true);
        let button = menu.button(WINDOW);
        assert_eq!(
            (button.x + BUTTON, button.y + BUTTON),
            (1280.0 - EDGE, 720.0 - EDGE)
        );
        // A stored place out of range is the default.
        assert_eq!(
            Menu::new(Some((3.0, 0.5)), true, true).button(WINDOW).y,
            8.0
        );
    }

    #[test]
    fn a_click_opens_and_closes_and_never_reaches_the_host() {
        let now = Instant::now();
        let mut menu = painted(&status());
        let button = centre(menu.button(WINDOW));
        assert_eq!(menu.click(button, true, WINDOW, now), Outcome::Taken);
        assert_eq!(menu.click(button, false, WINDOW, now), Outcome::Taken);
        assert!(menu.is_open());
        assert_eq!(menu.click(button, true, WINDOW, now), Outcome::Taken);
        assert_eq!(menu.click(button, false, WINDOW, now), Outcome::Taken);
        assert!(!menu.is_open());

        let away = Point { x: 40.0, y: 600.0 };
        assert_eq!(menu.click(away, true, WINDOW, now), Outcome::Host);
        assert_eq!(menu.other(button, WINDOW), Outcome::Taken);
        assert_eq!(menu.other(away, WINDOW), Outcome::Host);

        menu.toggle();
        assert_eq!(
            menu.click(away, true, WINDOW, now),
            Outcome::Taken,
            "a click outside closes it"
        );
        assert!(!menu.is_open());
        assert_eq!(menu.click(away, false, WINDOW, now), Outcome::Host);
    }

    #[test]
    fn items_act_where_they_are_painted() {
        let status = status();
        let mut menu = Menu::new(None, true, true);
        menu.toggle();
        paint(&mut menu, &status, WINDOW);
        let stats = centre(rect_of(&menu, Item::Toggle(Toggle::Stats)));
        assert_eq!(
            click(&mut menu, stats),
            Outcome::Act(Item::Toggle(Toggle::Stats))
        );
        assert!(menu.is_open(), "a toggle leaves it open");
        let field = centre(rect_of(&menu, Item::Displays));
        assert_eq!(click(&mut menu, field), Outcome::Taken);
        assert!(
            menu.is_open() && menu.list_open(),
            "the field opens its list"
        );
        paint(&mut menu, &status, WINDOW);
        let other = centre(rect_of(&menu, Item::Display(DisplayId(2))));
        assert_eq!(
            click(&mut menu, other),
            Outcome::Act(Item::Display(DisplayId(2)))
        );
        assert!(!menu.is_open(), "a display closes it");
        assert!(!menu.list_open());
    }

    #[test]
    fn the_list_unrolls_in_place_and_shows_every_display() {
        let mut status = status();
        status.displays = (1..=4)
            .map(|id| (DisplayId(id), format!("Display {id}")))
            .collect();
        let mut menu = Menu::new(None, true, true);
        menu.toggle();
        paint(&mut menu, &status, WINDOW);
        let (closed_at, closed) = menu.placed.clone().unwrap();
        let options = |layout: &Layout| {
            layout
                .items()
                .into_iter()
                .filter(|(item, _)| matches!(item, Item::Display(_) | Item::NewDisplay))
                .map(|(item, _)| item)
                .collect::<Vec<_>>()
        };
        assert!(options(&closed).is_empty());
        let field = centre(rect_of(&menu, Item::Displays));
        assert_eq!(click(&mut menu, field), Outcome::Taken);
        paint(&mut menu, &status, WINDOW);
        let (open_at, open) = menu.placed.clone().unwrap();
        assert_eq!(open_at, closed_at, "the panel stays put");
        let mut listed: Vec<_> = (1..=4).map(|id| Item::Display(DisplayId(id))).collect();
        listed.push(Item::NewDisplay);
        assert_eq!(options(&open), listed, "New comes last");
        assert!(open.height > closed.height);

        // Near the bottom the panel opens above the button, and moves up only as far as the
        // list needs to stay in the window.
        let mut low = Menu::new(Some((0.5, 0.95)), true, true);
        low.toggle();
        paint(&mut low, &status, WINDOW);
        let closed_at = low.placed.as_ref().unwrap().0;
        low.key(Key::Down);
        assert_eq!(low.key(Key::Act), Outcome::Taken);
        paint(&mut low, &status, WINDOW);
        let (at, layout) = low.placed.as_ref().unwrap();
        assert_eq!(
            at.y,
            (WINDOW.1 - EDGE - layout.height).min(closed_at.y).round()
        );
        assert!(at.y >= EDGE);
    }

    #[test]
    fn dragging_the_button_moves_it_and_keeps_its_place() {
        let now = Instant::now();
        let mut menu = Menu::new(None, true, true);
        let start = centre(menu.button(WINDOW));
        menu.click(start, true, WINDOW, now);
        let a_little = Point {
            x: start.x + 2.0,
            y: start.y,
        };
        assert_eq!(menu.moved(a_little, WINDOW, now), Outcome::Taken);
        assert_eq!(menu.button(WINDOW).x, 626.0, "not yet a drag");
        let there = Point { x: 320.0, y: 360.0 };
        menu.moved(there, WINDOW, now);
        assert!(menu.looks(WINDOW).dragging);
        assert_eq!(
            menu.click(there, false, WINDOW, now),
            Outcome::Placed((0.25, 0.5))
        );
        assert!(!menu.is_open(), "a drag does not open it");
        assert_eq!(centre(menu.button(WINDOW)), there);
    }

    #[test]
    fn the_open_panel_follows_its_button() {
        let status = status();
        let mut menu = Menu::new(Some((0.5, 0.95)), true, true);
        menu.toggle();
        paint(&mut menu, &status, WINDOW);
        // The window grows, as when the menu turns full screen on.
        let tall = (1600.0, 1000.0);
        paint(&mut menu, &status, tall);
        let (at, layout) = menu.placed.as_ref().unwrap();
        let button = menu.button(tall);
        assert_eq!(at.y + layout.height + EDGE, button.y, "still just above it");
    }

    #[test]
    fn keys_move_by_line_and_act() {
        let status = status();
        let mut menu = painted(&status);
        assert_eq!(menu.key(Key::Down), Outcome::Host, "closed");
        menu.toggle();
        paint(&mut menu, &status, WINDOW);
        menu.key(Key::Down);
        assert_eq!(menu.focus, Some(Item::Displays));
        menu.key(Key::Down);
        menu.key(Key::Right);
        assert_eq!(menu.focus, Some(Item::Video(Video::Latency)));
        menu.key(Key::Right);
        assert_eq!(
            menu.focus,
            Some(Item::Video(Video::Latency)),
            "the end of its line"
        );
        menu.key(Key::Down);
        menu.key(Key::Down);
        assert_eq!(menu.focus, Some(Item::Toggle(Toggle::Stats)));
        menu.key(Key::Up);
        menu.key(Key::Up);
        assert_eq!(
            menu.focus,
            Some(Item::Video(Video::Quality)),
            "the start of the line above"
        );
        menu.key(Key::Up);
        assert_eq!(menu.key(Key::Act), Outcome::Taken);
        assert!(menu.list_open());
        paint(&mut menu, &status, WINDOW);
        menu.key(Key::Down);
        menu.key(Key::Down);
        menu.key(Key::Down);
        assert_eq!(menu.focus, Some(Item::NewDisplay));
        assert_eq!(menu.key(Key::Close), Outcome::Taken);
        assert!(
            menu.is_open() && !menu.list_open(),
            "Esc closes the list first"
        );
        assert_eq!(menu.focus, Some(Item::Displays));
        paint(&mut menu, &status, WINDOW);
        menu.key(Key::Act);
        paint(&mut menu, &status, WINDOW);
        menu.key(Key::Down);
        menu.key(Key::Down);
        assert_eq!(
            menu.key(Key::Act),
            Outcome::Act(Item::Display(DisplayId(2)))
        );
        assert!(!menu.is_open());
        menu.toggle();
        assert_eq!(menu.key(Key::Close), Outcome::Taken);
        assert!(!menu.is_open());
    }

    #[test]
    fn the_button_fades_in_near_the_pointer() {
        let start = Instant::now();
        let mut menu = Menu::new(None, true, false);
        assert_eq!(menu.opacity(start), REST);
        let near = Point { x: 640.0, y: 100.0 };
        menu.moved(near, WINDOW, start);
        assert!(menu.fading_until(start).is_some());
        let half = menu.opacity(start + FADE / 2);
        assert!(REST < half && half < 1.0, "{half}");
        let done = start + FADE;
        assert_eq!(menu.opacity(done), 1.0);
        assert_eq!(menu.fading_until(done), None);
        menu.moved(Point { x: 640.0, y: 400.0 }, WINDOW, done);
        assert_eq!(menu.opacity(done + FADE), REST);

        let mut still = Menu::new(None, true, true);
        still.moved(near, WINDOW, start);
        assert_eq!(still.opacity(start), 1.0, "no fade with less motion");
    }

    #[test]
    fn the_panel_opens_above_the_button_near_the_bottom() {
        let layout = Layout::new(&status(), false);
        let low = Menu::new(Some((0.5, 0.95)), true, true);
        let at = low.panel_at(WINDOW, layout.height);
        assert!(at.y + layout.height <= low.button(WINDOW).y);
        let top = Menu::new(None, true, true);
        assert!(top.panel_at(WINDOW, layout.height).y > top.button(WINDOW).y);
        // Room on neither side: it stays whole in the window.
        let short = (1280.0, 500.0);
        let middle = Menu::new(Some((0.5, 0.5)), true, true);
        let at = middle.panel_at(short, 400.0);
        assert!(at.y >= EDGE && at.y + 400.0 <= short.1 - EDGE, "{at:?}");
    }

    #[test]
    fn a_panel_over_the_button_takes_its_clicks() {
        let short = (1280.0, 400.0);
        let mut menu = Menu::new(Some((0.5, 0.5)), true, true);
        menu.toggle();
        let layout = Layout::new(&status(), false);
        let at = menu.panel_at(short, layout.height);
        menu.painted(at, layout);
        let button = menu.button(short);
        let on = Point {
            x: button.x + 4.0,
            y: button.y + 4.0,
        };
        assert!(menu.over_panel(on), "the panel covers the button");
        let now = Instant::now();
        menu.click(on, true, short, now);
        menu.click(on, false, short, now);
        assert!(menu.is_open(), "the click was the panel's");
    }

    #[test]
    fn a_hidden_button_shows_only_with_the_menu_open() {
        let mut menu = Menu::new(None, false, true);
        let button = menu.button(WINDOW);
        let on = Point {
            x: button.x + 4.0,
            y: button.y + 4.0,
        };
        let now = Instant::now();
        assert!(!menu.shows());
        assert_eq!(menu.click(on, true, WINDOW, now), Outcome::Host);
        assert!(!menu.arrow(on, WINDOW));
        menu.toggle();
        assert!(menu.shows() && menu.arrow(on, WINDOW));
        menu.close();
        assert!(!menu.shows());
    }

    #[test]
    fn absent_controls_leave_no_rows() {
        let mut status = status();
        status.displays.clear();
        status.video = None;
        status.toggles.clear();
        let bare = Layout::new(&status, true);
        assert_eq!(bare.items(), [(Item::Disconnect, bare.items()[0].1)]);
    }
}
