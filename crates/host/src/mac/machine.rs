//! Reads which Mac this is.

use std::ffi::{CStr, c_char};

use deskstream_proto::control::Machine;
use objc2_core_foundation::{CFData, CFString};
use objc2_io_kit::{IOObjectRelease, IORegistryEntryCreateCFProperty, IORegistryEntryFromPath};

use crate::machine::from_mac_model;

/// The shape of this Mac, None when its model names no family the client draws.
pub fn machine() -> Option<Machine> {
    let model = product_name().or_else(hardware_model);
    let machine = model.as_deref().and_then(from_mac_model);
    tracing::info!(?model, ?machine, "this Mac's model");
    machine
}

/// The marketing name Apple silicon Macs keep in the device tree, such as
/// "MacBook Pro (16-inch, M5 Pro)". Intel Macs have none.
fn product_name() -> Option<String> {
    let mut path = [0 as c_char; 512];
    for (slot, byte) in path.iter_mut().zip(c"IODeviceTree:/product".to_bytes()) {
        *slot = *byte as c_char;
    }
    // SAFETY: the path is NUL-terminated inside its 512-byte buffer; 0 is the default main port.
    let entry = unsafe { IORegistryEntryFromPath(0, &mut path) };
    if entry == 0 {
        return None;
    }
    // SAFETY: a live registry entry and a valid key; the result is ours to release.
    let value = unsafe {
        IORegistryEntryCreateCFProperty(
            entry,
            Some(&CFString::from_static_str("product-name")),
            None,
            0,
        )
    };
    IOObjectRelease(entry);
    let data = value?.downcast::<CFData>().ok()?.to_vec();
    // The property is a C string, NUL included.
    let name = CStr::from_bytes_until_nul(&data).ok()?.to_str().ok()?;
    (!name.is_empty()).then(|| name.to_owned())
}

/// The model identifier, such as "MacBookPro16,1", which on Intel Macs names the family.
fn hardware_model() -> Option<String> {
    let mut buffer = [0u8; 64];
    let mut len = buffer.len();
    // SAFETY: a NUL-terminated name, and a buffer with its length for the result.
    let status = unsafe {
        libc::sysctlbyname(
            c"hw.model".as_ptr(),
            buffer.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if status != 0 {
        return None;
    }
    let model = CStr::from_bytes_until_nul(&buffer[..len])
        .ok()?
        .to_str()
        .ok()?;
    (!model.is_empty()).then(|| model.to_owned())
}
