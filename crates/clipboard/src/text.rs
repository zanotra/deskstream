//! Plain text between the wire, where lines end in `\n` as on the Mac, and Windows, where they
//! end in `\r\n`.

/// Text from Windows for the wire.
pub fn from_crlf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// Text from the wire for Windows. Line ends already `\r\n` stay as they are.
pub fn to_crlf(text: &str) -> String {
    from_crlf(text).replace('\n', "\r\n")
}

/// Bytes a platform handed over up to the first NUL, which ends C strings and the clipboard
/// data that holds them.
pub fn until_nul(bytes: &[u8]) -> &[u8] {
    bytes
        .iter()
        .position(|&byte| byte == 0)
        .map_or(bytes, |end| &bytes[..end])
}

/// UTF-16 units up to the first NUL.
pub fn until_nul_wide(units: &[u16]) -> &[u16] {
    units
        .iter()
        .position(|&unit| unit == 0)
        .map_or(units, |end| &units[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_ends_convert_both_ways_without_doubling() {
        assert_eq!(from_crlf("a\r\nb\r\n"), "a\nb\n");
        assert_eq!(to_crlf("a\nb"), "a\r\nb");
        assert_eq!(to_crlf("a\r\nb\n"), "a\r\nb\r\n");
        assert_eq!(
            from_crlf(&to_crlf("one\ntwo\n\nthree")),
            "one\ntwo\n\nthree"
        );
    }

    #[test]
    fn data_ends_at_its_nul() {
        assert_eq!(until_nul(b"{\\rtf1}\0\0"), b"{\\rtf1}");
        assert_eq!(until_nul(b"no nul"), b"no nul");
        assert_eq!(until_nul_wide(&[104, 105, 0, 33]), [104, 105]);
    }
}
