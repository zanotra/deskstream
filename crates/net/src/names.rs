//! Names a peer chooses for itself reach terminals, menus and stored files, so they are cleaned
//! where they arrive: no control characters (terminal escapes among them), no bidirectional
//! overrides that could make one name read as another, and a bounded length.

/// Longest name kept, in characters.
pub const MAX_NAME_CHARS: usize = 64;

const UNNAMED: &str = "Unnamed";

fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// The name as this side shows and stores it.
pub fn clean_name(raw: &str) -> String {
    let mut name = String::new();
    let mut gap = false;
    for c in raw.chars() {
        if c.is_control() || c.is_whitespace() || is_bidi_control(c) {
            gap = !name.is_empty();
            continue;
        }
        if gap {
            name.push(' ');
            gap = false;
        }
        name.push(c);
    }
    let name: String = name.chars().take(MAX_NAME_CHARS).collect();
    let name = name.trim_end();
    if name.is_empty() {
        UNNAMED.to_owned()
    } else {
        name.to_owned()
    }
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
}
