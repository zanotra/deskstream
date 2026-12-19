//! What the user holds down on the client, so focus loss can release it on the host and the local
//! escape shortcuts can be recognized.

use std::collections::{BTreeSet, HashSet};

use deskstream_proto::input::MouseButton;
use deskstream_proto::keys::{Modifier, modifier};

const C: u16 = 0x06;
const ENTER: u16 = 0x28;
const D: u16 = 0x07;
const M: u16 = 0x10;
const N: u16 = 0x11;
const Q: u16 = 0x14;
const S: u16 = 0x16;
const SPACE: u16 = 0x2c;
const V: u16 = 0x19;
const W: u16 = 0x1a;
const X: u16 = 0x1b;
/// The digits 1 to 9 on the main keys, in order; 0 follows 9.
const DIGIT_1: u16 = 0x1e;
const DIGIT_9: u16 = 0x26;
const DIGIT_0: u16 = 0x27;

/// Shortcuts the client keeps for itself instead of sending to the host. Each is a key with
/// Ctrl+Alt+Shift held, which on a Mac keyboard are Control+Option+Shift, whatever the keys send
/// to the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shortcut {
    /// Ctrl+Alt+Shift+Enter.
    ToggleFullscreen,
    /// Ctrl+Alt+Shift+Q.
    Disconnect,
    /// Ctrl+Alt+Shift+S.
    ToggleStats,
    /// Ctrl+Alt+Shift+M.
    ToggleMute,
    /// Ctrl+Alt+Shift+N, next to M.
    ToggleMicrophone,
    /// Ctrl+Alt+Shift+C: share the clipboard in this session, or stop.
    ToggleClipboard,
    /// Ctrl+Alt+Shift+V: send the files copied on this machine for the host to keep.
    SendFiles,
    /// Ctrl+Alt+Shift+X: stop files on the way.
    CancelFiles,
    /// Ctrl+Alt+Shift+D: the host's next display.
    NextDisplay,
    /// Ctrl+Alt+Shift+1 to 9: the host's display with that number.
    ShowDisplay(u8),
    /// Ctrl+Alt+Shift+0: a display the host makes for the session, sized to this monitor.
    MadeDisplay,
    /// Ctrl+Alt+Shift+Space: open the session menu, or close it.
    Menu,
    /// Ctrl+Alt+Shift+W: the host's next display that no window shows, in a new window.
    NewWindow,
}

/// What a key event is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyUse {
    /// The host's: send it.
    Host,
    /// One of the client's shortcuts, just pressed.
    Shortcut(Shortcut),
    /// A shortcut's key repeating or let go, which is the client's too.
    Ignore,
}

#[derive(Debug, Default)]
pub struct Held {
    keys: BTreeSet<u16>,
    /// Keys down that pressed a shortcut. The system repeats a held key, which must not toggle
    /// the shortcut again.
    shortcut_keys: BTreeSet<u16>,
    buttons: HashSet<MouseButton>,
}

impl Held {
    /// Records a key event and says whether it goes to the host or belongs to one of the
    /// client's own shortcuts, which is then not recorded or sent.
    pub fn key(&mut self, usage: u16, down: bool) -> KeyUse {
        if !down {
            if self.shortcut_keys.remove(&usage) {
                return KeyUse::Ignore;
            }
            self.keys.remove(&usage);
            return KeyUse::Host;
        }
        if self.shortcut_keys.contains(&usage) {
            return KeyUse::Ignore;
        }
        // A repeat of a key the host already has stays the host's, or its release would be lost.
        if self.keys.contains(&usage) {
            return KeyUse::Host;
        }
        // Modifiers kept from the host still make the chord, so a second Ctrl+Alt+Shift+Space
        // closes the menu the first opened.
        let held = |wanted| {
            (self.keys.iter())
                .chain(&self.shortcut_keys)
                .any(|&key| modifier(key) == Some(wanted))
        };
        let chord = held(Modifier::Control) && held(Modifier::Option) && held(Modifier::Shift);
        let shortcut = match usage {
            ENTER if chord => Shortcut::ToggleFullscreen,
            Q if chord => Shortcut::Disconnect,
            S if chord => Shortcut::ToggleStats,
            M if chord => Shortcut::ToggleMute,
            N if chord => Shortcut::ToggleMicrophone,
            C if chord => Shortcut::ToggleClipboard,
            V if chord => Shortcut::SendFiles,
            X if chord => Shortcut::CancelFiles,
            D if chord => Shortcut::NextDisplay,
            DIGIT_1..=DIGIT_9 if chord => Shortcut::ShowDisplay((usage - DIGIT_1 + 1) as u8),
            DIGIT_0 if chord => Shortcut::MadeDisplay,
            SPACE if chord => Shortcut::Menu,
            W if chord => Shortcut::NewWindow,
            _ => {
                self.keys.insert(usage);
                return KeyUse::Host;
            }
        };
        self.shortcut_keys.insert(usage);
        KeyUse::Shortcut(shortcut)
    }

    pub fn button(&mut self, button: MouseButton, down: bool) {
        if down {
            self.buttons.insert(button);
        } else {
            self.buttons.remove(&button);
        }
    }

    pub fn holds(&self, button: MouseButton) -> bool {
        self.buttons.contains(&button)
    }

    /// Whether any button is down, which decides mouse capture.
    pub fn any_button(&self) -> bool {
        !self.buttons.is_empty()
    }

    /// Keeps the keys held now from the host until they are let go, as a shortcut's are, and
    /// forgets the buttons: the menu took them, and the host never saw them pressed.
    pub fn keep_from_host(&mut self) {
        self.shortcut_keys.append(&mut self.keys);
        self.buttons.clear();
    }

    /// Forgets everything held, after the host was told to release it.
    pub fn clear(&mut self) {
        self.keys.clear();
        self.shortcut_keys.clear();
        self.buttons.clear();
    }
}

#[cfg(test)]
mod tests {
    use deskstream_proto::keys::{ALT_LEFT, CONTROL_LEFT, SHIFT_LEFT, SHIFT_RIGHT};

    use super::*;

    #[test]
    fn shortcuts_need_all_three_modifiers() {
        let mut held = Held::default();
        held.key(CONTROL_LEFT, true);
        held.key(ALT_LEFT, true);
        assert_eq!(
            held.key(ENTER, true),
            KeyUse::Host,
            "Ctrl+Alt+Enter goes to the host"
        );
        held.key(ENTER, false);
        held.key(SHIFT_RIGHT, true);
        assert_eq!(
            held.key(ENTER, true),
            KeyUse::Shortcut(Shortcut::ToggleFullscreen)
        );
        assert_eq!(held.key(Q, true), KeyUse::Shortcut(Shortcut::Disconnect));
        assert_eq!(held.key(S, true), KeyUse::Shortcut(Shortcut::ToggleStats));
        assert_eq!(held.key(M, true), KeyUse::Shortcut(Shortcut::ToggleMute));
        assert_eq!(
            held.key(N, true),
            KeyUse::Shortcut(Shortcut::ToggleMicrophone)
        );
        assert_eq!(
            held.key(C, true),
            KeyUse::Shortcut(Shortcut::ToggleClipboard)
        );
        assert_eq!(held.key(V, true), KeyUse::Shortcut(Shortcut::SendFiles));
        assert_eq!(held.key(X, true), KeyUse::Shortcut(Shortcut::CancelFiles));
        assert_eq!(held.key(D, true), KeyUse::Shortcut(Shortcut::NextDisplay));
        assert_eq!(
            held.key(DIGIT_1, true),
            KeyUse::Shortcut(Shortcut::ShowDisplay(1))
        );
        assert_eq!(
            held.key(DIGIT_9, true),
            KeyUse::Shortcut(Shortcut::ShowDisplay(9))
        );
        assert_eq!(
            held.key(DIGIT_0, true),
            KeyUse::Shortcut(Shortcut::MadeDisplay)
        );
        assert_eq!(held.key(SPACE, true), KeyUse::Shortcut(Shortcut::Menu));
        assert_eq!(held.key(W, true), KeyUse::Shortcut(Shortcut::NewWindow));
        held.key(ALT_LEFT, false);
        held.key(Q, false);
        assert_eq!(held.key(Q, true), KeyUse::Host);
    }

    #[test]
    fn keys_the_menu_took_stay_from_the_host_until_let_go() {
        let mut held = Held::default();
        for key in [CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT] {
            held.key(key, true);
        }
        assert_eq!(held.key(SPACE, true), KeyUse::Shortcut(Shortcut::Menu));
        held.keep_from_host();
        held.key(SPACE, false);
        assert_eq!(
            held.key(SPACE, true),
            KeyUse::Shortcut(Shortcut::Menu),
            "the chord still held closes it"
        );
        const ESCAPE: u16 = 0x29;
        held.key(ESCAPE, true);
        held.keep_from_host();
        assert_eq!(held.key(ESCAPE, false), KeyUse::Ignore);
        assert_eq!(held.key(CONTROL_LEFT, false), KeyUse::Ignore);
    }

    #[test]
    fn a_held_shortcut_acts_once() {
        let mut held = Held::default();
        for key in [CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT] {
            held.key(key, true);
        }
        assert_eq!(held.key(M, true), KeyUse::Shortcut(Shortcut::ToggleMute));
        assert_eq!(held.key(M, true), KeyUse::Ignore, "a repeat");
        assert_eq!(
            held.key(M, false),
            KeyUse::Ignore,
            "the host never saw it pressed"
        );
        assert_eq!(held.key(M, true), KeyUse::Shortcut(Shortcut::ToggleMute));

        let mut held = Held::default();
        held.key(M, true);
        for key in [CONTROL_LEFT, ALT_LEFT, SHIFT_LEFT] {
            held.key(key, true);
        }
        assert_eq!(
            held.key(M, true),
            KeyUse::Host,
            "a repeat of a key the host has"
        );
        assert_eq!(held.key(M, false), KeyUse::Host);
    }

    #[test]
    fn buttons_report_whether_any_is_down() {
        let mut held = Held::default();
        held.button(MouseButton::Left, true);
        held.button(MouseButton::Right, true);
        held.button(MouseButton::Left, false);
        assert!(held.any_button());
        assert!(held.holds(MouseButton::Right) && !held.holds(MouseButton::Left));
        held.button(MouseButton::Right, false);
        assert!(!held.any_button());
    }

    #[test]
    fn clear_forgets_modifiers() {
        let mut held = Held::default();
        held.key(CONTROL_LEFT, true);
        held.key(ALT_LEFT, true);
        held.key(SHIFT_LEFT, true);
        held.clear();
        assert_eq!(held.key(ENTER, true), KeyUse::Host);
    }
}
