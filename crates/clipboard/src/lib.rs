//! This machine's clipboard, as sessions share it: the Mac's general pasteboard or the Windows
//! clipboard, watched for copies and written with the other machine's. Hosts and clients on
//! either platform use the same layer; [`system`] picks this machine's.
//!
//! Each platform marks what it writes with a type of its own, so its watcher never reports the
//! other machine's copy back as a new one. Copies that password managers mark private are never
//! reported.

#[cfg(any(windows, test))]
mod hdrop;
pub mod html;
pub mod image;
pub mod text;

#[cfg(target_os = "macos")]
mod mac;
#[cfg(windows)]
mod win;

use std::sync::Arc;

#[cfg(any(target_os = "macos", windows))]
use deskstream_net::Copied;
use deskstream_net::{Clipboard, ReceivedFiles};
#[cfg(any(target_os = "macos", windows))]
use deskstream_proto::share::ClipboardItem;

#[cfg(target_os = "macos")]
pub use mac::Pasteboard;

/// What a read of someone else's copy found: its representations that fit in a copy, whether
/// any was left out for being larger, and the files it holds, where they are.
#[cfg(any(target_os = "macos", windows))]
struct Reading {
    item: ClipboardItem,
    oversized: bool,
    files: Vec<std::path::PathBuf>,
}

#[cfg(any(target_os = "macos", windows))]
impl Reading {
    /// What to report: nothing for a copy with nothing to share, unless it was all too large.
    fn copied(self) -> Option<Copied> {
        if !self.files.is_empty() {
            Some(Copied::Files {
                paths: self.files,
                text: self.item.text,
            })
        } else if !self.item.is_empty() {
            Some(Copied::Item(self.item))
        } else if self.oversized {
            Some(Copied::TooLarge)
        } else {
            None
        }
    }
}

/// The most bytes one delivery of files may add up to.
pub const LARGEST_DELIVERY: u64 = 64 << 30;

/// Where files the other machine sends are kept: `deskstream` in this user's Downloads folder, or
/// None when this user has none.
pub fn received_files() -> Option<ReceivedFiles> {
    let downloads = directories::UserDirs::new()?.download_dir()?.to_path_buf();
    Some(ReceivedFiles {
        folder: downloads.join("deskstream"),
        largest: LARGEST_DELIVERY,
    })
}

/// The files and folders copied on this machine now, as a person sends them on: none when the
/// clipboard holds no copy of files.
pub fn copied_files() -> Vec<std::path::PathBuf> {
    #[cfg(target_os = "macos")]
    return mac::copied_files();
    #[cfg(windows)]
    return win::copied_files();
    #[allow(unreachable_code)]
    Vec::new()
}

/// This machine's clipboard, or None on a platform deskstream does not share one on.
pub fn system() -> Option<Arc<dyn Clipboard>> {
    #[cfg(target_os = "macos")]
    return Some(Arc::new(mac::Pasteboard::general()));
    #[cfg(windows)]
    return Some(Arc::new(win::WindowsClipboard));
    #[allow(unreachable_code)]
    None
}
