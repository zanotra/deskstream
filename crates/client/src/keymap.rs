//! Windows keyboard events to HID usages.

/// Windows sets this bit on the left Ctrl press it fakes ahead of every AltGr press. The real
/// right Alt follows, so the fake press is dropped.
const ALTGR_FAKE_CTRL: u32 = 0x200;

/// The HID usage for a low-level keyboard event. `scan` and `extended` come from the event;
/// `scancode_of_vk` maps its virtual key to a scan code with the 0xE0 prefix for extended keys
/// (`MapVirtualKeyW(vk, MAPVK_VK_TO_VSC_EX)`), for the keys some keyboards send with no scan code.
pub fn usage(scan: u32, extended: bool, scancode_of_vk: impl FnOnce() -> u32) -> Option<u16> {
    if scan & ALTGR_FAKE_CTRL != 0 {
        return None;
    }
    let code = match scan & 0xff {
        0 => scancode_of_vk() as u16,
        scan if extended => 0xe000 | scan as u16,
        scan => scan as u16,
    };
    macstream_proto::keys::usage_from_windows_scancode(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use macstream_proto::keys;

    fn no_fallback() -> u32 {
        panic!("a key with a scan code needs no fallback")
    }

    #[test]
    fn scan_codes_and_extended_keys_translate() {
        assert_eq!(usage(0x1e, false, no_fallback), Some(0x04));
        assert_eq!(usage(0x1d, false, no_fallback), Some(keys::CONTROL_LEFT));
        assert_eq!(usage(0x1d, true, no_fallback), Some(keys::CONTROL_RIGHT));
        assert_eq!(usage(0x5b, true, no_fallback), Some(keys::META_LEFT));
        assert_eq!(usage(0x1c, true, no_fallback), Some(0x58), "keypad Enter");
    }

    #[test]
    fn altgr_fake_ctrl_is_dropped() {
        assert_eq!(usage(0x21d, false, no_fallback), None);
        assert_eq!(usage(0x38, true, no_fallback), Some(keys::ALT_RIGHT));
    }

    #[test]
    fn zero_scan_code_falls_back_to_the_virtual_key() {
        assert_eq!(usage(0, false, || 0xe048), Some(0x52), "ArrowUp");
        assert_eq!(usage(0, false, || 0), None);
    }
}
