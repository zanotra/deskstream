//! The Mac's pasteboard. macOS says nothing when it changes, so a thread reads its change count,
//! which costs nothing and reads no contents, four times a second.

use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

use macstream_net::{Clipboard, ClipboardChanges, Copied, LocalClipboard};
use macstream_proto::share::{ClipboardItem, MAX_CLIPBOARD_BYTES};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSPasteboard, NSPasteboardItem, NSPasteboardType, NSPasteboardTypeHTML, NSPasteboardTypeRTF,
    NSPasteboardTypeString, NSPasteboardWriting,
};
use objc2_foundation::{NSArray, NSData, NSString};
use tracing::warn;

use crate::Reading;

const POLL: Duration = Duration::from_millis(250);
/// Marks what macstream wrote, so the watcher does not report it back.
const MARKER: &str = "com.zanotra.macstream.remote";
/// What password managers and similar apps mark a copy with to keep it out of clipboard
/// histories and syncing (nspasteboard.org).
const PRIVATE: [&str; 2] = [
    "org.nspasteboard.ConcealedType",
    "org.nspasteboard.TransientType",
];

/// A pasteboard, by name, since a pasteboard object may not move between threads.
pub struct Pasteboard {
    /// None for the general pasteboard, which copy and paste use.
    name: Option<String>,
}

impl Pasteboard {
    pub fn general() -> Self {
        Self { name: None }
    }

    /// A pasteboard of its own, as tests use to leave the user's alone.
    pub fn named(name: String) -> Self {
        Self { name: Some(name) }
    }

    fn board(name: Option<&str>) -> Retained<NSPasteboard> {
        match name {
            Some(name) => NSPasteboard::pasteboardWithName(&NSString::from_str(name)),
            None => NSPasteboard::generalPasteboard(),
        }
    }
}

impl Clipboard for Pasteboard {
    fn open(&self, changes: ClipboardChanges) -> Result<Box<dyn LocalClipboard>, String> {
        let name = self.name.clone();
        let (stop, stopped) = mpsc::channel::<()>();
        let watching = name.clone();
        // Counted before returning, so a copy made as soon as this returns is reported.
        let seen = autoreleasepool(|_| Pasteboard::board(name.as_deref()).changeCount());
        let thread = std::thread::Builder::new()
            .name("macstream-pasteboard".into())
            .spawn(move || watch(watching.as_deref(), seen, &changes, &stopped))
            .map_err(|error| format!("could not start watching the pasteboard: {error}"))?;
        Ok(Box::new(Watching {
            name,
            stop: Some(stop),
            thread: Some(thread),
        }))
    }
}

/// Reports each copy someone else makes after change `seen`, until `stopped` hears or loses its
/// sender.
fn watch(
    name: Option<&str>,
    mut seen: isize,
    changes: &ClipboardChanges,
    stopped: &mpsc::Receiver<()>,
) {
    while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(POLL) {
        autoreleasepool(|_| {
            let board = Pasteboard::board(name);
            let count = board.changeCount();
            if count == seen {
                return;
            }
            // Apps copy by clearing the pasteboard, which counts as a change, and then writing,
            // which does not: an empty pasteboard is looked at again on the next poll.
            if board.types().is_none_or(|types| types.is_empty()) {
                return;
            }
            seen = count;
            if let Some(copied) = read(&board).and_then(Reading::copied) {
                changes.copied(copied);
            }
        });
    }
}

struct Watching {
    name: Option<String>,
    stop: Option<mpsc::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl LocalClipboard for Watching {
    fn read(&self) -> Option<Copied> {
        autoreleasepool(|_| {
            read(&Pasteboard::board(self.name.as_deref())).and_then(Reading::copied)
        })
    }

    fn write(&self, item: &ClipboardItem) -> Result<(), String> {
        autoreleasepool(|_| write(&Pasteboard::board(self.name.as_deref()), item))
    }
}

impl Drop for Watching {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            warn!("the pasteboard watcher crashed");
        }
    }
}

fn has_type(types: &NSArray<NSPasteboardType>, wanted: &str) -> bool {
    types.iter().any(|kind| kind.to_string() == wanted)
}

/// What the pasteboard holds, or None when it is ours or private, or changed while read.
fn read(board: &NSPasteboard) -> Option<Reading> {
    let count = board.changeCount();
    // The types alone, which reads no contents.
    let types = board.types()?;
    if has_type(&types, MARKER) || PRIVATE.iter().any(|kind| has_type(&types, kind)) {
        return None;
    }
    // SAFETY: AppKit's constant strings, valid for the life of the process.
    let (string, html, rtf) = unsafe {
        (
            NSPasteboardTypeString,
            NSPasteboardTypeHTML,
            NSPasteboardTypeRTF,
        )
    };
    let mut oversized = false;
    let mut fits = |len: usize| {
        let fits = len <= MAX_CLIPBOARD_BYTES;
        oversized |= !fits;
        fits
    };
    let text = has_type(&types, &string.to_string())
        .then(|| board.stringForType(string))
        .flatten()
        .map(|text| text.to_string())
        .filter(|text| fits(text.len()));
    let mut data = |kind: &NSPasteboardType| {
        has_type(&types, &kind.to_string())
            .then(|| board.dataForType(kind))
            .flatten()
            .filter(|data| fits(data.length()))
            .map(|data| data.to_vec())
    };
    let html = data(html).and_then(|bytes| String::from_utf8(bytes).ok());
    let rtf = data(rtf);
    // Another copy made meanwhile could mix its data with these types, a private one's included.
    if board.changeCount() != count {
        return None;
    }
    Some(Reading {
        item: ClipboardItem { text, html, rtf },
        oversized,
    })
}

fn write(board: &NSPasteboard, item: &ClipboardItem) -> Result<(), String> {
    // SAFETY: AppKit's constant strings, valid for the life of the process.
    let (string, html, rtf) = unsafe {
        (
            NSPasteboardTypeString,
            NSPasteboardTypeHTML,
            NSPasteboardTypeRTF,
        )
    };
    let entry = NSPasteboardItem::new();
    let mut set = true;
    // Richest first, as apps that copy order their types.
    if let Some(bytes) = &item.rtf {
        set &= entry.setData_forType(&NSData::with_bytes(bytes), rtf);
    }
    if let Some(document) = &item.html {
        set &= entry.setData_forType(&NSData::with_bytes(document.as_bytes()), html);
    }
    if let Some(text) = &item.text {
        set &= entry.setString_forType(&NSString::from_str(text), string);
    }
    set &= entry.setData_forType(&NSData::new(), &NSString::from_str(MARKER));
    if !set {
        return Err("the pasteboard item refused a representation".to_owned());
    }
    board.clearContents();
    let objects: Retained<NSArray<ProtocolObject<dyn NSPasteboardWriting>>> =
        NSArray::from_retained_slice(&[ProtocolObject::from_retained(entry)]);
    if board.writeObjects(&objects) {
        Ok(())
    } else {
        Err("the pasteboard refused the copy".to_owned())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// A pasteboard of the test's own, released when it ends.
    struct Scratch(String);

    impl Scratch {
        fn new() -> Self {
            Self(NSPasteboard::pasteboardWithUniqueName().name().to_string())
        }

        fn board(&self) -> Retained<NSPasteboard> {
            Pasteboard::board(Some(&self.0))
        }

        /// Copies as another app would.
        fn copy(&self, kinds: &[(&str, &[u8])]) {
            let board = self.board();
            board.clearContents();
            for (kind, bytes) in kinds {
                board.setData_forType(Some(&NSData::with_bytes(bytes)), &NSString::from_str(kind));
            }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            // SAFETY: releaseGlobally takes nothing and returns nothing; objc2-app-kit has no
            // binding for it.
            let _: () = unsafe { objc2::msg_send![&*self.board(), releaseGlobally] };
        }
    }

    fn item() -> ClipboardItem {
        ClipboardItem {
            text: Some("Grüße\nzwei".into()),
            html: Some("<html><body><b>Grüße</b></body></html>".into()),
            rtf: Some(b"{\\rtf1\\ansi Gr\\'fc\\'dfe}".to_vec()),
        }
    }

    #[test]
    fn a_copy_written_after_the_pasteboard_was_cleared_is_reported() {
        let scratch = Scratch::new();
        let (changes, rx) = ClipboardChanges::new();
        let local = Pasteboard::named(scratch.0.clone()).open(changes).unwrap();
        // The watcher sees the cleared pasteboard before the app writes, which changes no count.
        let board = scratch.board();
        board.clearContents();
        std::thread::sleep(POLL * 2);
        board.setData_forType(
            Some(&NSData::with_bytes(b"late")),
            &NSString::from_str("public.utf8-plain-text"),
        );
        std::thread::sleep(POLL * 3);
        assert!(rx.has_changed().unwrap(), "the copy was not reported");
        drop(local);
    }

    #[test]
    fn copies_by_other_apps_are_reported_and_ours_are_not() {
        let scratch = Scratch::new();
        let (changes, mut rx) = ClipboardChanges::new();
        let local = Pasteboard::named(scratch.0.clone()).open(changes).unwrap();

        scratch.copy(&[("public.utf8-plain-text", "from another app".as_bytes())]);
        std::thread::sleep(POLL * 3);
        assert!(rx.has_changed().unwrap());
        let reported = match rx.borrow_and_update().as_deref() {
            Some(Copied::Item(item)) => item.clone(),
            other => panic!("reported {other:?}"),
        };
        assert_eq!(reported.text.as_deref(), Some("from another app"));

        local.write(&item()).unwrap();
        assert_eq!(local.read(), None, "what macstream wrote reads as its own");
        std::thread::sleep(POLL * 3);
        assert!(!rx.has_changed().unwrap(), "our own copy was reported");

        // Every representation lands where other apps look for it.
        let board = scratch.board();
        assert_eq!(
            board
                .stringForType(&NSString::from_str("public.utf8-plain-text"))
                .unwrap()
                .to_string(),
            "Grüße\nzwei"
        );
        assert_eq!(
            board
                .dataForType(&NSString::from_str("public.rtf"))
                .unwrap()
                .to_vec(),
            item().rtf.unwrap()
        );

        scratch.copy(&[
            ("public.utf8-plain-text", b"hunter2"),
            ("org.nspasteboard.ConcealedType", b""),
        ]);
        std::thread::sleep(POLL * 3);
        assert!(!rx.has_changed().unwrap(), "a concealed copy was reported");
        drop(local);
    }

    #[test]
    fn a_copy_too_large_to_share_is_reported_as_such() {
        let scratch = Scratch::new();
        let (changes, mut rx) = ClipboardChanges::new();
        let local = Pasteboard::named(scratch.0.clone()).open(changes).unwrap();
        scratch.copy(&[("public.rtf", &vec![b'a'; MAX_CLIPBOARD_BYTES + 1])]);
        std::thread::sleep(POLL * 3);
        assert_eq!(rx.borrow_and_update().as_deref(), Some(&Copied::TooLarge));
        drop(local);
    }

    #[test]
    fn every_representation_reads_back() {
        let scratch = Scratch::new();
        scratch.copy(&[
            ("public.utf8-plain-text", "Grüße\nzwei".as_bytes()),
            (
                "public.html",
                "<html><body><b>Grüße</b></body></html>".as_bytes(),
            ),
            ("public.rtf", b"{\\rtf1\\ansi Gr\\'fc\\'dfe}"),
        ]);
        let (changes, _rx) = ClipboardChanges::new();
        let local = Pasteboard::named(scratch.0.clone()).open(changes).unwrap();
        assert_eq!(local.read(), Some(Copied::Item(item())));
    }
}
