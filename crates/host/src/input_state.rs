//! Turns the client's input events into the event sequence macOS expects. macOS events are not
//! independent: every key and mouse event carries the combined modifier flags, a pointer move
//! with a button held is a drag, and a double click is a second press that says it is one. This
//! keeps that state so the injector only has to post what it is given.

use std::time::{Duration, Instant};

use macstream_proto::input::{InputEvent, MouseButton, SCROLL_NOTCH};
use macstream_proto::keys::{self, Modifier};

/// A second press within this time and distance counts as a double click. 500 ms is the macOS
/// default; the distance is in normalized pointer units, about four points on a 1440p display.
const DOUBLE_CLICK_TIME: Duration = Duration::from_millis(500);
const DOUBLE_CLICK_SLOP: u16 = 200;

/// Pixels scrolled per wheel notch, about what a Mac mouse wheel scrolls in a text view.
const PIXELS_PER_NOTCH: i32 = 40;

/// Modifier flags with the bit values of `CGEventFlags`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Flags(pub u64);

impl Flags {
    pub const CAPS_LOCK: u64 = 0x1_0000;
    pub const SHIFT: u64 = 0x2_0000;
    pub const CONTROL: u64 = 0x4_0000;
    pub const OPTION: u64 = 0x8_0000;
    pub const COMMAND: u64 = 0x10_0000;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MouseKind {
    Move,
    Down,
    Up,
    Drag,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Key {
        keycode: u16,
        down: bool,
        flags: Flags,
    },
    /// A modifier key changed; macOS posts these as flags-changed events.
    Modifier { keycode: u16, flags: Flags },
    /// `clicks` is the click count of a press and its release, 0 for moves and drags.
    Mouse {
        kind: MouseKind,
        button: MouseButton,
        x: u16,
        y: u16,
        clicks: i64,
        flags: Flags,
    },
    /// Pixels; positive `dy` scrolls content up, positive `dx` scrolls right.
    Scroll { dx: i32, dy: i32, flags: Flags },
}

impl Action {
    /// What kind of event this is, without what was typed or where.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Key { .. } => "key",
            Self::Modifier { .. } => "modifier",
            Self::Mouse { .. } => "mouse",
            Self::Scroll { .. } => "scroll",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Click {
    button: MouseButton,
    at: Instant,
    x: u16,
    y: u16,
    count: i64,
}

#[derive(Debug, Default)]
pub struct InputState {
    /// HID usages of non-modifier keys held down.
    keys: Vec<u16>,
    /// HID usages of modifier keys held down, so left and right count separately.
    modifiers: Vec<u16>,
    caps_lock: bool,
    /// Buttons held down, in the order they were pressed.
    buttons: Vec<MouseButton>,
    position: (u16, u16),
    last_click: Option<Click>,
    scroll_remainder: (i32, i32),
}

impl InputState {
    pub fn flags(&self) -> Flags {
        let mut flags = if self.caps_lock { Flags::CAPS_LOCK } else { 0 };
        for usage in &self.modifiers {
            flags |= match keys::modifier(*usage) {
                Some(Modifier::Control) => Flags::CONTROL,
                Some(Modifier::Shift) => Flags::SHIFT,
                Some(Modifier::Option) => Flags::OPTION,
                Some(Modifier::Command) => Flags::COMMAND,
                Some(Modifier::CapsLock) | None => 0,
            };
        }
        Flags(flags)
    }

    pub fn apply(&mut self, event: InputEvent, now: Instant) -> Vec<Action> {
        match event {
            InputEvent::PointerMove { x, y } => vec![self.moved(x, y)],
            InputEvent::Button { button, down, x, y } => self.button(button, down, x, y, now),
            InputEvent::Scroll { dx, dy } => self.scroll(dx, dy).into_iter().collect(),
            InputEvent::Key { usage, down } => self.key(usage, down).into_iter().collect(),
            InputEvent::ReleaseAll => self.release_all(),
        }
    }

    fn moved(&mut self, x: u16, y: u16) -> Action {
        self.position = (x, y);
        let flags = self.flags();
        match self.drag_button() {
            Some(button) => Action::Mouse {
                kind: MouseKind::Drag,
                button,
                x,
                y,
                clicks: 0,
                flags,
            },
            None => Action::Mouse {
                kind: MouseKind::Move,
                button: MouseButton::Left,
                x,
                y,
                clicks: 0,
                flags,
            },
        }
    }

    /// The button a drag reports: left over right over the others, as macOS does.
    fn drag_button(&self) -> Option<MouseButton> {
        [MouseButton::Left, MouseButton::Right]
            .into_iter()
            .find(|button| self.buttons.contains(button))
            .or_else(|| self.buttons.first().copied())
    }

    fn button(
        &mut self,
        button: MouseButton,
        down: bool,
        x: u16,
        y: u16,
        now: Instant,
    ) -> Vec<Action> {
        let mut actions = Vec::new();
        // The click lands where the client saw the pointer, even if the last move was lost.
        if (x, y) != self.position {
            actions.push(self.moved(x, y));
        }
        let held = self.buttons.contains(&button);
        if down {
            if held {
                return actions;
            }
            let count = match self.last_click {
                Some(last)
                    if last.button == button
                        && now.duration_since(last.at) <= DOUBLE_CLICK_TIME
                        && last.x.abs_diff(x) <= DOUBLE_CLICK_SLOP
                        && last.y.abs_diff(y) <= DOUBLE_CLICK_SLOP =>
                {
                    last.count + 1
                }
                _ => 1,
            };
            self.last_click = Some(Click {
                button,
                at: now,
                x,
                y,
                count,
            });
            self.buttons.push(button);
        } else {
            if !held {
                return actions;
            }
            self.buttons.retain(|other| *other != button);
        }
        let clicks = self
            .last_click
            .filter(|last| last.button == button)
            .map_or(1, |last| last.count);
        let kind = if down { MouseKind::Down } else { MouseKind::Up };
        actions.push(Action::Mouse {
            kind,
            button,
            x,
            y,
            clicks,
            flags: self.flags(),
        });
        actions
    }

    fn scroll(&mut self, dx: i32, dy: i32) -> Option<Action> {
        // Keep fractions of a pixel from high-resolution wheels for the next event.
        let total_x = self.scroll_remainder.0 + dx.saturating_mul(PIXELS_PER_NOTCH);
        let total_y = self.scroll_remainder.1 + dy.saturating_mul(PIXELS_PER_NOTCH);
        self.scroll_remainder = (total_x % SCROLL_NOTCH, total_y % SCROLL_NOTCH);
        let (dx, dy) = (total_x / SCROLL_NOTCH, total_y / SCROLL_NOTCH);
        (dx != 0 || dy != 0).then(|| Action::Scroll {
            dx,
            dy,
            flags: self.flags(),
        })
    }

    fn key(&mut self, usage: u16, down: bool) -> Option<Action> {
        let keycode = keys::mac_keycode(usage)?;
        match keys::modifier(usage) {
            Some(Modifier::CapsLock) => {
                // Caps Lock toggles on each press; its release changes nothing.
                if !down {
                    return None;
                }
                self.caps_lock = !self.caps_lock;
                Some(Action::Modifier {
                    keycode,
                    flags: self.flags(),
                })
            }
            Some(_) => {
                let held = self.modifiers.contains(&usage);
                if down == held {
                    return None;
                }
                if down {
                    self.modifiers.push(usage);
                } else {
                    self.modifiers.retain(|other| *other != usage);
                }
                Some(Action::Modifier {
                    keycode,
                    flags: self.flags(),
                })
            }
            None => {
                if down {
                    // A repeated press while held is the client's key repeat: pass it on.
                    if !self.keys.contains(&usage) {
                        self.keys.push(usage);
                    }
                } else if self.keys.contains(&usage) {
                    self.keys.retain(|other| *other != usage);
                } else {
                    return None;
                }
                Some(Action::Key {
                    keycode,
                    down,
                    flags: self.flags(),
                })
            }
        }
    }

    fn release_all(&mut self) -> Vec<Action> {
        let mut actions = Vec::new();
        for usage in std::mem::take(&mut self.keys) {
            if let Some(keycode) = keys::mac_keycode(usage) {
                actions.push(Action::Key {
                    keycode,
                    down: false,
                    flags: self.flags(),
                });
            }
        }
        for button in std::mem::take(&mut self.buttons) {
            let (x, y) = self.position;
            actions.push(Action::Mouse {
                kind: MouseKind::Up,
                button,
                x,
                y,
                clicks: 1,
                flags: self.flags(),
            });
        }
        while let Some(usage) = self.modifiers.pop() {
            if let Some(keycode) = keys::mac_keycode(usage) {
                actions.push(Action::Modifier {
                    keycode,
                    flags: self.flags(),
                });
            }
        }
        actions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use macstream_proto::keys::{META_LEFT, SHIFT_LEFT};

    const KEY_C: u16 = 0x06;

    fn key(usage: u16, down: bool) -> InputEvent {
        InputEvent::Key { usage, down }
    }

    #[test]
    fn modifiers_combine_into_flags_on_every_key() {
        let mut state = InputState::default();
        let now = Instant::now();
        assert_eq!(
            state.apply(key(META_LEFT, true), now),
            [Action::Modifier {
                keycode: 0x37,
                flags: Flags(Flags::COMMAND)
            }]
        );
        state.apply(key(SHIFT_LEFT, true), now);
        assert_eq!(
            state.apply(key(KEY_C, true), now),
            [Action::Key {
                keycode: 0x08,
                down: true,
                flags: Flags(Flags::COMMAND | Flags::SHIFT)
            }]
        );
        state.apply(key(KEY_C, false), now);
        assert_eq!(
            state.apply(key(META_LEFT, false), now),
            [Action::Modifier {
                keycode: 0x37,
                flags: Flags(Flags::SHIFT)
            }]
        );
    }

    #[test]
    fn left_and_right_modifiers_count_separately() {
        let mut state = InputState::default();
        let now = Instant::now();
        state.apply(key(keys::SHIFT_LEFT, true), now);
        state.apply(key(keys::SHIFT_RIGHT, true), now);
        state.apply(key(keys::SHIFT_LEFT, false), now);
        assert_eq!(state.flags(), Flags(Flags::SHIFT));
    }

    #[test]
    fn caps_lock_toggles_on_press_only() {
        let mut state = InputState::default();
        let now = Instant::now();
        state.apply(key(keys::CAPS_LOCK, true), now);
        assert!(state.apply(key(keys::CAPS_LOCK, false), now).is_empty());
        assert_eq!(state.flags(), Flags(Flags::CAPS_LOCK));
        state.apply(key(keys::CAPS_LOCK, true), now);
        assert_eq!(state.flags(), Flags(0));
    }

    #[test]
    fn moves_with_a_button_held_are_drags() {
        let mut state = InputState::default();
        let now = Instant::now();
        state.apply(
            InputEvent::Button {
                button: MouseButton::Left,
                down: true,
                x: 0,
                y: 0,
            },
            now,
        );
        let actions = state.apply(InputEvent::PointerMove { x: 10, y: 10 }, now);
        assert!(matches!(
            actions[..],
            [Action::Mouse {
                kind: MouseKind::Drag,
                button: MouseButton::Left,
                x: 10,
                y: 10,
                ..
            }]
        ));
        state.apply(
            InputEvent::Button {
                button: MouseButton::Left,
                down: false,
                x: 10,
                y: 10,
            },
            now,
        );
        let actions = state.apply(InputEvent::PointerMove { x: 20, y: 20 }, now);
        assert!(matches!(
            actions[..],
            [Action::Mouse {
                kind: MouseKind::Move,
                ..
            }]
        ));
    }

    #[test]
    fn a_button_away_from_the_pointer_moves_it_first() {
        let mut state = InputState::default();
        let actions = state.apply(
            InputEvent::Button {
                button: MouseButton::Right,
                down: true,
                x: 500,
                y: 600,
            },
            Instant::now(),
        );
        assert!(matches!(
            actions[..],
            [
                Action::Mouse {
                    kind: MouseKind::Move,
                    x: 500,
                    y: 600,
                    ..
                },
                Action::Mouse {
                    kind: MouseKind::Down,
                    button: MouseButton::Right,
                    clicks: 1,
                    ..
                }
            ]
        ));
    }

    #[test]
    fn double_clicks_count_by_time_and_distance() {
        let mut state = InputState::default();
        let start = Instant::now();
        let mut click = |at: Instant, x: u16| {
            let down = InputEvent::Button {
                button: MouseButton::Left,
                down: true,
                x,
                y: 100,
            };
            let up = InputEvent::Button {
                button: MouseButton::Left,
                down: false,
                x,
                y: 100,
            };
            let pressed = state.apply(down, at);
            let released = state.apply(up, at);
            let count = |actions: &[Action]| match actions.last() {
                Some(Action::Mouse { clicks, .. }) => *clicks,
                _ => panic!("no mouse action"),
            };
            assert_eq!(count(&pressed), count(&released));
            count(&pressed)
        };
        assert_eq!(click(start, 100), 1);
        assert_eq!(click(start + Duration::from_millis(200), 150), 2);
        assert_eq!(click(start + Duration::from_millis(400), 150), 3);
        assert_eq!(click(start + Duration::from_millis(1000), 150), 1);
        assert_eq!(click(start + Duration::from_millis(1100), 5000), 1);
    }

    #[test]
    fn scroll_keeps_fractions_of_a_pixel() {
        let mut state = InputState::default();
        let now = Instant::now();
        assert!(matches!(
            state.apply(
                InputEvent::Scroll {
                    dx: 0,
                    dy: SCROLL_NOTCH
                },
                now
            )[..],
            [Action::Scroll { dx: 0, dy: 40, .. }]
        ));
        assert!(
            state
                .apply(InputEvent::Scroll { dx: 0, dy: 2 }, now)
                .is_empty()
        );
        assert!(matches!(
            state.apply(InputEvent::Scroll { dx: 0, dy: 1 }, now)[..],
            [Action::Scroll { dx: 0, dy: 1, .. }]
        ));
        assert!(matches!(
            state.apply(
                InputEvent::Scroll {
                    dx: -SCROLL_NOTCH,
                    dy: 0
                },
                now
            )[..],
            [Action::Scroll { dx: -40, dy: 0, .. }]
        ));
    }

    #[test]
    fn release_all_lets_go_of_everything_but_caps_lock() {
        let mut state = InputState::default();
        let now = Instant::now();
        state.apply(key(keys::CAPS_LOCK, true), now);
        state.apply(key(keys::CONTROL_LEFT, true), now);
        state.apply(key(KEY_C, true), now);
        state.apply(
            InputEvent::Button {
                button: MouseButton::Middle,
                down: true,
                x: 3,
                y: 4,
            },
            now,
        );
        let actions = state.apply(InputEvent::ReleaseAll, now);
        assert_eq!(
            actions,
            [
                Action::Key {
                    keycode: 0x08,
                    down: false,
                    flags: Flags(Flags::CAPS_LOCK | Flags::CONTROL)
                },
                Action::Mouse {
                    kind: MouseKind::Up,
                    button: MouseButton::Middle,
                    x: 3,
                    y: 4,
                    clicks: 1,
                    flags: Flags(Flags::CAPS_LOCK | Flags::CONTROL)
                },
                Action::Modifier {
                    keycode: 0x3b,
                    flags: Flags(Flags::CAPS_LOCK)
                },
            ]
        );
        assert!(state.apply(InputEvent::ReleaseAll, now).is_empty());
        assert!(
            state.apply(key(KEY_C, false), now).is_empty(),
            "nothing left to release"
        );
    }

    #[test]
    fn keys_without_a_mac_code_are_ignored() {
        let mut state = InputState::default();
        assert!(state.apply(key(0x46, true), Instant::now()).is_empty());
    }
}
