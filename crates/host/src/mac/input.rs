//! Posts the client's input as HID-level events, as if a keyboard and mouse were attached.

use std::sync::Mutex;
use std::time::Instant;

use deskstream_proto::control::{MAX_STREAMS, Slot};
use deskstream_proto::input::{InputEvent, MouseButton, POINTER_MAX};
use objc2_core_foundation::{CFRetained, CGPoint};
use objc2_core_graphics::{
    CGDirectDisplayID, CGDisplayBounds, CGEvent, CGEventField, CGEventFlags, CGEventSource,
    CGEventSourceStateID, CGEventTapLocation, CGEventType, CGMouseButton, CGScrollEventUnit,
};
use objc2_foundation::{NSNumber, NSUserDefaults, ns_string};
use tracing::warn;

use crate::input_state::{Action, Flags, InputState, MouseKind, Spot};
use crate::scroll::{self, Scroll};

struct State {
    input: InputState,
    /// The display each stream shows, which its pointer coordinates map onto.
    displays: [Option<CGDirectDisplayID>; MAX_STREAMS],
    source: Option<CFRetained<CGEventSource>>,
}

impl State {
    fn display(&self, slot: Slot) -> Option<CGDirectDisplayID> {
        self.displays.get(usize::from(slot)).copied().flatten()
    }
}

/// One session's keyboard and mouse, with the keys and buttons it holds down, whichever of its
/// streams they came through.
pub struct Injector {
    state: Mutex<State>,
}

// SAFETY: the event source is only touched under the mutex.
unsafe impl Send for Injector {}
unsafe impl Sync for Injector {}

/// The Mac's scroll speed for a mouse, from System Settings.
fn mouse_scroll_speed() -> f64 {
    NSUserDefaults::standardUserDefaults()
        .objectForKey(ns_string!("com.apple.scrollwheel.scaling"))
        .and_then(|speed| speed.downcast::<NSNumber>().ok())
        .map_or(scroll::DEFAULT_SPEED, |speed| speed.doubleValue())
}

impl Injector {
    /// With `raw_wheel` the client sends its wheel as it turned, and it scrolls as a mouse on
    /// this Mac would, at the speed set when the session starts.
    pub fn new(raw_wheel: bool) -> Self {
        let scroll = if raw_wheel {
            Scroll::raw_wheel(mouse_scroll_speed())
        } else {
            Scroll::default()
        };
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState);
        Self {
            state: Mutex::new(State {
                input: InputState::new(scroll),
                displays: [None; MAX_STREAMS],
                source,
            }),
        }
    }

    /// Pointer coordinates from stream `slot` map onto `display` from now on; with None, they
    /// land nowhere.
    pub fn set_display(&self, slot: Slot, display: Option<CGDirectDisplayID>) {
        if let Some(shown) = self.lock().displays.get_mut(usize::from(slot)) {
            *shown = display;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Posts `event` from stream `slot`.
    pub fn handle(&self, slot: Slot, event: InputEvent) {
        let mut state = self.lock();
        // A stream closed meanwhile has nowhere to point or press, and recording either would
        // turn the open streams' next moves into drags. Releases and keys still go through.
        if state.display(slot).is_none()
            && matches!(
                event,
                InputEvent::PointerMove { .. } | InputEvent::Button { down: true, .. }
            )
        {
            return;
        }
        let actions = state.input.apply(slot, event, Instant::now());
        for action in actions {
            if post(&state, action).is_none() {
                // The kind only: keys and positions are what the person typed and pointed at.
                warn!(kind = action.kind(), "could not create an input event");
            }
        }
    }
}

fn point(display: CGDirectDisplayID, at: Spot) -> CGPoint {
    let bounds = CGDisplayBounds(display);
    let scale = |value: u16, extent: f64| f64::from(value) / f64::from(POINTER_MAX) * extent;
    CGPoint {
        x: bounds.origin.x + scale(at.x, bounds.size.width - 1.0),
        y: bounds.origin.y + scale(at.y, bounds.size.height - 1.0),
    }
}

fn mouse_type(kind: MouseKind, button: MouseButton) -> (CGEventType, CGMouseButton) {
    let cg_button = match button {
        MouseButton::Left => CGMouseButton::Left,
        MouseButton::Right => CGMouseButton::Right,
        MouseButton::Middle | MouseButton::Back | MouseButton::Forward => CGMouseButton::Center,
    };
    let kind = match (kind, cg_button) {
        (MouseKind::Move, _) => CGEventType::MouseMoved,
        (MouseKind::Down, CGMouseButton::Left) => CGEventType::LeftMouseDown,
        (MouseKind::Down, CGMouseButton::Right) => CGEventType::RightMouseDown,
        (MouseKind::Down, _) => CGEventType::OtherMouseDown,
        (MouseKind::Up, CGMouseButton::Left) => CGEventType::LeftMouseUp,
        (MouseKind::Up, CGMouseButton::Right) => CGEventType::RightMouseUp,
        (MouseKind::Up, _) => CGEventType::OtherMouseUp,
        (MouseKind::Drag, CGMouseButton::Left) => CGEventType::LeftMouseDragged,
        (MouseKind::Drag, CGMouseButton::Right) => CGEventType::RightMouseDragged,
        (MouseKind::Drag, _) => CGEventType::OtherMouseDragged,
    };
    (kind, cg_button)
}

/// macOS numbers the buttons beyond the first two from 2.
fn button_number(button: MouseButton) -> i64 {
    match button {
        MouseButton::Left => 0,
        MouseButton::Right => 1,
        MouseButton::Middle => 2,
        MouseButton::Back => 3,
        MouseButton::Forward => 4,
    }
}

/// Posts `action`, its pointer position on the display its stream shows. With no display a button
/// still lets go, where the pointer is, and the pointer goes nowhere.
fn post(state: &State, action: Action) -> Option<()> {
    let source = state.source.as_deref();
    let (event, flags) = match action {
        Action::Key {
            keycode,
            down,
            flags,
        } => (CGEvent::new_keyboard_event(source, keycode, down)?, flags),
        Action::Modifier { keycode, flags } => {
            let event = CGEvent::new_keyboard_event(source, keycode, true)?;
            CGEvent::set_type(Some(&event), CGEventType::FlagsChanged);
            (event, flags)
        }
        Action::Mouse {
            kind,
            button,
            at,
            clicks,
            flags,
        } => {
            let at = match (state.display(at.slot), kind) {
                (Some(display), _) => point(display, at),
                (None, MouseKind::Up) => CGEvent::location(CGEvent::new(source).as_deref()),
                (None, _) => return Some(()),
            };
            let (event_type, cg_button) = mouse_type(kind, button);
            let event = CGEvent::new_mouse_event(source, event_type, at, cg_button)?;
            CGEvent::set_integer_value_field(
                Some(&event),
                CGEventField::MouseEventButtonNumber,
                button_number(button),
            );
            if matches!(kind, MouseKind::Down | MouseKind::Up) {
                CGEvent::set_integer_value_field(
                    Some(&event),
                    CGEventField::MouseEventClickState,
                    clicks,
                );
            }
            (event, flags)
        }
        Action::Scroll { dx, dy, flags } => {
            // The second wheel scrolls content left for positive values.
            let event = CGEvent::new_scroll_wheel_event2(
                source,
                CGScrollEventUnit::Pixel,
                2,
                dy,
                dx.saturating_neg(),
                0,
            )?;
            (event, flags)
        }
    };
    CGEvent::set_flags(Some(&event), CGEventFlags(flags.0));
    CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
    Some(())
}

/// Locks the screen with Control-Command-Q, macOS's own Lock Screen shortcut, typed as a
/// keyboard would: the system takes it before any app does, and it needs no permission beyond
/// the Accessibility the host already has to type.
pub fn lock_screen() -> Result<(), String> {
    // Virtual key codes from HIToolbox's Events.h.
    const CONTROL: u16 = 0x3B;
    const COMMAND: u16 = 0x37;
    const Q: u16 = 0x0C;
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState);
    let source = source.as_deref();
    let held = CGEventFlags::MaskControl.bits() | CGEventFlags::MaskCommand.bits();
    let steps = [
        (CONTROL, true, CGEventFlags::MaskControl.bits(), true),
        (COMMAND, true, held, true),
        (Q, true, held, false),
        (Q, false, held, false),
        (COMMAND, false, CGEventFlags::MaskControl.bits(), true),
        (CONTROL, false, 0, true),
    ];
    for (keycode, down, flags, modifier) in steps {
        let event = CGEvent::new_keyboard_event(source, keycode, down)
            .ok_or("could not create the Lock Screen keystroke")?;
        if modifier {
            CGEvent::set_type(Some(&event), CGEventType::FlagsChanged);
        }
        CGEvent::set_flags(Some(&event), CGEventFlags(flags));
        CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
    }
    Ok(())
}

// The pure input module mirrors these bit values.
const _: () = assert!(Flags::SHIFT == CGEventFlags::MaskShift.bits());
const _: () = assert!(Flags::CONTROL == CGEventFlags::MaskControl.bits());
const _: () = assert!(Flags::OPTION == CGEventFlags::MaskAlternate.bits());
const _: () = assert!(Flags::COMMAND == CGEventFlags::MaskCommand.bits());
const _: () = assert!(Flags::CAPS_LOCK == CGEventFlags::MaskAlphaShift.bits());
