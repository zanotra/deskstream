//! What the session window says about the shared clipboard: a line in the stats overlay, and a
//! brief notice when sharing starts or stops or a copy is too large to share.

use macstream_net::ShareStatus;

/// The stats overlay's line for the clipboard.
pub fn line(status: &ShareStatus) -> &'static str {
    if status.shared().clipboard {
        "clipboard shared"
    } else if status.unavailable {
        "clipboard unavailable on this PC"
    } else if !status.mine.clipboard {
        "clipboard off on this PC"
    } else {
        "clipboard off on the Mac"
    }
}

/// What to tell the user when the status changes from `before` to `now`, if anything.
pub fn notice(before: &ShareStatus, now: &ShareStatus) -> Option<String> {
    if now.too_large > before.too_large {
        return Some("That copy is too large to share with the Mac".to_owned());
    }
    let (was, is) = (before.shared().clipboard, now.shared().clipboard);
    if was == is && before.mine == now.mine {
        return None;
    }
    Some(if is {
        "Clipboard shared with the Mac".to_owned()
    } else if now.unavailable {
        "The clipboard could not be shared on this PC".to_owned()
    } else if !now.mine.clipboard {
        "Clipboard not shared (Ctrl+Alt+Shift+C shares it)".to_owned()
    } else {
        "The Mac stopped sharing its clipboard".to_owned()
    })
}

#[cfg(test)]
mod tests {
    use macstream_proto::share::Sharing;

    use super::*;

    const ON: Sharing = Sharing { clipboard: true };

    fn status(mine: Sharing, theirs: Sharing) -> ShareStatus {
        ShareStatus {
            mine,
            theirs,
            ..ShareStatus::default()
        }
    }

    #[test]
    fn the_line_says_which_side_turned_sharing_off() {
        assert_eq!(line(&status(ON, ON)), "clipboard shared");
        assert_eq!(line(&status(Sharing::NONE, ON)), "clipboard off on this PC");
        assert_eq!(line(&status(ON, Sharing::NONE)), "clipboard off on the Mac");
        let broken = ShareStatus {
            unavailable: true,
            ..status(ON, ON)
        };
        assert_eq!(line(&broken), "clipboard unavailable on this PC");
    }

    #[test]
    fn notices_come_with_changes_only() {
        let shared = status(ON, ON);
        assert_eq!(notice(&shared, &shared), None);
        assert_eq!(
            notice(&shared, &status(Sharing::NONE, ON)).as_deref(),
            Some("Clipboard not shared (Ctrl+Alt+Shift+C shares it)")
        );
        assert_eq!(
            notice(&shared, &status(ON, Sharing::NONE)).as_deref(),
            Some("The Mac stopped sharing its clipboard")
        );
        assert_eq!(
            notice(&status(Sharing::NONE, ON), &shared).as_deref(),
            Some("Clipboard shared with the Mac")
        );
        // Counting copies is no news.
        let busier = ShareStatus { sent: 3, ..shared };
        assert_eq!(notice(&shared, &busier), None);
        let refused = ShareStatus {
            too_large: 1,
            ..shared
        };
        assert!(notice(&shared, &refused).unwrap().contains("too large"));
    }
}
