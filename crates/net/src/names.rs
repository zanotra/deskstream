//! Names a peer chooses for itself, and the reasons it gives, reach terminals, menus and stored
//! files, so they are cleaned where they arrive: no control characters (terminal escapes among them), no bidirectional
//! overrides that could make one name read as another, and a bounded length. Names of files it
//! sends are made ones any system can create in the folder they go to.

use deskstream_proto::control::{Display, MAX_DISPLAYS};

/// Longest name kept, in characters.
pub const MAX_NAME_CHARS: usize = 64;

/// Longest reason kept, in characters.
pub const MAX_REASON_CHARS: usize = 240;

const UNNAMED: &str = "Unnamed";

/// The marks that reorder text, which make one name read as another (`invoice\u{202e}fdp.app`).
fn is_bidi_control(c: char) -> bool {
    matches!(c, '\u{61c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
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

/// `name`, one name from a path the other side listed, as any receiving system can create it
/// and as it reads: what Windows refuses or treats as a device, which is also what would make a
/// Windows path leave its folder (`C:`, `\`), control characters, which no folder shows, and the
/// marks that reorder text, which make a name read as another (`invoice\u{202e}fdp.app`). The
/// same rules on every system, so a name lands the same wherever it goes.
pub fn file_name(name: &str) -> String {
    let mut fixed: String = name
        .chars()
        .map(|c| {
            let windows = matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*');
            if c.is_control() || windows || is_bidi_control(c) {
                '_'
            } else {
                c
            }
        })
        .collect();
    // Windows drops a trailing dot or space, which could make two names one.
    if fixed.ends_with(['.', ' ']) {
        fixed.push('_');
    }
    // Device names stay devices whatever extension follows them, and with spaces before it.
    let stem = fixed
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    if is_device(stem) {
        fixed.insert(0, '_');
    }
    fixed
}

fn is_device(stem: &str) -> bool {
    let upper = stem.to_uppercase();
    if matches!(
        upper.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    // COM1 to COM9 and LPT1 to LPT9, with the superscript digits Windows counts too.
    let mut chars = upper.chars();
    let prefix: String = chars.by_ref().take(3).collect();
    let digit = chars.next();
    (prefix == "COM" || prefix == "LPT")
        && chars.next().is_none()
        && digit.is_some_and(|digit| matches!(digit, '1'..='9' | '¹' | '²' | '³'))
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

    #[test]
    fn names_any_system_refuses_or_misreads_become_ones_it_takes() {
        let fixed = |names: &[&str]| names.iter().map(|name| file_name(name)).collect::<Vec<_>>();
        assert_eq!(fixed(&["Photos", "a.jpg"]), ["Photos", "a.jpg"]);
        assert_eq!(fixed(&["10:30 notes?.txt"]), ["10_30 notes_.txt"]);
        assert_eq!(
            fixed(&["tab\there", "a\nb\u{7f}c.txt"]),
            ["tab_here", "a_b_c.txt"]
        );
        assert_eq!(fixed(&["invoice\u{202e}fdp.app"]), ["invoice_fdp.app"]);
        assert_eq!(fixed(&["draft.", "end "]), ["draft._", "end _"]);
        assert_eq!(
            fixed(&["con", "Aux.txt", "lpt1.log"]),
            ["_con", "_Aux.txt", "_lpt1.log"]
        );
        assert_eq!(
            fixed(&["CON .txt", "conin$", "com².log", "NUL. "]),
            ["_CON .txt", "_conin$", "_com².log", "_NUL. _"]
        );
        assert_eq!(
            fixed(&["COM0", "console", "Grüße", "Résumé.pdf"]),
            ["COM0", "console", "Grüße", "Résumé.pdf"]
        );
    }

    /// On Windows a name with a drive or a root replaces the folder it is joined to.
    #[test]
    fn a_name_stays_one_name_in_its_folder() {
        let folder = std::path::Path::new("received");
        for name in [
            r"C:x",
            r"C:\x",
            r"\\server\share",
            r"\x",
            "x:stream",
            "a/b",
            r"..\x",
        ] {
            let fixed = file_name(name);
            assert!(
                !fixed.contains([':', '\\', '/']),
                "{name:?} became {fixed:?}"
            );
            let joined = folder.join(&fixed);
            let components: Vec<_> = joined.components().collect();
            assert_eq!(
                components,
                [
                    std::path::Component::Normal("received".as_ref()),
                    std::path::Component::Normal(fixed.as_ref())
                ],
                "{name:?}"
            );
        }
    }
}
