//! Input for one session window. Native callbacks translate coordinates and keys before
//! dispatch, then apply the returned window operations after dropping their state borrow.

use std::sync::Arc;
use std::time::Instant;

use deskstream_proto::control::{Display, DisplayId, Slot};
use deskstream_proto::input::{InputEvent, MouseButton};

use crate::geometry::{Rect, letterbox, normalize};
use crate::held::{Held, KeyUse, Shortcut};
use crate::menu::{self, Item, Menu, Outcome, Point};
use crate::render::Shared;
use crate::settings::Mode;
use crate::sound::Sound;
use crate::wheel::Wheel;
use crate::{displays, keymap};

#[cfg(any(windows, target_os = "macos"))]
mod native;
#[cfg(any(windows, target_os = "macos"))]
pub(crate) use native::{Ending, Window};

/// Hit testing uses logical units. Video positions use the pixel under the pointer,
/// preserving fractional points on high resolution displays.
#[derive(Clone, Copy)]
pub struct Position {
    pub point: Point,
    pub pixel: (i32, i32),
    /// Where the pointer is on another session window's picture. The window a button went down
    /// in keeps getting the mouse, so a drag reaches the other displays only through this.
    pub elsewhere: Option<Spot>,
}

/// A normalized position on the picture of stream `slot`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Spot {
    pub slot: Slot,
    pub x: u16,
    pub y: u16,
}

pub enum Event {
    Key {
        usage: u16,
        down: bool,
    },
    Button {
        button: MouseButton,
        down: bool,
        at: Position,
    },
    Move(Position),
    Leave,
    Scroll {
        at: Option<Point>,
        delta: Delta,
    },
    LostFocus,
}

pub enum Delta {
    /// Already in protocol wheel units.
    Wheel(i32, i32),
    /// Converted only after hit testing, so the menu never contributes partial notches.
    Fractional { dx: f64, dy: f64, precise: bool },
}

#[derive(Debug, PartialEq)]
pub enum Show {
    Next,
    Number(u8),
    Display(DisplayId),
}

impl Show {
    pub fn choose(
        self,
        displays: &[Display],
        current: DisplayId,
        elsewhere: &[DisplayId],
    ) -> Option<DisplayId> {
        match self {
            Self::Next => displays::next_free(displays, current, elsewhere),
            Self::Number(n) => displays::numbered_at(displays, n.into()),
            Self::Display(id) => Some(id),
        }
    }
}

/// Operations that depend on the platform or the session's other windows.
#[derive(Debug, PartialEq)]
pub enum Command {
    ToggleFullscreen,
    ToggleMicrophone,
    Show(Show),
    MakeDisplay,
    OpenWindow(Option<DisplayId>),
    RemoveDisplay(DisplayId),
    Video(Mode),
    Disconnect,
}

#[derive(Debug, PartialEq)]
pub enum Action {
    Window(Command),
    SaveMenuButton((f32, f32)),
    SetSound(bool),
    ToggleClipboard,
    SendFiles,
    CancelFiles,
}

#[derive(Default, Debug, PartialEq)]
#[must_use]
pub struct Effects {
    pub input: Option<InputEvent>,
    /// The stream `input` goes through when it is not this window's.
    pub through: Option<Slot>,
    pub capture: Option<bool>,
    pub cursor_dirty: bool,
    pub action: Option<Action>,
}

pub struct Controller {
    shared: Arc<Shared>,
    // Fixed for the session so a key's release goes out as its press did.
    swap: bool,
    sound: Option<Sound>,
    held: Held,
    wheel: Wheel,
    /// The last move sent, with the stream it went through when not this window's.
    last_pointer: Option<(Option<Slot>, u16, u16)>,
}

impl Controller {
    pub fn new(shared: Arc<Shared>, swap: bool, sound: Option<Sound>) -> Self {
        Self {
            shared,
            swap,
            sound,
            held: Held::default(),
            wheel: Wheel::default(),
            last_pointer: None,
        }
    }

    pub fn video_rect(&self) -> Rect {
        let (window, video) = (self.shared.window_size(), self.shared.video_size());
        letterbox(window.0, window.1, video.0, video.1)
    }

    /// The stream a position goes through when it is not this window's, and the position there.
    /// Only a drag from this window's picture goes on in another window.
    fn position(&self, at: Position) -> (Option<Slot>, u16, u16) {
        match at.elsewhere {
            Some(Spot { slot, x, y }) if self.held.any_button() => (Some(slot), x, y),
            _ => {
                let (x, y) = normalize(self.video_rect(), at.pixel.0, at.pixel.1);
                (None, x, y)
            }
        }
    }

    pub fn handle(&mut self, event: Event) -> Effects {
        let mut effects = Effects::default();
        match event {
            Event::Key { usage, down } => self.key(usage, down, &mut effects),
            Event::Button { button, down, at } => self.button(button, down, at, &mut effects),
            Event::Move(at) => {
                let outcome = self.menu(&mut effects, |menu| menu.moved(at.point, Instant::now()));
                if outcome == Outcome::Host {
                    let position = self.position(at);
                    if self.last_pointer.replace(position) != Some(position) {
                        let (through, x, y) = position;
                        effects.input = Some(InputEvent::PointerMove { x, y });
                        effects.through = through;
                    }
                }
            }
            Event::Leave => self.shared.with_menu(|menu| menu.left(Instant::now())),
            Event::Scroll { at, delta } => {
                let taken = at.is_some_and(|point| {
                    self.shared
                        .with_menu(|menu| menu.other(point) != Outcome::Host)
                });
                if !taken {
                    let scroll = match delta {
                        Delta::Wheel(dx, dy) => Some((dx, dy)),
                        Delta::Fractional { dx, dy, precise } => self.wheel.scroll(dx, dy, precise),
                    };
                    effects.input = scroll.map(|(dx, dy)| InputEvent::Scroll { dx, dy });
                }
            }
            Event::LostFocus => {
                self.menu(&mut effects, |menu| menu.close());
                self.held.clear();
                self.wheel.reset();
                self.last_pointer = None;
                effects.input = Some(InputEvent::ReleaseAll);
                effects.capture = Some(false);
            }
        }
        effects
    }

    fn menu<R>(&mut self, effects: &mut Effects, change: impl FnOnce(&mut Menu) -> R) -> R {
        let arrow = |menu: &Menu| (menu.is_open(), menu.pressed(), menu.button());
        let (before, result, after) = self.shared.with_menu(|menu| {
            let before = arrow(menu);
            let result = change(menu);
            (before, result, arrow(menu))
        });
        effects.cursor_dirty = before != after;
        if before.0 != after.0 {
            // Keys held across either transition stay local until physically released.
            self.held.keep_from_host();
            if after.0 {
                self.wheel.reset();
                effects.input = Some(InputEvent::ReleaseAll);
            }
            effects.capture = Some(after.1);
        }
        result
    }

    fn key(&mut self, usage: u16, down: bool, effects: &mut Effects) {
        // Shortcuts depend on physical keys, before the host's Command/Control swap.
        match self.held.key(usage, down) {
            KeyUse::Shortcut(shortcut) => return self.shortcut(shortcut, effects),
            KeyUse::Ignore => return,
            KeyUse::Host => {}
        }
        let outcome = self.menu(effects, |menu| {
            if !menu.is_open() {
                return Outcome::Host;
            }
            match menu::Key::from_usage(usage) {
                Some(key) if down => menu.key(key),
                _ => Outcome::Taken,
            }
        });
        match outcome {
            Outcome::Host => {
                effects.input = Some(InputEvent::Key {
                    usage: keymap::for_host(usage, self.swap),
                    down,
                })
            }
            Outcome::Act(item) => self.act(item, effects),
            _ => {}
        }
    }

    fn button(&mut self, button: MouseButton, down: bool, at: Position, effects: &mut Effects) {
        // A host drag ends on the host even when released over the menu.
        let release = !down && self.held.holds(button);
        let outcome = if release {
            Outcome::Host
        } else {
            self.menu(effects, |menu| match button {
                MouseButton::Left => menu.click(at.point, down, Instant::now()),
                _ => menu.other(at.point),
            })
        };
        match outcome {
            Outcome::Host if down || release => {
                let (through, x, y) = self.position(at);
                effects.input = Some(InputEvent::Button { button, down, x, y });
                effects.through = through;
                self.held.button(button, down);
            }
            // A release whose press the menu took stays local.
            Outcome::Host | Outcome::Taken => {}
            Outcome::Act(item) => self.act(item, effects),
            Outcome::Placed(at) => effects.action = Some(Action::SaveMenuButton(at)),
        }
        effects.capture =
            Some(self.held.any_button() || self.shared.with_menu(|menu| menu.pressed()));
    }

    fn act(&mut self, item: Item, effects: &mut Effects) {
        let command = match item {
            Item::Displays => return,
            Item::Display(id) => Command::Show(Show::Display(id)),
            Item::OpenWindow(id) => Command::OpenWindow(Some(id)),
            Item::Remove(id) => Command::RemoveDisplay(id),
            Item::NewDisplay => Command::MakeDisplay,
            Item::Video(mode) => Command::Video(mode),
            Item::Disconnect => Command::Disconnect,
            Item::Toggle(toggle) => return self.shortcut(toggle.shortcut(), effects),
        };
        effects.action = Some(Action::Window(command));
    }

    fn shortcut(&mut self, shortcut: Shortcut, effects: &mut Effects) {
        effects.action = Some(match shortcut {
            Shortcut::ToggleFullscreen => Action::Window(Command::ToggleFullscreen),
            Shortcut::Disconnect => Action::Window(Command::Disconnect),
            Shortcut::ToggleStats => return self.shared.toggle_stats(),
            Shortcut::ToggleMute => {
                let Some(sound) = &self.sound else {
                    tracing::debug!("no sound to mute");
                    return;
                };
                let muted = sound.toggle_mute(|on| effects.action = Some(Action::SetSound(on)));
                tracing::debug!(muted, "sound toggled");
                self.shared.wake.notify_one();
                return;
            }
            Shortcut::ToggleMicrophone => Action::Window(Command::ToggleMicrophone),
            Shortcut::ToggleClipboard => Action::ToggleClipboard,
            Shortcut::SendFiles => Action::SendFiles,
            Shortcut::CancelFiles => Action::CancelFiles,
            Shortcut::NextDisplay => Action::Window(Command::Show(Show::Next)),
            Shortcut::ShowDisplay(n) => Action::Window(Command::Show(Show::Number(n))),
            Shortcut::MadeDisplay => Action::Window(Command::MakeDisplay),
            Shortcut::NewWindow => Action::Window(Command::OpenWindow(None)),
            Shortcut::Menu => return self.menu(effects, |menu| menu.toggle()),
        });
    }
}

#[cfg(test)]
mod tests;
