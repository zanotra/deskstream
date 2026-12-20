//! The client's keyboard and mouse, injected with `SendInput` from a dedicated input thread that
//! follows Windows' active input desktop (`Default` and `Winlogon`).
//!
//! When running as `NT AUTHORITY\SYSTEM` inside the Windows Service worker, switching the input
//! thread's desktop via `OpenInputDesktop` + `SetThreadDesktop` lets input reach UAC prompts,
//! lock screens, sign-in screens, and elevated windows (lifting UIPI). When running as a normal
//! user, `OpenInputDesktop` on `Winlogon` fails with access denied and Windows continues to refuse
//! secure-desktop and elevated input, logged at debug level.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use deskstream_proto::input::{InputEvent, MouseButton};
use tracing::{debug, info, warn};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
    MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
    MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
    MOUSEEVENTF_XUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};

use super::desktop::{DesktopSwitch, ThreadDesktop};
use crate::windows_input::{Action, Rect, Translator};

/// How often the input thread checks whether Windows switched the active input desktop when no
/// failure or capture desktop-switch notification has triggered a check yet.
const INPUT_DESKTOP_CHECK_INTERVAL: Duration = Duration::from_millis(250);

/// Whether the input thread should re-check `OpenInputDesktop` before calling `SendInput`.
fn should_check_input_desktop(seen_epoch: u64, current_epoch: u64, elapsed: Duration) -> bool {
    seen_epoch != current_epoch || elapsed >= INPUT_DESKTOP_CHECK_INTERVAL
}

/// `XBUTTON1` and `XBUTTON2`, the back and forward buttons.
const XBUTTON1: i32 = 1;
const XBUTTON2: i32 = 2;

enum InputCommand {
    SetMonitor { monitor: Rect, desktop: Rect },
    Event(InputEvent),
}

pub struct Injector {
    commands: Mutex<Option<mpsc::Sender<InputCommand>>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Injector {
    pub fn new(
        monitor: Rect,
        desktop: Rect,
        desktop_epoch: Arc<AtomicU64>,
    ) -> Result<Self, String> {
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("deskstream-input".into())
            .spawn(move || run(monitor, desktop, desktop_epoch, rx))
            .map_err(|error| format!("could not start the input thread: {error}"))?;
        Ok(Self {
            commands: Mutex::new(Some(tx)),
            thread: Mutex::new(Some(thread)),
        })
    }

    /// Positions land on `monitor` from now on, on a desktop now spanning `desktop`.
    pub fn set_monitor(&self, monitor: Rect, desktop: Rect) {
        self.send(InputCommand::SetMonitor { monitor, desktop });
    }

    pub fn handle(&self, event: InputEvent) {
        self.send(InputCommand::Event(event));
    }

    fn send(&self, command: InputCommand) {
        let guard = self
            .commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(command);
        }
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        // Closing the channel lets the input thread finish any queued ReleaseAll before exiting.
        self.commands
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(thread) = self
            .thread
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            && thread.join().is_err()
        {
            warn!("the input thread panicked");
        }
    }
}

fn run(
    monitor: Rect,
    desktop_rect: Rect,
    desktop_epoch: Arc<AtomicU64>,
    rx: mpsc::Receiver<InputCommand>,
) {
    let mut translator = Translator::new(monitor, desktop_rect);
    let mut desktop = ThreadDesktop::current();
    let mut seen_epoch = desktop_epoch.load(Ordering::Acquire);
    let mut last_sync = Instant::now();
    // Attach immediately if the session began on the lock or sign-in screen.
    sync_input_desktop(&mut desktop);

    while let Ok(command) = rx.recv() {
        match command {
            InputCommand::SetMonitor { monitor, desktop } => {
                translator.set_monitor(monitor, desktop);
            }
            InputCommand::Event(event) => {
                let actions = translator.translate(event);
                if actions.is_empty() {
                    continue;
                }
                let current_epoch = desktop_epoch.load(Ordering::Acquire);
                let now = Instant::now();
                if should_check_input_desktop(
                    seen_epoch,
                    current_epoch,
                    now.saturating_duration_since(last_sync),
                ) {
                    seen_epoch = current_epoch;
                    last_sync = now;
                    sync_input_desktop(&mut desktop);
                }

                let inputs: Vec<INPUT> = actions.into_iter().map(input).collect();
                let sent = send_inputs(&inputs);
                if sent as usize != inputs.len() {
                    // A desktop transition (UAC prompt, lock screen, or sign-in screen) may have
                    // occurred since our last check. Follow the active input desktop and retry once.
                    last_sync = Instant::now();
                    seen_epoch = desktop_epoch.load(Ordering::Acquire);
                    if sync_input_desktop(&mut desktop) {
                        let retry = send_inputs(&inputs);
                        if retry as usize != inputs.len() {
                            debug!(
                                sent = retry,
                                total = inputs.len(),
                                "Windows refused input after desktop switch: {}",
                                windows_core::Error::from_thread()
                            );
                        }
                    } else {
                        // UIPI or the secure desktop when running without SYSTEM privileges.
                        debug!(
                            sent,
                            total = inputs.len(),
                            "Windows refused input: {}",
                            windows_core::Error::from_thread()
                        );
                    }
                }
            }
        }
    }
}

/// Returns `true` when the input thread switched to a different desktop.
fn sync_input_desktop(desktop: &mut ThreadDesktop) -> bool {
    match desktop.sync_to_input() {
        Ok(DesktopSwitch::Unchanged) => false,
        Ok(DesktopSwitch::Switched { from, to }) => {
            info!(?from, ?to, "input attached to active input desktop");
            true
        }
        Err(error) => {
            debug!("{error}");
            false
        }
    }
}

fn send_inputs(inputs: &[INPUT]) -> u32 {
    // SAFETY: the inputs are fully initialized and their size is the INPUT structure's.
    unsafe { SendInput(inputs, size_of::<INPUT>() as i32) }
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

#[test]
fn check_desktop_on_new_epoch_or_timeout() {
    assert!(!should_check_input_desktop(
        3,
        3,
        Duration::from_millis(100)
    ));
    assert!(should_check_input_desktop(3, 4, Duration::from_millis(1)));
    assert!(should_check_input_desktop(
        3,
        3,
        INPUT_DESKTOP_CHECK_INTERVAL
    ));
}
