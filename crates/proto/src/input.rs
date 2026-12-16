//! Input events in a form neither platform owns: keys as USB HID keyboard usages, pointer
//! positions normalized to the captured display.

use serde::{Deserialize, Serialize};

/// Pointer coordinates span `0..=POINTER_MAX` across the captured display on each axis, so the
/// client never needs the host's point size or scale factor.
pub const POINTER_MAX: u16 = u16::MAX;

/// One wheel notch, in the units of [`InputEvent::Scroll`]. Matches Windows' `WHEEL_DELTA`, so a
/// high-resolution wheel or touchpad can send fractions of a notch.
pub const SCROLL_NOTCH: i32 = 120;

/// How far one notch scrolls on a Mac host, in points: about what a Mac mouse wheel scrolls in a
/// text view. A Mac client turns trackpad points back
/// into notches with it, so scrolling from one Mac to another keeps its distance.
pub const POINTS_PER_NOTCH: i32 = 40;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InputEvent {
    /// Only sent on the control stream when the connection has no datagram support.
    PointerMove { x: u16, y: u16 },
    /// Carries the pointer position so the click lands where the user saw it, even if the
    /// datagram with the last move was lost.
    Button {
        button: MouseButton,
        down: bool,
        x: u16,
        y: u16,
    },
    /// Positive `dy` scrolls content up (wheel away from the user), positive `dx` scrolls right,
    /// both in [`SCROLL_NOTCH`] units.
    Scroll { dx: i32, dy: i32 },
    /// `usage` is a HID keyboard page (0x07) usage ID, see [`crate::keys`].
    Key { usage: u16, down: bool },
    /// The client lost focus or is closing: release every key and button it holds down.
    ReleaseAll,
}
