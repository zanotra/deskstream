//! Turns the client's input events into what Windows' `SendInput` takes: keys by scan code, so the
//! PC's own layout decides what they type, and the pointer as absolute coordinates on the virtual
//! desktop. Windows keeps modifier state and counts double clicks itself, so all this remembers
//! is what is held down, to let go of it on `ReleaseAll`. Kept apart from the Windows code so it
//! builds and tests on any OS.

use deskstream_proto::input::{InputEvent, MouseButton, POINTER_MAX};
use deskstream_proto::keys;

/// Pause has no scan code of its own that `SendInput` turns back into Pause: Windows reports it
/// as 0x45 without the extended flag, which a scan code input reads as NumLock. So it goes by
/// virtual key, `VK_PAUSE`.
const PAUSE_USAGE: u16 = 0x48;
pub const VK_PAUSE: u16 = 0x13;

/// A rectangle in desktop pixels, as Windows gives monitors and the virtual screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// A key by scan code; `extended` for the keys behind Windows' 0xE0 prefix.
    Key {
        scan: u16,
        extended: bool,
        up: bool,
    },
    /// A key by virtual key code, for the one key a scan code cannot reach.
    VirtualKey {
        vk: u16,
        up: bool,
    },
    /// `x` and `y` span `0..=65535` across the virtual desktop, all monitors together, as
    /// `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` reads them.
    Move {
        x: i32,
        y: i32,
    },
    Button {
        button: MouseButton,
        down: bool,
    },
    /// In 120ths of a notch, positive away from the user or to the right, as Windows counts.
    Wheel {
        delta: i32,
        horizontal: bool,
    },
}

pub struct Translator {
    /// The captured monitor, which normalized positions span.
    monitor: Rect,
    /// Every monitor together, which absolute input spans.
    desktop: Rect,
    keys: Vec<u16>,
    buttons: Vec<MouseButton>,
}

impl Translator {
    pub fn new(monitor: Rect, desktop: Rect) -> Self {
        Self {
            monitor,
            desktop,
            keys: Vec::new(),
            buttons: Vec::new(),
        }
    }

    /// Positions span `monitor` from now on, on a desktop now spanning `desktop`.
    pub fn set_monitor(&mut self, monitor: Rect, desktop: Rect) {
        self.monitor = monitor;
        self.desktop = desktop;
    }

    pub fn translate(&mut self, event: InputEvent) -> Vec<Action> {
        match event {
            InputEvent::PointerMove { x, y } => vec![self.position(x, y)],
            InputEvent::Button { button, down, x, y } => {
                if down {
                    if !self.buttons.contains(&button) {
                        self.buttons.push(button);
                    }
                } else if !self.buttons.contains(&button) {
                    // A release Windows never saw pressed would reach the window under it alone.
                    return vec![self.position(x, y)];
                } else {
                    self.buttons.retain(|held| *held != button);
                }
                vec![self.position(x, y), Action::Button { button, down }]
            }
            InputEvent::Scroll { dx, dy } => {
                let mut actions = Vec::new();
                if dy != 0 {
                    actions.push(Action::Wheel {
                        delta: dy,
                        horizontal: false,
                    });
                }
                if dx != 0 {
                    actions.push(Action::Wheel {
                        delta: dx,
                        horizontal: true,
                    });
                }
                actions
            }
            InputEvent::Key { usage, down } => {
                let Some(action) = key(usage, !down) else {
                    return Vec::new();
                };
                if down {
                    if !self.keys.contains(&usage) {
                        self.keys.push(usage);
                    }
                } else if self.keys.contains(&usage) {
                    self.keys.retain(|held| *held != usage);
                } else {
                    return Vec::new();
                }
                vec![action]
            }
            InputEvent::ReleaseAll => {
                let mut actions: Vec<Action> = self
                    .keys
                    .drain(..)
                    .rev()
                    .filter_map(|usage| key(usage, true))
                    .collect();
                actions.extend(self.buttons.drain(..).map(|button| Action::Button {
                    button,
                    down: false,
                }));
                actions
            }
        }
    }

    /// A normalized position on the captured monitor as a position on the virtual desktop.
    fn position(&self, x: u16, y: u16) -> Action {
        let axis =
            |value: u16, start: i32, length: i32, desktop_start: i32, desktop_length: i32| {
                // The nearest pixel: the client's own mapping to the normalized range truncates.
                let max = i64::from(POINTER_MAX);
                let pixel = i64::from(start - desktop_start)
                    + (i64::from(value) * i64::from((length - 1).max(0)) + max / 2) / max;
                // The middle of the pixel's share of Windows' 65536 steps, so it lands there
                // whichever way Windows rounds.
                let span = i64::from(desktop_length.max(1));
                ((2 * pixel + 1) * 65536 / (2 * span)).clamp(0, 65535) as i32
            };
        Action::Move {
            x: axis(
                x,
                self.monitor.left,
                self.monitor.width,
                self.desktop.left,
                self.desktop.width,
            ),
            y: axis(
                y,
                self.monitor.top,
                self.monitor.height,
                self.desktop.top,
                self.desktop.height,
            ),
        }
    }
}

fn key(usage: u16, up: bool) -> Option<Action> {
    if usage == PAUSE_USAGE {
        return Some(Action::VirtualKey { vk: VK_PAUSE, up });
    }
    let code = keys::windows_scancode(usage)?;
    Some(Action::Key {
        scan: code & 0xff,
        extended: code & 0xff00 == 0xe000,
        up,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MONITOR: Rect = Rect {
        left: 0,
        top: 0,
        width: 2560,
        height: 1440,
    };

    fn translator() -> Translator {
        // A second monitor to the left of the captured one.
        let desktop = Rect {
            left: -1920,
            top: 0,
            width: 1920 + 2560,
            height: 1440,
        };
        Translator::new(MONITOR, desktop)
    }

    /// Where Windows puts the pointer for an absolute virtual desktop position: each of its
    /// 65536 steps covers an equal share of the desktop.
    fn pixel(action: Action, desktop: Rect) -> (i32, i32) {
        let Action::Move { x, y } = action else {
            panic!("{action:?}")
        };
        (
            desktop.left + x * desktop.width / 65536,
            desktop.top + y * desktop.height / 65536,
        )
    }

    /// The client's mapping of a pixel of the video at the monitor's size.
    fn normalized(pixel: i32, length: i32) -> u16 {
        (i64::from(pixel) * i64::from(POINTER_MAX) / i64::from(length - 1)) as u16
    }

    #[test]
    fn every_pixel_the_client_points_at_is_the_one_windows_moves_to() {
        let mut translator = translator();
        let desktop = translator.desktop;
        for x in 0..MONITOR.width {
            let moved = translator.translate(InputEvent::PointerMove {
                x: normalized(x, MONITOR.width),
                y: 0,
            });
            assert_eq!(pixel(moved[0], desktop).0, x);
        }
        for y in 0..MONITOR.height {
            let moved = translator.translate(InputEvent::PointerMove {
                x: 0,
                y: normalized(y, MONITOR.height),
            });
            assert_eq!(pixel(moved[0], desktop).1, y);
        }
    }

    #[test]
    fn positions_land_on_the_captured_monitor_of_a_wider_desktop() {
        let mut translator = translator();
        let desktop = translator.desktop;
        let corner = translator.translate(InputEvent::PointerMove { x: 0, y: 0 });
        assert_eq!(pixel(corner[0], desktop), (0, 0));
        let far = translator.translate(InputEvent::PointerMove {
            x: POINTER_MAX,
            y: POINTER_MAX,
        });
        assert_eq!(pixel(far[0], desktop), (2559, 1439));
        let middle = translator.translate(InputEvent::PointerMove {
            x: POINTER_MAX / 2,
            y: POINTER_MAX / 2,
        });
        assert_eq!(pixel(middle[0], desktop), (1279, 719));
    }

    #[test]
    fn positions_follow_the_monitor_shown() {
        let mut translator = translator();
        let desktop = translator.desktop;
        let left = Rect {
            left: -1920,
            top: 0,
            width: 1920,
            height: 1080,
        };
        translator.set_monitor(left, desktop);
        let corner = translator.translate(InputEvent::PointerMove { x: 0, y: 0 });
        assert_eq!(pixel(corner[0], desktop), (-1920, 0));
        let far = translator.translate(InputEvent::PointerMove {
            x: POINTER_MAX,
            y: POINTER_MAX,
        });
        assert_eq!(pixel(far[0], desktop), (-1, 1079));
    }

    #[test]
    fn keys_go_by_scan_code_with_the_extended_flag() {
        let mut translator = translator();
        assert_eq!(
            translator.translate(InputEvent::Key {
                usage: 0x04,
                down: true
            }),
            [Action::Key {
                scan: 0x1e,
                extended: false,
                up: false
            }]
        );
        assert_eq!(
            translator.translate(InputEvent::Key {
                usage: keys::META_LEFT,
                down: true
            }),
            [Action::Key {
                scan: 0x5b,
                extended: true,
                up: false
            }]
        );
        assert_eq!(
            translator.translate(InputEvent::Key {
                usage: PAUSE_USAGE,
                down: true
            }),
            [Action::VirtualKey {
                vk: VK_PAUSE,
                up: false
            }]
        );
        // A key Windows has no scan code for sends nothing.
        assert!(
            translator
                .translate(InputEvent::Key {
                    usage: 0x00,
                    down: true
                })
                .is_empty()
        );
    }

    #[test]
    fn release_all_lets_go_of_what_is_held_and_nothing_else() {
        let mut translator = translator();
        for usage in [keys::CONTROL_LEFT, 0x06] {
            translator.translate(InputEvent::Key { usage, down: true });
        }
        translator.translate(InputEvent::Button {
            button: MouseButton::Left,
            down: true,
            x: 10,
            y: 10,
        });
        let released = translator.translate(InputEvent::ReleaseAll);
        assert_eq!(
            released,
            [
                Action::Key {
                    scan: 0x2e,
                    extended: false,
                    up: true
                },
                Action::Key {
                    scan: 0x1d,
                    extended: false,
                    up: true
                },
                Action::Button {
                    button: MouseButton::Left,
                    down: false
                },
            ]
        );
        assert!(translator.translate(InputEvent::ReleaseAll).is_empty());
    }

    #[test]
    fn releases_of_what_was_never_pressed_are_dropped() {
        let mut translator = translator();
        assert!(
            translator
                .translate(InputEvent::Key {
                    usage: 0x04,
                    down: false
                })
                .is_empty()
        );
        let actions = translator.translate(InputEvent::Button {
            button: MouseButton::Right,
            down: false,
            x: 0,
            y: 0,
        });
        assert!(matches!(actions.as_slice(), [Action::Move { .. }]));
    }

    #[test]
    fn scrolling_keeps_its_fractions_of_a_notch() {
        let mut translator = translator();
        assert_eq!(
            translator.translate(InputEvent::Scroll { dx: -30, dy: 240 }),
            [
                Action::Wheel {
                    delta: 240,
                    horizontal: false
                },
                Action::Wheel {
                    delta: -30,
                    horizontal: true
                },
            ]
        );
    }
}
