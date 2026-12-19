//! The client's keyboard and mouse, injected with `SendInput` into the signed-in user's desktop.
//! Windows refuses it for windows of elevated apps and on the secure desktop (UAC prompts, the
//! lock screen) while the host runs as the user.

use std::sync::Mutex;

use deskstream_proto::input::{InputEvent, MouseButton};
use tracing::debug;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};

use crate::windows_input::{Action, Rect, Translator};

/// `XBUTTON1` and `XBUTTON2`, the back and forward buttons.
const XBUTTON1: i32 = 1;
const XBUTTON2: i32 = 2;

pub struct Injector {
    translator: Mutex<Translator>,
}

impl Injector {
    pub fn new(monitor: Rect, desktop: Rect) -> Self {
        Self {
            translator: Mutex::new(Translator::new(monitor, desktop)),
        }
    }

    /// Positions land on `monitor` from now on, on a desktop now spanning `desktop`.
    pub fn set_monitor(&self, monitor: Rect, desktop: Rect) {
        self.translator().set_monitor(monitor, desktop);
    }

    fn translator(&self) -> std::sync::MutexGuard<'_, Translator> {
        self.translator
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn handle(&self, event: InputEvent) {
        let actions = self.translator().translate(event);
        if actions.is_empty() {
            return;
        }
        let inputs: Vec<INPUT> = actions.into_iter().map(input).collect();
        // SAFETY: the inputs are fully initialized and their size is the INPUT structure's.
        let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        if sent as usize != inputs.len() {
            // UIPI or the secure desktop: Windows says nothing more than that it refused.
            debug!(
                sent,
                total = inputs.len(),
                "Windows refused input: {}",
                windows_core::Error::from_thread()
            );
        }
    }
}

fn keyboard(vk: u16, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn mouse(dx: i32, dy: i32, data: i32, flags: MOUSE_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                // A signed amount carried in an unsigned field, as Windows reads it.
                mouseData: data as u32,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn input(action: Action) -> INPUT {
    match action {
        Action::Key { scan, extended, up } => {
            let mut flags = KEYEVENTF_SCANCODE;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if up {
                flags |= KEYEVENTF_KEYUP;
            }
            keyboard(0, scan, flags)
        }
        Action::VirtualKey { vk, up } => keyboard(
            vk,
            0,
            if up {
                KEYEVENTF_KEYUP
            } else {
                KEYBD_EVENT_FLAGS(0)
            },
        ),
        Action::Move { x, y } => mouse(
            x,
            y,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        ),
        Action::Button { button, down } => {
            let (flags, data) = match (button, down) {
                (MouseButton::Left, true) => (MOUSEEVENTF_LEFTDOWN, 0),
                (MouseButton::Left, false) => (MOUSEEVENTF_LEFTUP, 0),
                (MouseButton::Right, true) => (MOUSEEVENTF_RIGHTDOWN, 0),
                (MouseButton::Right, false) => (MOUSEEVENTF_RIGHTUP, 0),
                (MouseButton::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN, 0),
                (MouseButton::Middle, false) => (MOUSEEVENTF_MIDDLEUP, 0),
                (MouseButton::Back, true) => (MOUSEEVENTF_XDOWN, XBUTTON1),
                (MouseButton::Back, false) => (MOUSEEVENTF_XUP, XBUTTON1),
                (MouseButton::Forward, true) => (MOUSEEVENTF_XDOWN, XBUTTON2),
                (MouseButton::Forward, false) => (MOUSEEVENTF_XUP, XBUTTON2),
            };
            mouse(0, 0, data, flags)
        }
        Action::Wheel { delta, horizontal } => mouse(
            0,
            0,
            delta,
            if horizontal {
                MOUSEEVENTF_HWHEEL
            } else {
                MOUSEEVENTF_WHEEL
            },
        ),
    }
}
