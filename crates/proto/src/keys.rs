//! Key translation through USB HID keyboard usages (page 0x07), the one code every platform's
//! physical keys map onto. The client turns a Windows scan code or macOS virtual key code into a
//! usage and the host turns the usage into its own code, so keys travel by position, not by
//! character, and the host's own keyboard layout decides what each one types. The table follows the USB HID Usage
//! Tables and Chromium's `dom_code_data.inc`.

/// Windows scan codes are written with the 0xE0 prefix in the high byte for extended keys, the
/// form `MapVirtualKeyW(.., MAPVK_VK_TO_VSC_EX)` returns.
struct Key {
    usage: u16,
    windows: u16,
    mac: Option<u16>,
}

const fn key(usage: u16, windows: u16, mac: u16) -> Key {
    Key {
        usage,
        windows,
        mac: Some(mac),
    }
}

/// A key macOS has no virtual key code for. It still travels, so a later host can map it.
const fn no_mac(usage: u16, windows: u16) -> Key {
    Key {
        usage,
        windows,
        mac: None,
    }
}

pub const CONTROL_LEFT: u16 = 0xe0;
pub const SHIFT_LEFT: u16 = 0xe1;
pub const ALT_LEFT: u16 = 0xe2;
pub const META_LEFT: u16 = 0xe3;
pub const CONTROL_RIGHT: u16 = 0xe4;
pub const SHIFT_RIGHT: u16 = 0xe5;
pub const ALT_RIGHT: u16 = 0xe6;
pub const META_RIGHT: u16 = 0xe7;
pub const CAPS_LOCK: u16 = 0x39;

#[rustfmt::skip]
const KEYS: &[Key] = &[
    key(0x04, 0x001e, 0x00), // KeyA
    key(0x05, 0x0030, 0x0b), // KeyB
    key(0x06, 0x002e, 0x08), // KeyC
    key(0x07, 0x0020, 0x02), // KeyD
    key(0x08, 0x0012, 0x0e), // KeyE
    key(0x09, 0x0021, 0x03), // KeyF
    key(0x0a, 0x0022, 0x05), // KeyG
    key(0x0b, 0x0023, 0x04), // KeyH
    key(0x0c, 0x0017, 0x22), // KeyI
    key(0x0d, 0x0024, 0x26), // KeyJ
    key(0x0e, 0x0025, 0x28), // KeyK
    key(0x0f, 0x0026, 0x25), // KeyL
    key(0x10, 0x0032, 0x2e), // KeyM
    key(0x11, 0x0031, 0x2d), // KeyN
    key(0x12, 0x0018, 0x1f), // KeyO
    key(0x13, 0x0019, 0x23), // KeyP
    key(0x14, 0x0010, 0x0c), // KeyQ
    key(0x15, 0x0013, 0x0f), // KeyR
    key(0x16, 0x001f, 0x01), // KeyS
    key(0x17, 0x0014, 0x11), // KeyT
    key(0x18, 0x0016, 0x20), // KeyU
    key(0x19, 0x002f, 0x09), // KeyV
    key(0x1a, 0x0011, 0x0d), // KeyW
    key(0x1b, 0x002d, 0x07), // KeyX
    key(0x1c, 0x0015, 0x10), // KeyY
    key(0x1d, 0x002c, 0x06), // KeyZ
    key(0x1e, 0x0002, 0x12), // Digit1
    key(0x1f, 0x0003, 0x13), // Digit2
    key(0x20, 0x0004, 0x14), // Digit3
    key(0x21, 0x0005, 0x15), // Digit4
    key(0x22, 0x0006, 0x17), // Digit5
    key(0x23, 0x0007, 0x16), // Digit6
    key(0x24, 0x0008, 0x1a), // Digit7
    key(0x25, 0x0009, 0x1c), // Digit8
    key(0x26, 0x000a, 0x19), // Digit9
    key(0x27, 0x000b, 0x1d), // Digit0
    key(0x28, 0x001c, 0x24), // Enter
    key(0x29, 0x0001, 0x35), // Escape
    key(0x2a, 0x000e, 0x33), // Backspace
    key(0x2b, 0x000f, 0x30), // Tab
    key(0x2c, 0x0039, 0x31), // Space
    key(0x2d, 0x000c, 0x1b), // Minus
    key(0x2e, 0x000d, 0x18), // Equal
    key(0x2f, 0x001a, 0x21), // BracketLeft
    key(0x30, 0x001b, 0x1e), // BracketRight
    // Windows reports the ISO '#' key with Backslash's scan code, so 0x2b maps to Backslash.
    key(0x31, 0x002b, 0x2a), // Backslash
    key(0x33, 0x0027, 0x29), // Semicolon
    key(0x34, 0x0028, 0x27), // Quote
    key(0x35, 0x0029, 0x32), // Backquote
    key(0x36, 0x0033, 0x2b), // Comma
    key(0x37, 0x0034, 0x2f), // Period
    key(0x38, 0x0035, 0x2c), // Slash
    key(0x39, 0x003a, 0x39), // CapsLock
    key(0x3a, 0x003b, 0x7a), // F1
    key(0x3b, 0x003c, 0x78), // F2
    key(0x3c, 0x003d, 0x63), // F3
    key(0x3d, 0x003e, 0x76), // F4
    key(0x3e, 0x003f, 0x60), // F5
    key(0x3f, 0x0040, 0x61), // F6
    key(0x40, 0x0041, 0x62), // F7
    key(0x41, 0x0042, 0x64), // F8
    key(0x42, 0x0043, 0x65), // F9
    key(0x43, 0x0044, 0x6d), // F10
    key(0x44, 0x0057, 0x67), // F11
    key(0x45, 0x0058, 0x6f), // F12
    no_mac(0x46, 0xe037),    // PrintScreen
    no_mac(0x47, 0x0046),    // ScrollLock
    no_mac(0x48, 0x0045),    // Pause
    key(0x49, 0xe052, 0x72), // Insert, the Mac's Help key
    key(0x4a, 0xe047, 0x73), // Home
    key(0x4b, 0xe049, 0x74), // PageUp
    key(0x4c, 0xe053, 0x75), // Delete
    key(0x4d, 0xe04f, 0x77), // End
    key(0x4e, 0xe051, 0x79), // PageDown
    key(0x4f, 0xe04d, 0x7c), // ArrowRight
    key(0x50, 0xe04b, 0x7b), // ArrowLeft
    key(0x51, 0xe050, 0x7d), // ArrowDown
    key(0x52, 0xe048, 0x7e), // ArrowUp
    key(0x53, 0xe045, 0x47), // NumLock, the Mac keypad's Clear key
    key(0x54, 0xe035, 0x4b), // NumpadDivide
    key(0x55, 0x0037, 0x43), // NumpadMultiply
    key(0x56, 0x004a, 0x4e), // NumpadSubtract
    key(0x57, 0x004e, 0x45), // NumpadAdd
    key(0x58, 0xe01c, 0x4c), // NumpadEnter
    key(0x59, 0x004f, 0x53), // Numpad1
    key(0x5a, 0x0050, 0x54), // Numpad2
    key(0x5b, 0x0051, 0x55), // Numpad3
    key(0x5c, 0x004b, 0x56), // Numpad4
    key(0x5d, 0x004c, 0x57), // Numpad5
    key(0x5e, 0x004d, 0x58), // Numpad6
    key(0x5f, 0x0047, 0x59), // Numpad7
    key(0x60, 0x0048, 0x5b), // Numpad8
    key(0x61, 0x0049, 0x5c), // Numpad9
    key(0x62, 0x0052, 0x52), // Numpad0
    key(0x63, 0x0053, 0x41), // NumpadDecimal
    key(0x64, 0x0056, 0x0a), // IntlBackslash, the ISO key beside left Shift
    key(0x65, 0xe05d, 0x6e), // ContextMenu
    key(0x67, 0x0059, 0x51), // NumpadEqual
    key(0x68, 0x0064, 0x69), // F13
    key(0x69, 0x0065, 0x6b), // F14
    key(0x6a, 0x0066, 0x71), // F15
    key(0x6b, 0x0067, 0x6a), // F16
    key(0x6c, 0x0068, 0x40), // F17
    key(0x6d, 0x0069, 0x4f), // F18
    key(0x6e, 0x006a, 0x50), // F19
    key(0x6f, 0x006b, 0x5a), // F20
    no_mac(0x70, 0x006c),    // F21
    no_mac(0x71, 0x006d),    // F22
    no_mac(0x72, 0x006e),    // F23
    no_mac(0x73, 0x0076),    // F24
    key(0x85, 0x007e, 0x5f), // NumpadComma
    key(0x87, 0x0073, 0x5e), // IntlRo
    no_mac(0x88, 0x0070),    // KanaMode
    key(0x89, 0x007d, 0x5d), // IntlYen
    no_mac(0x8a, 0x0079),    // Convert
    no_mac(0x8b, 0x007b),    // NonConvert
    key(0x90, 0x0072, 0x68), // Lang1, the Mac's Kana key
    key(0x91, 0x0071, 0x66), // Lang2, the Mac's Eisu key
    key(CONTROL_LEFT, 0x001d, 0x3b),
    key(SHIFT_LEFT, 0x002a, 0x38),
    key(ALT_LEFT, 0x0038, 0x3a),     // Option
    key(META_LEFT, 0xe05b, 0x37),    // Windows key to Command
    key(CONTROL_RIGHT, 0xe01d, 0x3e),
    key(SHIFT_RIGHT, 0x0036, 0x3c),
    key(ALT_RIGHT, 0xe038, 0x3d),    // Option
    key(META_RIGHT, 0xe05c, 0x36),   // Windows key to Command
];

/// The HID usage for a Windows scan code, extended keys carrying 0xE0 in the high byte.
pub fn usage_from_windows_scancode(scancode: u16) -> Option<u16> {
    KEYS.iter()
        .find(|key| key.windows == scancode)
        .map(|key| key.usage)
}

/// The Windows scan code for a HID usage, extended keys carrying 0xE0 in the high byte.
pub fn windows_scancode(usage: u16) -> Option<u16> {
    KEYS.iter()
        .find(|key| key.usage == usage)
        .map(|key| key.windows)
}

/// The HID usage for a macOS virtual key code (`kVK_*`).
pub fn usage_from_mac_keycode(keycode: u16) -> Option<u16> {
    KEYS.iter()
        .find(|key| key.mac == Some(keycode))
        .map(|key| key.usage)
}

/// The macOS virtual key code (`kVK_*`) for a HID usage, if the Mac has the key.
pub fn mac_keycode(usage: u16) -> Option<u16> {
    KEYS.iter()
        .find(|key| key.usage == usage)
        .and_then(|key| key.mac)
}

/// Modifier keys, which macOS posts as flag changes rather than key presses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Modifier {
    Control,
    Shift,
    Option,
    Command,
    CapsLock,
}

pub fn modifier(usage: u16) -> Option<Modifier> {
    Some(match usage {
        CONTROL_LEFT | CONTROL_RIGHT => Modifier::Control,
        SHIFT_LEFT | SHIFT_RIGHT => Modifier::Shift,
        ALT_LEFT | ALT_RIGHT => Modifier::Option,
        META_LEFT | META_RIGHT => Modifier::Command,
        CAPS_LOCK => Modifier::CapsLock,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_code_appears_once() {
        let mut usages = HashSet::new();
        let mut scancodes = HashSet::new();
        let mut mac = HashSet::new();
        for key in KEYS {
            assert!(usages.insert(key.usage), "usage {:#x} repeats", key.usage);
            assert!(
                scancodes.insert(key.windows),
                "scan code {:#x} repeats",
                key.windows
            );
            if let Some(code) = key.mac {
                assert!(mac.insert(code), "mac key code {code:#x} repeats");
            }
        }
    }

    #[test]
    fn letters_digits_and_modifiers_translate() {
        let a = usage_from_windows_scancode(0x1e).unwrap();
        assert_eq!(mac_keycode(a), Some(0x00));
        let five = usage_from_windows_scancode(0x06).unwrap();
        assert_eq!(mac_keycode(five), Some(0x17));
        let win = usage_from_windows_scancode(0xe05b).unwrap();
        assert_eq!(modifier(win), Some(Modifier::Command));
        assert_eq!(mac_keycode(win), Some(0x37));
        let right_ctrl = usage_from_windows_scancode(0xe01d).unwrap();
        assert_eq!(mac_keycode(right_ctrl), Some(0x3e));
    }

    #[test]
    fn every_usage_finds_its_windows_scan_code_again() {
        for key in KEYS {
            assert_eq!(windows_scancode(key.usage), Some(key.windows));
        }
        assert_eq!(windows_scancode(0x00), None);
    }

    #[test]
    fn every_mac_key_code_finds_its_usage_again() {
        for key in KEYS {
            if let Some(code) = key.mac {
                assert_eq!(usage_from_mac_keycode(code), Some(key.usage));
            }
        }
        assert_eq!(usage_from_mac_keycode(0x37), Some(META_LEFT), "Command");
        assert_eq!(usage_from_mac_keycode(0x3a), Some(ALT_LEFT), "Option");
        // Fn has no usage.
        assert_eq!(usage_from_mac_keycode(0x3f), None);
    }

    #[test]
    fn extended_flag_separates_keys_sharing_a_scan_code() {
        // Enter and NumpadEnter share 0x1c, Pause and NumLock share 0x45.
        assert_ne!(
            usage_from_windows_scancode(0x1c),
            usage_from_windows_scancode(0xe01c)
        );
        assert_ne!(
            usage_from_windows_scancode(0x45),
            usage_from_windows_scancode(0xe045)
        );
    }
}
