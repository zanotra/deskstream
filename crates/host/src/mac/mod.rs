//! Everything that needs macOS: capture of the screen and sound, encoding, input injection, the
//! PC's microphone, permissions and the menu bar.

pub mod app;
mod awake;
mod capture;
mod cf;
mod cursor;
mod display;
mod encoder;
mod input;
mod machine;
mod made;
mod made_displays;
mod microphone;
pub mod permissions;
mod platform;
mod sound;

pub use crate::made_displays::MadeDisplays;
pub use awake::raise_thread_qos;
pub use display::{DisplayPublisher, publish as publish_displays};
pub use machine::machine;
pub use made::serve as serve_made_display;
pub use microphone::available as blackhole_available;
pub use platform::MacPlatform;

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use objc2_core_foundation::{CFRetained, CFString};

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C" {
    fn SCDynamicStoreCopyComputerName(store: *const c_void, encoding: *mut u32) -> *mut CFString;
}

/// The name people gave this Mac in System Settings, which clients show when pairing.
pub fn computer_name() -> String {
    // SAFETY: a null store asks for the system's; the result is a +1 CFString or null.
    let name = unsafe { SCDynamicStoreCopyComputerName(ptr::null(), ptr::null_mut()) };
    NonNull::new(name)
        // SAFETY: the copy is ours to release.
        .map(|name| unsafe { CFRetained::from_raw(name) }.to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "Mac".to_owned())
}
