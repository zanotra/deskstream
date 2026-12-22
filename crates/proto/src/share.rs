//! Sharing between the two machines: the clipboard, sent on transfer streams. A transfer stream
//! is a bidirectional QUIC stream either side opens once a session runs; its first message is a
//! [`TransferOpening`], which says what follows.

use serde::{Deserialize, Serialize};

/// The most bytes one encoded [`ClipboardItem`] may take. Larger items are not shared, and the
/// receiving side keeps its own clipboard.
pub const MAX_CLIPBOARD_BYTES: usize = 64 << 20;

/// Transfers one side may have under way towards the other at once, beside the small files it asks
/// for ahead: copies, deliveries, and files read as they come.
pub const MAX_TRANSFERS: u32 = 4;

/// The largest file, in bytes, asked for before it is read.
pub const SMALL_FILE: u32 = 256 << 10;

/// Small files one side may ask the other for before it reads them.
pub const MAX_SMALL_FILES: u32 = 32;

/// The most bytes of small files on the way at once, whoever asks and however many streams carry
/// them.
pub const SMALL_FILES_BYTES: u32 = MAX_SMALL_FILES * SMALL_FILE;

/// Transfer streams one side may have open towards the other at once. A peer may allow fewer, as
/// those from before small files were asked for ahead do ([`MAX_TRANSFERS`]); the rest then wait.
pub const MAX_TRANSFER_STREAMS: u32 = MAX_TRANSFERS + MAX_SMALL_FILES;

/// The most files and folders one copy may list. A copy with more is too large to share.
pub const MAX_FILES: usize = 10_000;

/// The most bytes of a file the side sending it may have on the way that the side reading it has
/// not taken yet. Each read grants more, so a file read slower than the network never fills the
/// connection's flow-control window, which video needs.
pub const FILE_CREDIT: u32 = 4 << 20;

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
    /// Asks for a file listed in the item the other side sent as `seq`, the entry at `index` of
    /// its `files`, from byte `offset`. The side asking then sends credits, each a framed `u32`
    /// count of bytes it will take, and the other side sends no more than it was granted, then
    /// finishes its half once the file ends. The first grants all of what is left when that is at
    /// most [`SMALL_FILE`], which goes in one piece.
    File { seq: u64, index: u32, offset: u64 },
    /// `len` bytes follow: a list of files and folders (`Vec<FileEntry>` in postcard) the opener
    /// asks the other side to fetch now and keep, each with a [`TransferOpening::File`] against
    /// `seq`. The other side answers on this stream with [`DeliveryReply`]s. Either side resets
    /// or stops the stream with [`TransferCode::Cancelled`] to cancel.
    Delivery { seq: u64, len: u32 },
}

/// The side keeping a delivery says how it goes, each reply framed on the delivery's stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeliveryReply {
    /// Bytes of the delivery's files written so far.
    Progress { done: u64 },
    /// Every file is there, and on this side's clipboard when `pasteable`. The last reply.
    Delivered { pasteable: bool },
    /// Not kept, and nothing more is fetched. The last reply.
    Refused(DeliveryRefusal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DeliveryRefusal {
    /// That side does not share now, or keeps no files sent to it.
    NotTaken,
    /// The files add up to more than that side takes at once.
    TooLarge,
    /// Not enough free space there.
    NoSpace,
    /// A file could not be fetched or written.
    Failed,
}

/// Why a transfer stream was reset or stopped, as its QUIC application error code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum TransferCode {
    /// The sender has something newer, or the session stopped sharing.
    Cancelled = 1,
    /// The receiver does not take it: sharing is off on its side, or it is too large. A sender
    /// stops a delivery's replies with it when sharing stops on its side.
    Refused = 2,
    /// The file asked for is not on offer, or it changed or went since it was copied.
    Unavailable = 3,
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
    /// Files and folders, which stay where they were copied until a paste asks for one. A folder
    /// comes before what it holds.
    pub files: Option<Vec<FileEntry>>,
}

/// A file or folder in a copy.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FileEntry {
    /// Where it goes, relative to where it is pasted: names joined by `/`. A copied folder's own
    /// name comes first.
    pub path: String,
    /// Bytes, for a file.
    pub size: u64,
    pub folder: bool,
    /// When a file was last changed, in milliseconds since the Unix epoch, if its system says.
    pub modified: Option<u64>,
}

impl FileEntry {
    /// The names `path` joins, or None when one could leave the folder it is pasted into: empty,
    /// `.`, `..`, or holding a backslash or NUL.
    pub fn names(&self) -> Option<Vec<&str>> {
        let names: Vec<&str> = self.path.split('/').collect();
        names
            .iter()
            .all(|name| {
                !name.is_empty() && *name != "." && *name != ".." && !name.contains(['\\', '\0'])
            })
            .then_some(names)
    }
}

impl ClipboardItem {
    pub fn is_empty(&self) -> bool {
        self.text.is_none()
            && self.html.is_none()
            && self.rtf.is_none()
            && self.png.is_none()
            && self.files.is_none()
    }

    /// The representations present, for logs, which never carry contents.
    pub fn kinds(&self) -> String {
        let kinds: Vec<&str> = [
            self.text.as_ref().map(|_| "text"),
            self.html.as_ref().map(|_| "html"),
            self.rtf.as_ref().map(|_| "rtf"),
            self.png.as_ref().map(|_| "png"),
            self.files.as_ref().map(|_| "files"),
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
            files: None,
        };
        assert_eq!(item.kinds(), "text, rtf, png");
        assert_eq!(ClipboardItem::default().kinds(), "nothing");
        assert!(item.plain().rtf.is_none());
    }

    #[test]
    fn file_paths_stay_inside_where_they_are_pasted() {
        let entry = |path: &str| FileEntry {
            path: path.into(),
            size: 0,
            folder: false,
            modified: None,
        };
        assert_eq!(
            entry("Photos/2026/a.jpg").names(),
            Some(vec!["Photos", "2026", "a.jpg"])
        );
        for path in [
            "", "/etc", "a//b", "../a", "a/..", "./a", "a\\..\\b", "a\0b",
        ] {
            assert_eq!(entry(path).names(), None, "{path:?}");
        }
    }
}
