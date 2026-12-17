//! Names a Mac allows that Windows does not, made ones Explorer can create.

/// The relative Windows path for `names`: each made a valid Windows name, joined by `\`.
pub fn windows_path(names: &[&str]) -> String {
    names
        .iter()
        .map(|name| windows_name(name))
        .collect::<Vec<_>>()
        .join("\\")
}

fn windows_name(name: &str) -> String {
    let mut fixed: String = name
        .chars()
        .map(|c| {
            if c < ' ' || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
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
    fn names_windows_refuses_become_ones_it_takes() {
        assert_eq!(windows_path(&["Photos", "a.jpg"]), "Photos\\a.jpg");
        assert_eq!(windows_path(&["10:30 notes?.txt"]), "10_30 notes_.txt");
        assert_eq!(windows_path(&["tab\there"]), "tab_here");
        assert_eq!(windows_path(&["draft.", "end "]), "draft._\\end _");
        assert_eq!(
            windows_path(&["con", "Aux.txt", "lpt1.log"]),
            "_con\\_Aux.txt\\_lpt1.log"
        );
        assert_eq!(
            windows_path(&["CON .txt", "conin$", "com².log", "NUL. "]),
            "_CON .txt\\_conin$\\_com².log\\_NUL. _"
        );
        assert_eq!(
            windows_path(&["COM0", "console", "Grüße"]),
            "COM0\\console\\Grüße"
        );
    }
}
