//! Explorer's list of copied files (CF_HDROP): a DROPFILES header, then the paths in UTF-16,
//! each ending in a NUL, and one more NUL after the last.

use std::path::PathBuf;

/// The header's size: where the paths start, a point, and two flags.
const HEADER: usize = 20;

/// The paths a CF_HDROP holds, or none when it does not read as one.
pub fn paths(bytes: &[u8]) -> Vec<PathBuf> {
    let word = |at: usize| {
        let field = bytes.get(at..at + 4)?;
        Some(u32::from_le_bytes(field.try_into().ok()?))
    };
    let (Some(start), Some(wide)) = (word(0), word(16)) else {
        return Vec::new();
    };
    let Some(list) = bytes.get(start as usize..) else {
        return Vec::new();
    };
    if wide == 0 {
        // Only programs from before Unicode write ANSI paths, and reading them needs the code
        // page they were written in.
        return Vec::new();
    }
    let units: Vec<u16> = list
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    units
        .split(|&unit| unit == 0)
        .take_while(|path| !path.is_empty())
        .filter_map(|path| String::from_utf16(path).ok())
        .map(PathBuf::from)
        .collect()
}

/// A CF_HDROP listing `paths`.
pub fn build(paths: &[PathBuf]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(HEADER);
    bytes.extend_from_slice(&(HEADER as u32).to_le_bytes());
    // The point a drop landed at, and whether it is in the window's non-client area.
    bytes.extend_from_slice(&[0; 12]);
    bytes.extend_from_slice(&1u32.to_le_bytes());
    for path in paths {
        for unit in path.to_string_lossy().encode_utf16().chain([0]) {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
    }
    bytes.extend_from_slice(&[0, 0]);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_list_reads_back_as_written() {
        let listed = vec![
            PathBuf::from(r"C:\Users\Me\Photos"),
            PathBuf::from(r"C:\Users\Me\Résumé.pdf"),
        ];
        assert_eq!(paths(&build(&listed)), listed);
        assert!(paths(&build(&[])).is_empty());
    }

    #[test]
    fn what_does_not_read_as_a_list_lists_nothing() {
        assert!(paths(&[]).is_empty());
        assert!(paths(&[0; 19]).is_empty());
        let mut past_the_end = build(&[PathBuf::from("a")]);
        past_the_end[0] = 200;
        assert!(paths(&past_the_end).is_empty());
        let mut ansi = build(&[PathBuf::from("a")]);
        ansi[16] = 0;
        assert!(paths(&ansi).is_empty());
    }
}
