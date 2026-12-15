//! Screen Recording lets the host capture the display; Accessibility lets it post keyboard and
//! mouse events. macOS grants both per app signature, and only a person at the Mac can grant them.

use std::ffi::c_void;

use objc2_core_foundation::{CFBoolean, CFString, CFType};
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};

use super::cf::dictionary;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrustedWithOptions(options: *const c_void) -> u8;
    static kAXTrustedCheckOptionPrompt: &'static CFString;
}

pub const SCREEN_RECORDING_SETTINGS: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
pub const ACCESSIBILITY_SETTINGS: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility";

pub fn screen_recording_allowed() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// Shows the system prompt the first time; afterwards the person has to use System Settings.
pub fn request_screen_recording() -> bool {
    CGRequestScreenCaptureAccess()
}

/// With `prompt`, macOS shows its dialog pointing at System Settings when access is missing.
pub fn accessibility_allowed(prompt: bool) -> bool {
    // SAFETY: the options dictionary holds the documented key with a CFBoolean.
    unsafe {
        let key: &CFString = kAXTrustedCheckOptionPrompt;
        let value: &CFType = CFBoolean::new(prompt);
        let options = dictionary(&[(key, value)]);
        let options: *const _ = &*options;
        AXIsProcessTrustedWithOptions(options.cast()) != 0
    }
}
