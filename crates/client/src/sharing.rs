//! What the session window says about the shared clipboard: a line in the stats overlay, and a
//! brief notice when sharing starts or stops, a copy is too large to share, or files go to the
//! Mac.

use macstream_net::{FilesOutcome, ShareStatus};
use macstream_proto::share::DeliveryRefusal;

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
    if now.files_sent > before.files_sent {
        return now.last_sent.map(ended);
    }
    if let Some(sending) = now.sending
        && before.sending.map(|before| before.percent()) != Some(sending.percent())
    {
        return Some(match sending.files {
            // Still listing them.
            0 => "Sending files to the Mac (Ctrl+Alt+Shift+X cancels)".to_owned(),
            files => format!(
                "Sending {} to the Mac: {}% (Ctrl+Alt+Shift+X cancels)",
                count(files),
                sending.percent()
            ),
        });
    }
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

fn count(files: u32) -> String {
    match files {
        1 => "1 file".to_owned(),
        files => format!("{files} files"),
    }
}

/// What to say when sending files ended.
fn ended(outcome: FilesOutcome) -> String {
    match outcome {
        FilesOutcome::Delivered {
            files,
            pasteable,
            left_out,
        } => {
            let mut notice = format!("{} in Downloads/macstream on the Mac", count(files));
            if pasteable {
                notice.push_str(", ready to paste");
            }
            if left_out > 0 {
                notice.push_str(&format!("; {left_out} could not be read here"));
            }
            notice
        }
        FilesOutcome::Refused(DeliveryRefusal::TooLarge) => {
            "Those files are more than the Mac takes at once".to_owned()
        }
        FilesOutcome::Refused(DeliveryRefusal::NoSpace) => {
            "The Mac has no room for those files".to_owned()
        }
        FilesOutcome::Refused(DeliveryRefusal::NotTaken) => {
            "The Mac does not take files now".to_owned()
        }
        FilesOutcome::Refused(DeliveryRefusal::Failed) | FilesOutcome::Failed => {
            "Not all the files reached the Mac".to_owned()
        }
        FilesOutcome::Cancelled => "Sending files cancelled".to_owned(),
        FilesOutcome::NotShared => {
            "Files go only while the clipboard is shared (Ctrl+Alt+Shift+C)".to_owned()
        }
        FilesOutcome::Busy => "Files are already on the way (Ctrl+Alt+Shift+X cancels)".to_owned(),
        FilesOutcome::NoFiles => "No files to send: copy some in Explorer first".to_owned(),
        FilesOutcome::Unreadable => "Those files could not be read on this PC".to_owned(),
    }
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

    #[test]
    fn files_say_how_far_they_got_and_how_they_ended() {
        let shared = status(ON, ON);
        let listing = ShareStatus {
            sending: Some(macstream_net::Progress::default()),
            ..shared
        };
        assert!(
            notice(&shared, &listing)
                .unwrap()
                .starts_with("Sending files")
        );
        let half = ShareStatus {
            sending: Some(macstream_net::Progress {
                files: 3,
                bytes: 200,
                done: 100,
            }),
            ..shared
        };
        assert_eq!(
            notice(&listing, &half).as_deref(),
            Some("Sending 3 files to the Mac: 50% (Ctrl+Alt+Shift+X cancels)")
        );
        // Bytes within the same percent are no news.
        let a_little_more = ShareStatus {
            sending: half.sending.map(|sending| macstream_net::Progress {
                done: 101,
                ..sending
            }),
            ..shared
        };
        assert_eq!(notice(&half, &a_little_more), None);
        let delivered = ShareStatus {
            files_sent: 1,
            last_sent: Some(FilesOutcome::Delivered {
                files: 1,
                pasteable: true,
                left_out: 0,
            }),
            ..shared
        };
        assert_eq!(
            notice(&half, &delivered).as_deref(),
            Some("1 file in Downloads/macstream on the Mac, ready to paste")
        );
        let partly = ShareStatus {
            files_sent: 2,
            last_sent: Some(FilesOutcome::Delivered {
                files: 3,
                pasteable: false,
                left_out: 1,
            }),
            ..shared
        };
        assert_eq!(
            notice(&delivered, &partly).as_deref(),
            Some("3 files in Downloads/macstream on the Mac; 1 could not be read here")
        );
        let refused = ShareStatus {
            files_sent: 3,
            last_sent: Some(FilesOutcome::Refused(DeliveryRefusal::NoSpace)),
            ..delivered
        };
        assert!(notice(&partly, &refused).unwrap().contains("no room"));
    }
}
