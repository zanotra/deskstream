//! What the session window says about the shared clipboard: a line in the stats overlay, and a
//! brief notice when sharing starts or stops, a copy is too large to share, or files go to the
//! device. They name the device, never a platform.

use deskstream_net::{FilesOutcome, ShareStatus};
use deskstream_proto::share::DeliveryRefusal;

/// The stats overlay's line for the clipboard shared with `host`, the device's name.
pub fn line(status: &ShareStatus, host: &str) -> String {
    let here = crate::this_computer();
    if status.shared().clipboard {
        "Clipboard shared".to_owned()
    } else if status.unavailable {
        format!("Clipboard unavailable on {here}")
    } else if !status.mine.clipboard {
        format!("Clipboard off on {here}")
    } else {
        format!("Clipboard off on {host}")
    }
}

/// The modifier chord for client shortcuts on this OS.
fn chord() -> &'static str {
    if cfg!(target_os = "macos") {
        "Control+Option+Shift"
    } else {
        "Ctrl+Alt+Shift"
    }
}

/// The file manager people copy files in on this OS.
fn file_manager() -> &'static str {
    if cfg!(target_os = "macos") {
        "Finder"
    } else {
        "Explorer"
    }
}

/// What to tell the user when the status changes from `before` to `now`, if anything; `host` is
/// the device's name.
pub fn notice(before: &ShareStatus, now: &ShareStatus, host: &str) -> Option<String> {
    if now.files_sent > before.files_sent {
        return now.last_sent.map(|outcome| ended(outcome, host));
    }
    let chord = chord();
    if let Some(sending) = now.sending
        && before.sending.map(|before| before.percent()) != Some(sending.percent())
    {
        return Some(match sending.files {
            // Still listing them.
            0 => format!("Sending files to {host} ({chord}+X cancels)"),
            files => format!(
                "Sending {} to {host}: {}% ({chord}+X cancels)",
                count(files),
                sending.percent()
            ),
        });
    }
    if now.too_large > before.too_large {
        return Some(format!("That copy is too large to share with {host}"));
    }
    let (was, is) = (before.shared().clipboard, now.shared().clipboard);
    if was == is && before.mine == now.mine {
        return None;
    }
    let here = crate::this_computer();
    Some(if is {
        format!("Clipboard shared with {host}")
    } else if now.unavailable {
        format!("The clipboard could not be shared on {here}")
    } else if !now.mine.clipboard {
        format!("Clipboard not shared ({chord}+C shares it)")
    } else {
        format!("{host} stopped sharing its clipboard")
    })
}

fn count(files: u32) -> String {
    match files {
        1 => "1 file".to_owned(),
        files => format!("{files} files"),
    }
}

/// What to say when sending files to `host` ended.
fn ended(outcome: FilesOutcome, host: &str) -> String {
    match outcome {
        FilesOutcome::Delivered {
            files,
            pasteable,
            left_out,
        } => {
            let mut notice = format!("{} in Downloads/deskstream on {host}", count(files));
            if pasteable {
                notice.push_str(", ready to paste");
            }
            if left_out > 0 {
                notice.push_str(&format!("; {left_out} could not be read here"));
            }
            notice
        }
        FilesOutcome::Refused(DeliveryRefusal::TooLarge) => {
            format!("Those files are more than {host} takes at once")
        }
        FilesOutcome::Refused(DeliveryRefusal::NoSpace) => {
            format!("{host} has no room for those files")
        }
        FilesOutcome::Refused(DeliveryRefusal::NotTaken) => {
            format!("{host} does not take files now")
        }
        FilesOutcome::Refused(DeliveryRefusal::Failed) | FilesOutcome::Failed => {
            format!("Not all the files reached {host}")
        }
        FilesOutcome::Cancelled => "Sending files cancelled".to_owned(),
        FilesOutcome::NotShared => {
            format!(
                "Files go only while the clipboard is shared ({}+C)",
                chord()
            )
        }
        FilesOutcome::Busy => format!("Files are already on the way ({}+X cancels)", chord()),
        FilesOutcome::NoFiles => format!("No files to send: copy some in {} first", file_manager()),
        FilesOutcome::Unreadable => {
            format!(
                "Those files could not be read on {}",
                crate::this_computer()
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use deskstream_proto::share::Sharing;

    use super::*;

    const ON: Sharing = Sharing { clipboard: true };
    const HOST: &str = "Mac Studio";

    fn status(mine: Sharing, theirs: Sharing) -> ShareStatus {
        ShareStatus {
            mine,
            theirs,
            ..ShareStatus::default()
        }
    }

    #[test]
    fn the_line_says_which_side_turned_sharing_off() {
        assert_eq!(line(&status(ON, ON), HOST), "Clipboard shared");
        assert_eq!(
            line(&status(Sharing::NONE, ON), HOST),
            format!("Clipboard off on {}", crate::this_computer())
        );
        assert_eq!(
            line(&status(ON, Sharing::NONE), HOST),
            "Clipboard off on Mac Studio"
        );
        let broken = ShareStatus {
            unavailable: true,
            ..status(ON, ON)
        };
        assert_eq!(
            line(&broken, HOST),
            format!("Clipboard unavailable on {}", crate::this_computer())
        );
    }

    #[test]
    fn notices_come_with_changes_only() {
        let shared = status(ON, ON);
        assert_eq!(notice(&shared, &shared, HOST), None);
        assert_eq!(
            notice(&shared, &status(Sharing::NONE, ON), HOST).as_deref(),
            Some(format!("Clipboard not shared ({}+C shares it)", chord()).as_str())
        );
        assert_eq!(
            notice(&shared, &status(ON, Sharing::NONE), HOST).as_deref(),
            Some("Mac Studio stopped sharing its clipboard")
        );
        assert_eq!(
            notice(&status(Sharing::NONE, ON), &shared, HOST).as_deref(),
            Some("Clipboard shared with Mac Studio")
        );
        // Counting copies is no news.
        let busier = ShareStatus { sent: 3, ..shared };
        assert_eq!(notice(&shared, &busier, HOST), None);
        let refused = ShareStatus {
            too_large: 1,
            ..shared
        };
        assert!(
            notice(&shared, &refused, HOST).as_deref()
                == Some("That copy is too large to share with Mac Studio")
        );
    }

    #[test]
    fn files_say_how_far_they_got_and_how_they_ended() {
        let shared = status(ON, ON);
        let listing = ShareStatus {
            sending: Some(deskstream_net::Progress::default()),
            ..shared
        };
        assert!(
            notice(&shared, &listing, HOST)
                .unwrap()
                .starts_with("Sending files")
        );
        let half = ShareStatus {
            sending: Some(deskstream_net::Progress {
                files: 3,
                bytes: 200,
                done: 100,
            }),
            ..shared
        };
        assert_eq!(
            notice(&listing, &half, HOST).as_deref(),
            Some(format!("Sending 3 files to Mac Studio: 50% ({}+X cancels)", chord()).as_str())
        );
        // Bytes within the same percent are no news.
        let a_little_more = ShareStatus {
            sending: half.sending.map(|sending| deskstream_net::Progress {
                done: 101,
                ..sending
            }),
            ..shared
        };
        assert_eq!(notice(&half, &a_little_more, HOST), None);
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
            notice(&half, &delivered, HOST).as_deref(),
            Some("1 file in Downloads/deskstream on Mac Studio, ready to paste")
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
            notice(&delivered, &partly, HOST).as_deref(),
            Some("3 files in Downloads/deskstream on Mac Studio; 1 could not be read here")
        );
        let refused = ShareStatus {
            files_sent: 3,
            last_sent: Some(FilesOutcome::Refused(DeliveryRefusal::NoSpace)),
            ..delivered
        };
        assert!(notice(&partly, &refused, HOST).unwrap().contains("no room"));
        let no_files = ShareStatus {
            files_sent: 4,
            last_sent: Some(FilesOutcome::NoFiles),
            ..refused
        };
        assert_eq!(
            notice(&refused, &no_files, HOST).as_deref(),
            Some(format!("No files to send: copy some in {} first", file_manager()).as_str())
        );
        let unreadable = ShareStatus {
            files_sent: 5,
            last_sent: Some(FilesOutcome::Unreadable),
            ..no_files
        };
        assert_eq!(
            notice(&no_files, &unreadable, HOST).as_deref(),
            Some(
                format!(
                    "Those files could not be read on {}",
                    crate::this_computer()
                )
                .as_str()
            )
        );
    }
}
