//! Names a peer chooses for itself, and the reasons it gives, reach terminals, menus and stored
//! files, so they are cleaned where they arrive: no control characters (terminal escapes among them), no bidirectional
//! overrides that could make one name read as another, and a bounded length.

use macstream_proto::control::{Display, MAX_DISPLAYS};

/// Longest name kept, in characters.
pub const MAX_NAME_CHARS: usize = 64;

/// Longest reason kept, in characters.
pub const MAX_REASON_CHARS: usize = 240;

const UNNAMED: &str = "Unnamed";

fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// The name as this side shows and stores it.
pub fn clean_name(raw: &str) -> String {
    clean(raw, MAX_NAME_CHARS).unwrap_or_else(|| UNNAMED.to_owned())
}

/// A reason the peer gave for refusing something, as this side shows and logs it.
pub fn clean_reason(raw: &str) -> String {
    clean(raw, MAX_REASON_CHARS).unwrap_or_else(|| "no reason given".to_owned())
}

/// The text on one line with runs of spaces and removed characters as single spaces, at most
/// `max` characters long; None when nothing is left.
fn clean(raw: &str, max: usize) -> Option<String> {
    let mut text = String::new();
    let mut gap = false;
    for c in raw.chars() {
        if c.is_control() || c.is_whitespace() || is_bidi_control(c) {
            gap = !text.is_empty();
            continue;
        }
        if gap {
            text.push(' ');
            gap = false;
        }
        text.push(c);
    }
    let text: String = text.chars().take(max).collect();
    let text = text.trim_end();
    (!text.is_empty()).then(|| text.to_owned())
}

/// A host's display list as this side shows it: names cleaned, and no more than a host may list.
pub fn clean_displays(mut displays: Vec<Display>) -> Vec<Display> {
    displays.truncate(MAX_DISPLAYS);
    for display in &mut displays {
        display.name = clean_name(&display.name);
    }
    displays
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_names_pass_through() {
        assert_eq!(clean_name("Studio Mac"), "Studio Mac");
        assert_eq!(clean_name("Sébastien’s PC"), "Sébastien’s PC");
    }

    #[test]
    fn escapes_and_bidi_overrides_are_removed() {
        assert_eq!(
            clean_name("evil\u{1b}[2J\u{1b}]0;title\u{7}"),
            "evil [2J ]0;title"
        );
        assert_eq!(clean_name("abc\u{202e}fdp.exe"), "abc fdp.exe");
        assert_eq!(clean_name("a\u{9b}31mb"), "a 31mb");
    }

    #[test]
    fn whitespace_collapses_and_length_is_bounded() {
        assert_eq!(clean_name("  two\n\tlines  "), "two lines");
        assert_eq!(clean_name(&"x".repeat(500)).chars().count(), MAX_NAME_CHARS);
        assert_eq!(clean_name("\u{1b}\n "), UNNAMED);
    }

    #[test]
    fn reasons_are_cleaned_like_names_with_more_room() {
        assert_eq!(
            clean_reason("no\u{1b}[2J such\ndisplay"),
            "no [2J such display"
        );
        assert_eq!(
            clean_reason(&"x".repeat(500)).chars().count(),
            MAX_REASON_CHARS
        );
        assert_eq!(clean_reason("\u{202e} "), "no reason given");
    }
}
