//! What the user holds down on the client, so focus loss can release it on the Mac and the local
//! escape shortcuts can be recognized.

use std::collections::{BTreeSet, HashSet};

use macstream_proto::input::MouseButton;
use macstream_proto::keys::{Modifier, modifier};

const ENTER: u16 = 0x28;
const Q: u16 = 0x14;
const S: u16 = 0x16;

/// Shortcuts the client keeps for itself instead of sending to the Mac.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shortcut {
    /// Ctrl+Alt+Shift+Enter.
    ToggleFullscreen,
    /// Ctrl+Alt+Shift+Q.
    Disconnect,
    /// Ctrl+Alt+Shift+S.
    ToggleStats,
}

#[derive(Debug, Default)]
pub struct Held {
    keys: BTreeSet<u16>,
    buttons: HashSet<MouseButton>,
}

impl Held {
    /// Records a key event and says whether it is one of the client's own shortcuts, which is
    /// then not recorded or sent.
    pub fn key(&mut self, usage: u16, down: bool) -> Option<Shortcut> {
        if down {
            let held = |wanted| self.keys.iter().any(|&key| modifier(key) == Some(wanted));
            let chord = held(Modifier::Control) && held(Modifier::Option) && held(Modifier::Shift);
            match usage {
                ENTER if chord => return Some(Shortcut::ToggleFullscreen),
                Q if chord => return Some(Shortcut::Disconnect),
                S if chord => return Some(Shortcut::ToggleStats),
                _ => {}
            }
            self.keys.insert(usage);
        } else {
            self.keys.remove(&usage);
        }
        None
    }

    /// Records a button event and says whether any button is still down, which decides mouse
    /// capture.
    pub fn button(&mut self, button: MouseButton, down: bool) -> bool {
        if down {
            self.buttons.insert(button);
        } else {
            self.buttons.remove(&button);
        }
        !self.buttons.is_empty()
    }

    /// Forgets everything held, after the Mac was told to release it.
    pub fn clear(&mut self) {
        self.keys.clear();
        self.buttons.clear();
    }
}

#[cfg(test)]
mod tests {
    use macstream_proto::keys::{ALT_LEFT, CONTROL_LEFT, SHIFT_LEFT, SHIFT_RIGHT};

    use super::*;

    #[test]
    fn shortcuts_need_all_three_modifiers() {
        let mut held = Held::default();
        held.key(CONTROL_LEFT, true);
        held.key(ALT_LEFT, true);
        assert_eq!(
            held.key(ENTER, true),
            None,
            "Ctrl+Alt+Enter goes to the Mac"
        );
        held.key(ENTER, false);
        held.key(SHIFT_RIGHT, true);
        assert_eq!(held.key(ENTER, true), Some(Shortcut::ToggleFullscreen));
        assert_eq!(held.key(Q, true), Some(Shortcut::Disconnect));
        assert_eq!(held.key(S, true), Some(Shortcut::ToggleStats));
        held.key(ALT_LEFT, false);
        assert_eq!(held.key(Q, true), None);
    }

    #[test]
    fn buttons_report_whether_any_is_down() {
        let mut held = Held::default();
        assert!(held.button(MouseButton::Left, true));
        assert!(held.button(MouseButton::Right, true));
        assert!(held.button(MouseButton::Left, false));
        assert!(!held.button(MouseButton::Right, false));
    }

    #[test]
    fn clear_forgets_modifiers() {
        let mut held = Held::default();
        held.key(CONTROL_LEFT, true);
        held.key(ALT_LEFT, true);
        held.key(SHIFT_LEFT, true);
        held.clear();
        assert_eq!(held.key(ENTER, true), None);
    }
}
