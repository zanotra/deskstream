//! Keyboard events to HID usages, and the usage each key sends to a host of another OS.

use deskstream_proto::control::Os;
use deskstream_proto::keys::{
    ALT_LEFT, ALT_RIGHT, CAPS_LOCK, CONTROL_LEFT, CONTROL_RIGHT, META_LEFT, META_RIGHT, SHIFT_LEFT,
    SHIFT_RIGHT,
};

/// Windows sets this bit on the left Ctrl press it fakes ahead of every AltGr press. The real
/// right Alt follows, so the fake press is dropped.
const ALTGR_FAKE_CTRL: u32 = 0x200;

/// The HID usage for a low-level Windows keyboard event. `scan` and `extended` come from the
/// event; `scancode_of_vk` maps its virtual key to a scan code with the 0xE0 prefix for extended
/// keys (`MapVirtualKeyW(vk, MAPVK_VK_TO_VSC_EX)`), for the keys some keyboards send with no scan
/// code.
pub fn from_windows(
    scan: u32,
    extended: bool,
    scancode_of_vk: impl FnOnce() -> u32,
) -> Option<u16> {
    if scan & ALTGR_FAKE_CTRL != 0 {
        return None;
    }
    let code = match scan & 0xff {
        0 => scancode_of_vk() as u16,
        scan if extended => 0xe000 | scan as u16,
        scan => scan as u16,
    };
    deskstream_proto::keys::usage_from_windows_scancode(code)
}

/// A modifier key's change, from a macOS `flagsChanged` event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlagChange {
    /// The key went down or up.
    Key { usage: u16, down: bool },
    /// Caps Lock toggled. macOS reports a toggle, not the key's press and release.
    CapsLock,
}

/// Which modifier key changed and whether it is now down, from the event's virtual key code and
/// its modifier flags. Each side of each modifier has a device bit of its own in the flags'
/// low 16 bits (`NX_DEVICE*KEYMASK`), so holding the other side does not hide a release.
/// Synthetic events carry no device bits; then the side-blind flag decides.
pub fn from_mac_flags(keycode: u16, flags: u64) -> Option<FlagChange> {
    const SHIFT: u64 = 1 << 17;
    const CONTROL: u64 = 1 << 18;
    const OPTION: u64 = 1 << 19;
    const COMMAND: u64 = 1 << 20;
    let usage = deskstream_proto::keys::usage_from_mac_keycode(keycode)?;
    let (device, side_blind) = match usage {
        CAPS_LOCK => return Some(FlagChange::CapsLock),
        CONTROL_LEFT => (0x0001, CONTROL),
        SHIFT_LEFT => (0x0002, SHIFT),
        SHIFT_RIGHT => (0x0004, SHIFT),
        META_LEFT => (0x0008, COMMAND),
        META_RIGHT => (0x0010, COMMAND),
        ALT_LEFT => (0x0020, OPTION),
        ALT_RIGHT => (0x0040, OPTION),
        CONTROL_RIGHT => (0x2000, CONTROL),
        _ => return None,
    };
    let device_bits = 0x0001 | 0x0002 | 0x0004 | 0x0008 | 0x0010 | 0x0020 | 0x0040 | 0x2000;
    let down = if flags & device_bits != 0 {
        flags & device != 0
    } else {
        flags & side_blind != 0
    };
    Some(FlagChange::Key { usage, down })
}

/// Whether Command and Control trade places between a `client` keyboard and a `host`: when the
/// setting asks and the two run different systems, as each puts the other's copy and paste key
/// where it expects its own. Between two Macs or two PCs keys always travel as they are.
pub fn swaps(setting: bool, client: Os, host: Os) -> bool {
    setting && client != host
}

/// The usage a key sends to the host: the key itself, or with `swap` Ctrl for Command (the
/// Windows key) and the other way round, each on its own side. Option is Alt either way.
pub fn for_host(usage: u16, swap: bool) -> u16 {
    if !swap {
        return usage;
    }
    match usage {
        META_LEFT => CONTROL_LEFT,
        META_RIGHT => CONTROL_RIGHT,
        CONTROL_LEFT => META_LEFT,
        CONTROL_RIGHT => META_RIGHT,
        _ => usage,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use deskstream_proto::keys;

    fn no_fallback() -> u32 {
        panic!("a key with a scan code needs no fallback")
    }

    #[test]
    fn scan_codes_and_extended_keys_translate() {
        assert_eq!(from_windows(0x1e, false, no_fallback), Some(0x04));
        assert_eq!(
            from_windows(0x1d, false, no_fallback),
            Some(keys::CONTROL_LEFT)
        );
        assert_eq!(
            from_windows(0x1d, true, no_fallback),
            Some(keys::CONTROL_RIGHT)
        );
        assert_eq!(from_windows(0x5b, true, no_fallback), Some(keys::META_LEFT));
        assert_eq!(
            from_windows(0x1c, true, no_fallback),
            Some(0x58),
            "keypad Enter"
        );
    }

    #[test]
    fn altgr_fake_ctrl_is_dropped() {
        assert_eq!(from_windows(0x21d, false, no_fallback), None);
        assert_eq!(from_windows(0x38, true, no_fallback), Some(keys::ALT_RIGHT));
    }

    #[test]
    fn zero_scan_code_falls_back_to_the_virtual_key() {
        assert_eq!(from_windows(0, false, || 0xe048), Some(0x52), "ArrowUp");
        assert_eq!(from_windows(0, false, || 0), None);
    }

    const LEFT_COMMAND: u16 = 0x37;
    const RIGHT_COMMAND: u16 = 0x36;
    const COMMAND_FLAG: u64 = 1 << 20;

    #[test]
    fn each_side_of_a_modifier_reads_its_own_device_bit() {
        // Left Command down: its device bit and the side-blind flag.
        assert_eq!(
            from_mac_flags(LEFT_COMMAND, COMMAND_FLAG | 0x0008),
            Some(FlagChange::Key {
                usage: META_LEFT,
                down: true
            })
        );
        // Right Command down while left is held.
        assert_eq!(
            from_mac_flags(RIGHT_COMMAND, COMMAND_FLAG | 0x0008 | 0x0010),
            Some(FlagChange::Key {
                usage: META_RIGHT,
                down: true
            })
        );
        // Left Command up while right is still held: the side-blind flag stays set.
        assert_eq!(
            from_mac_flags(LEFT_COMMAND, COMMAND_FLAG | 0x0010),
            Some(FlagChange::Key {
                usage: META_LEFT,
                down: false
            })
        );
        // Right Control has its device bit apart from the others.
        assert_eq!(
            from_mac_flags(0x3e, (1 << 18) | 0x2000),
            Some(FlagChange::Key {
                usage: CONTROL_RIGHT,
                down: true
            })
        );
    }

    #[test]
    fn synthetic_events_without_device_bits_use_the_side_blind_flag() {
        assert_eq!(
            from_mac_flags(LEFT_COMMAND, COMMAND_FLAG),
            Some(FlagChange::Key {
                usage: META_LEFT,
                down: true
            })
        );
        assert_eq!(
            from_mac_flags(LEFT_COMMAND, 0),
            Some(FlagChange::Key {
                usage: META_LEFT,
                down: false
            })
        );
    }

    #[test]
    fn caps_lock_toggles_and_fn_is_nothing() {
        assert_eq!(from_mac_flags(0x39, 1 << 16), Some(FlagChange::CapsLock));
        assert_eq!(from_mac_flags(0x3f, 1 << 23), None, "Fn");
        assert_eq!(from_mac_flags(0x00, 0), None, "A is no modifier");
    }

    #[test]
    fn command_and_control_swap_only_when_asked_between_a_mac_and_a_pc() {
        assert!(swaps(true, Os::Windows, Os::MacOs));
        assert!(swaps(true, Os::MacOs, Os::Windows));
        assert!(!swaps(true, Os::Windows, Os::Windows));
        assert!(!swaps(true, Os::MacOs, Os::MacOs));
        assert!(!swaps(false, Os::Windows, Os::MacOs));
        assert!(!swaps(false, Os::MacOs, Os::Windows));
        for (from, to) in [
            (META_LEFT, CONTROL_LEFT),
            (META_RIGHT, CONTROL_RIGHT),
            (CONTROL_LEFT, META_LEFT),
            (CONTROL_RIGHT, META_RIGHT),
            (ALT_LEFT, ALT_LEFT),
            (SHIFT_LEFT, SHIFT_LEFT),
            (0x04, 0x04),
        ] {
            assert_eq!(for_host(from, true), to);
            assert_eq!(for_host(from, false), from);
        }
    }
}
