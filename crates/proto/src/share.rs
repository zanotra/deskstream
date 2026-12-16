//! Sharing between the two machines: the clipboard, sent on transfer streams. A transfer stream
//! is a bidirectional QUIC stream either side opens once a session runs; its first message is a
//! [`TransferOpening`], which says what follows.

use serde::{Deserialize, Serialize};

/// The most bytes one encoded [`ClipboardItem`] may take. Larger items are not shared, and the
/// receiving side keeps its own clipboard.
pub const MAX_CLIPBOARD_BYTES: usize = 64 << 20;

/// Transfer streams one side may have open towards the other at once.
pub const MAX_TRANSFERS: u32 = 4;

/// What one side lets a session share. Each side states its own and both apply the two
/// together, so either can turn sharing off on its own, at the start or mid-session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sharing {
    /// Copying on one machine fills the other's clipboard.
    pub clipboard: bool,
}

impl Sharing {
    pub const NONE: Self = Self { clipboard: false };

    /// What a session shares when one side allows `self` and the other `other`.
    pub fn with(self, other: Self) -> Self {
        Self {
            clipboard: self.clipboard && other.clipboard,
        }
    }
}

/// The first message on a transfer stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferOpening {
    /// `len` bytes follow: a [`ClipboardItem`] in postcard. `seq` grows with each item one side
    /// sends, so the receiver keeps only the newest when two overlap.
    Clipboard { seq: u64, len: u32 },
}

/// Why a transfer stream was reset or stopped, as its QUIC application error code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum TransferCode {
    /// The sender has something newer, or the session stopped sharing.
    Cancelled = 1,
    /// The receiver does not take it: sharing is off on its side, or it is too large.
    Refused = 2,
}

/// One copy on a machine's clipboard, in each representation it had that both sides know. A
/// paste picks the richest its target takes, as it would locally.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ClipboardItem {
    /// Plain text, with lines ending in `\n`.
    pub text: Option<String>,
    /// An HTML document, as the Mac's `public.html` holds it.
    pub html: Option<String>,
    /// Rich Text Format.
    pub rtf: Option<Vec<u8>>,
    /// An image, as PNG.
    pub png: Option<Vec<u8>>,
}

impl ClipboardItem {
    pub fn is_empty(&self) -> bool {
        self.text.is_none() && self.html.is_none() && self.rtf.is_none() && self.png.is_none()
    }

    /// The representations present, for logs, which never carry contents.
    pub fn kinds(&self) -> String {
        let kinds: Vec<&str> = [
            self.text.as_ref().map(|_| "text"),
            self.html.as_ref().map(|_| "html"),
            self.rtf.as_ref().map(|_| "rtf"),
            self.png.as_ref().map(|_| "png"),
        ]
        .into_iter()
        .flatten()
        .collect();
        if kinds.is_empty() {
            "nothing".to_owned()
        } else {
            kinds.join(", ")
        }
    }

    /// The item with only its plain text, for one too large whole.
    pub fn plain(&self) -> Self {
        Self {
            text: self.text.clone(),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sharing_needs_both_sides() {
        let on = Sharing { clipboard: true };
        assert_eq!(on.with(on), on);
        assert_eq!(on.with(Sharing::NONE), Sharing::NONE);
        assert_eq!(Sharing::NONE.with(on), Sharing::NONE);
    }

    #[test]
    fn kinds_name_what_is_there_and_nothing_else() {
        let item = ClipboardItem {
            text: Some("secret".into()),
            rtf: Some(b"{\\rtf1 secret}".to_vec()),
            html: None,
            png: Some(vec![1]),
        };
        assert_eq!(item.kinds(), "text, rtf, png");
        assert_eq!(ClipboardItem::default().kinds(), "nothing");
        assert!(item.plain().rtf.is_none());
    }
}
