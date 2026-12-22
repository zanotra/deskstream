//! Turns the client's input events into the event sequence macOS expects. macOS events are not
//! independent: every key and mouse event carries the combined modifier flags, a pointer move
//! with a button held is a drag, and a double click is a second press that says it is one. This
//! keeps that state so the injector only has to post what it is given.

use std::time::{Duration, Instant};

use deskstream_proto::control::Slot;
use deskstream_proto::input::{InputEvent, MouseButton, POINTS_PER_NOTCH, SCROLL_NOTCH};
use deskstream_proto::keys::{self, Modifier};

/// A second press within this time and distance counts as a double click. 500 ms is the macOS
/// default; the distance is in normalized pointer units, about four points on a 1440p display.
const DOUBLE_CLICK_TIME: Duration = Duration::from_millis(500);
const DOUBLE_CLICK_SLOP: u16 = 200;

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

/// A normalized position on the display that stream `slot` shows. The same numbers on another
/// stream are another place, and a drag can cross from one stream to the next.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Spot {
    pub slot: Slot,
    pub x: u16,
    pub y: u16,
}

impl Spot {
    /// Whether a second press here and one at `other` can make a double click.
    fn near(self, other: Self) -> bool {
        self.slot == other.slot
            && self.x.abs_diff(other.x) <= DOUBLE_CLICK_SLOP
            && self.y.abs_diff(other.y) <= DOUBLE_CLICK_SLOP
    }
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
        at: Spot,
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
    when: Instant,
    at: Spot,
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
    position: Spot,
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

    /// Applies `event`, which came through stream `slot`.
    pub fn apply(&mut self, slot: Slot, event: InputEvent, now: Instant) -> Vec<Action> {
        match event {
            InputEvent::PointerMove { x, y } => vec![self.moved(Spot { slot, x, y })],
            InputEvent::Button { button, down, x, y } => {
                self.button(button, down, Spot { slot, x, y }, now)
            }
            InputEvent::Scroll { dx, dy } => self.scroll(dx, dy).into_iter().collect(),
            InputEvent::Key { usage, down } => self.key(usage, down).into_iter().collect(),
            InputEvent::ReleaseAll => self.release_all(),
        }
    }

    fn moved(&mut self, at: Spot) -> Action {
        self.position = at;
        let flags = self.flags();
        match self.drag_button() {
            Some(button) => Action::Mouse {
                kind: MouseKind::Drag,
                button,
                at,
                clicks: 0,
                flags,
            },
            None => Action::Mouse {
                kind: MouseKind::Move,
                button: MouseButton::Left,
                at,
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

    fn button(&mut self, button: MouseButton, down: bool, at: Spot, now: Instant) -> Vec<Action> {
        let mut actions = Vec::new();
        // The click lands where the client saw the pointer, even if the last move was lost.
        if at != self.position {
            actions.push(self.moved(at));
        }
        let held = self.buttons.contains(&button);
        if down {
            if held {
                return actions;
            }
            let count = match self.last_click {
                Some(last)
                    if last.button == button
                        && now.duration_since(last.when) <= DOUBLE_CLICK_TIME
                        && last.at.near(at) =>
                {
                    last.count + 1
                }
                _ => 1,
            };
            self.last_click = Some(Click {
                button,
                when: now,
                at,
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
            at,
            clicks,
            flags: self.flags(),
        });
        actions
    }

    fn scroll(&mut self, dx: i32, dy: i32) -> Option<Action> {
        // Keep fractions of a pixel from high-resolution wheels for the next event.
        let total_x = self.scroll_remainder.0 + dx.saturating_mul(POINTS_PER_NOTCH);
        let total_y = self.scroll_remainder.1 + dy.saturating_mul(POINTS_PER_NOTCH);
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
            actions.push(Action::Mouse {
                kind: MouseKind::Up,
                button,
                at: self.position,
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
    use deskstream_proto::keys::{META_LEFT, SHIFT_LEFT};

    const KEY_C: u16 = 0x06;

    fn key(usage: u16, down: bool) -> InputEvent {
        InputEvent::Key { usage, down }
    }

    #[test]
    fn modifiers_combine_into_flags_on_every_key() {
        let mut state = InputState::default();
        let now = Instant::now();
        assert_eq!(
            state.apply(0, key(META_LEFT, true), now),
            [Action::Modifier {
                keycode: 0x37,
                flags: Flags(Flags::COMMAND)
            }]
        );
        state.apply(0, key(SHIFT_LEFT, true), now);
        assert_eq!(
            state.apply(0, key(KEY_C, true), now),
            [Action::Key {
                keycode: 0x08,
                down: true,
                flags: Flags(Flags::COMMAND | Flags::SHIFT)
            }]
        );
        state.apply(0, key(KEY_C, false), now);
        assert_eq!(
            state.apply(0, key(META_LEFT, false), now),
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
        state.apply(0, key(keys::SHIFT_LEFT, true), now);
        state.apply(0, key(keys::SHIFT_RIGHT, true), now);
        state.apply(0, key(keys::SHIFT_LEFT, false), now);
        assert_eq!(state.flags(), Flags(Flags::SHIFT));
    }

    #[test]
    fn caps_lock_toggles_on_press_only() {
        let mut state = InputState::default();
        let now = Instant::now();
        state.apply(0, key(keys::CAPS_LOCK, true), now);
        assert!(state.apply(0, key(keys::CAPS_LOCK, false), now).is_empty());
        assert_eq!(state.flags(), Flags(Flags::CAPS_LOCK));
        state.apply(0, key(keys::CAPS_LOCK, true), now);
        assert_eq!(state.flags(), Flags(0));
    }

    #[test]
    fn moves_with_a_button_held_are_drags() {
        let mut state = InputState::default();
        let now = Instant::now();
        state.apply(
            0,
            InputEvent::Button {
                button: MouseButton::Left,
                down: true,
                x: 0,
                y: 0,
            },
            now,
        );
        let actions = state.apply(0, InputEvent::PointerMove { x: 10, y: 10 }, now);
        assert!(matches!(
            actions[..],
            [Action::Mouse {
                kind: MouseKind::Drag,
                button: MouseButton::Left,
                at: Spot {
                    slot: 0,
                    x: 10,
                    y: 10
                },
                ..
            }]
        ));
        state.apply(
            0,
            InputEvent::Button {
                button: MouseButton::Left,
                down: false,
                x: 10,
                y: 10,
            },
            now,
        );
        let actions = state.apply(0, InputEvent::PointerMove { x: 20, y: 20 }, now);
        assert!(matches!(
            actions[..],
            [Action::Mouse {
                kind: MouseKind::Move,
                ..
            }]
        ));
    }

    #[test]
    fn a_drag_crosses_streams_and_ends_where_it_got_to() {
        let now = Instant::now();
        let button = |down| InputEvent::Button {
            button: MouseButton::Left,
            down,
            x: 10,
            y: 10,
        };
        let there = Spot {
            slot: 1,
            x: 10,
            y: 10,
        };
        let mouse = |kind, clicks| Action::Mouse {
            kind,
            button: MouseButton::Left,
            at: there,
            clicks,
            flags: Flags(0),
        };
        let pressed = || {
            let mut state = InputState::default();
            state.apply(0, button(true), now);
            state
        };

        // The same numbers on another stream are another place, so the pointer moves there first.
        assert_eq!(
            pressed().apply(1, button(false), now),
            [mouse(MouseKind::Drag, 0), mouse(MouseKind::Up, 1)]
        );

        // The window that lost focus names its own stream, not the one the drag is over.
        let mut state = pressed();
        assert_eq!(
            state.apply(1, InputEvent::PointerMove { x: 10, y: 10 }, now),
            [mouse(MouseKind::Drag, 0)]
        );
        assert_eq!(
            state.apply(0, InputEvent::ReleaseAll, now),
            [mouse(MouseKind::Up, 1)]
        );
    }

    #[test]
    fn presses_on_two_streams_are_no_double_click() {
        let mut state = InputState::default();
        let now = Instant::now();
        for slot in [0, 1] {
            for down in [true, false] {
                let click = InputEvent::Button {
                    button: MouseButton::Left,
                    down,
                    x: 10,
                    y: 10,
                };
                let actions = state.apply(slot, click, now);
                assert!(matches!(
                    actions.last(),
                    Some(Action::Mouse { clicks: 1, .. })
                ));
            }
        }
    }

    #[test]
    fn a_button_away_from_the_pointer_moves_it_first() {
        let mut state = InputState::default();
        let actions = state.apply(
            0,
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
                    at: Spot {
                        slot: 0,
                        x: 500,
                        y: 600
                    },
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
            let pressed = state.apply(0, down, at);
            let released = state.apply(0, up, at);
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
                0,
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
                .apply(0, InputEvent::Scroll { dx: 0, dy: 2 }, now)
                .is_empty()
        );
        assert!(matches!(
            state.apply(0, InputEvent::Scroll { dx: 0, dy: 1 }, now)[..],
            [Action::Scroll { dx: 0, dy: 1, .. }]
        ));
        assert!(matches!(
            state.apply(
                0,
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
        state.apply(0, key(keys::CAPS_LOCK, true), now);
        state.apply(0, key(keys::CONTROL_LEFT, true), now);
        state.apply(0, key(KEY_C, true), now);
        state.apply(
            0,
            InputEvent::Button {
                button: MouseButton::Middle,
                down: true,
                x: 3,
                y: 4,
            },
            now,
        );
        let actions = state.apply(0, InputEvent::ReleaseAll, now);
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
                    at: Spot {
                        slot: 0,
                        x: 3,
                        y: 4
                    },
                    clicks: 1,
                    flags: Flags(Flags::CAPS_LOCK | Flags::CONTROL)
                },
                Action::Modifier {
                    keycode: 0x3b,
                    flags: Flags(Flags::CAPS_LOCK)
                },
            ]
        );
        assert!(state.apply(0, InputEvent::ReleaseAll, now).is_empty());
        assert!(
            state.apply(0, key(KEY_C, false), now).is_empty(),
            "nothing left to release"
        );
    }

    #[test]
    fn keys_without_a_mac_code_are_ignored() {
        let mut state = InputState::default();
        assert!(state.apply(0, key(0x46, true), Instant::now()).is_empty());
    }
}
