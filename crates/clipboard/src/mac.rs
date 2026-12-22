//! The Mac's pasteboard. macOS says nothing when it changes, so a thread reads its change count,
//! which costs nothing and reads no contents, four times a second.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

use deskstream_net::{Clipboard, ClipboardChanges, Copied, LocalClipboard, RemoteFiles};
use deskstream_proto::share::{ClipboardItem, MAX_CLIPBOARD_BYTES};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardItem, NSPasteboardType,
    NSPasteboardTypeFileURL, NSPasteboardTypeHTML, NSPasteboardTypePNG, NSPasteboardTypeRTF,
    NSPasteboardTypeString, NSPasteboardTypeTIFF, NSPasteboardWriting,
};
use objc2_foundation::{
    NSArray, NSData, NSDictionary, NSError, NSNumber, NSString, NSURL,
    NSURLQuarantinePropertiesKey, NSURLVolumeAvailableCapacityForImportantUsageKey,
};
use tracing::warn;

use crate::Reading;
use crate::image::{self, Image, LeftOut};

const POLL: Duration = Duration::from_millis(250);
/// The most a TIFF may take to be read: the largest image converted, uncompressed, with room for
/// its tags.
const MAX_TIFF_BYTES: usize = image::MAX_PIXELS as usize * 4 + (1 << 20);
/// Marks what DeskStream wrote, so the watcher does not report it back.
const MARKER: &str = "com.zanotra.deskstream.remote";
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
            .name("deskstream-pasteboard".into())
            .spawn(move || watch(watching.as_deref(), seen, &changes, &stopped))
            .map_err(|error| format!("could not start watching the pasteboard: {error}"))?;
        Ok(Box::new(Watching {
            name,
            stop: Some(stop),
            thread: Some(thread),
        }))
    }

    fn mark_received(&self, path: &Path) -> io::Result<()> {
        autoreleasepool(|_| {
            let url = file_url(path)?;
            // As browsers mark a download, so macOS checks the file before opening it. The
            // mark names no app: macOS takes no agent name here, and fills in none.
            let properties = NSDictionary::from_slices(
                &[&*NSString::from_str("LSQuarantineType")],
                &[&*NSString::from_str("LSQuarantineTypeOtherDownload")],
            );
            // SAFETY: the quarantine key takes a dictionary of strings.
            unsafe {
                url.setResourceValue_forKey_error(Some(&properties), NSURLQuarantinePropertiesKey)
            }
            .map_err(failed)
        })
    }

    fn free_space(&self, folder: &Path) -> io::Result<u64> {
        autoreleasepool(|_| {
            let url = file_url(folder)?;
            // What macOS would free for a file the person asked for, purgeable space included.
            let key = unsafe { NSURLVolumeAvailableCapacityForImportantUsageKey };
            let values = url
                .resourceValuesForKeys_error(&NSArray::from_slice(&[key]))
                .map_err(failed)?;
            let free = values
                .objectForKey(key)
                .and_then(|value| value.downcast::<NSNumber>().ok())
                .ok_or_else(|| io::Error::other("the volume did not say its free space"))?;
            Ok(u64::try_from(free.longLongValue()).unwrap_or(0))
        })
    }
}

fn file_url(path: &Path) -> io::Result<Retained<NSURL>> {
    let path = path
        .to_str()
        .ok_or_else(|| io::Error::other("a path that is not UTF-8"))?;
    Ok(NSURL::fileURLWithPath(&NSString::from_str(path)))
}

/// The error by its domain and code: its description can name the file, which is not logged.
fn failed(error: Retained<NSError>) -> io::Error {
    io::Error::other(format!("{} error {}", error.domain(), error.code()))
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

    // The Mac does not offer the other machine's files; the rest of such a copy goes on.
    fn write(
        &self,
        item: &ClipboardItem,
        _files: Option<Arc<dyn RemoteFiles>>,
    ) -> Result<(), String> {
        autoreleasepool(|_| write(&Pasteboard::board(self.name.as_deref()), item))
    }

    fn write_files(&self, paths: &[PathBuf]) -> Result<(), String> {
        autoreleasepool(|_| write_files(&Pasteboard::board(self.name.as_deref()), paths))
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
    let (string, html, rtf, png, tiff, file_url) = unsafe {
        (
            NSPasteboardTypeString,
            NSPasteboardTypeHTML,
            NSPasteboardTypeRTF,
            NSPasteboardTypePNG,
            NSPasteboardTypeTIFF,
            NSPasteboardTypeFileURL,
        )
    };
    let mut oversized = false;
    let mut fits = |len: usize, limit: usize| {
        let fits = len <= limit;
        oversized |= !fits;
        fits
    };
    let text = has_type(&types, &string.to_string())
        .then(|| board.stringForType(string))
        .flatten()
        .map(|text| text.to_string())
        .filter(|text| fits(text.len(), MAX_CLIPBOARD_BYTES));
    let files = files(board, &types);
    // Finder puts a copied file's icon beside it, which is no image the person copied.
    let (html, rtf, png) = if !has_type(&types, &file_url.to_string()) {
        let mut data = |kind: &NSPasteboardType, limit: usize| {
            has_type(&types, &kind.to_string())
                .then(|| board.dataForType(kind))
                .flatten()
                .filter(|data| fits(data.length(), limit))
        };
        let html =
            data(html, MAX_CLIPBOARD_BYTES).and_then(|data| String::from_utf8(data.to_vec()).ok());
        let rtf = data(rtf, MAX_CLIPBOARD_BYTES).map(|data| data.to_vec());
        // Apps that copy an image offer TIFF, and most PNG beside it.
        let png = data(png, MAX_CLIPBOARD_BYTES)
            .map(|data| image::checked_png(data.to_vec()))
            .or_else(|| {
                data(tiff, MAX_TIFF_BYTES).map(|data| converted(&data, NSBitmapImageFileType::PNG))
            })
            .and_then(|png| image::sent(png, &mut oversized));
        (html, rtf, png)
    } else {
        (None, None, None)
    };
    // Another copy made meanwhile could mix its data with these types, a private one's included.
    if board.changeCount() != count {
        return None;
    }
    Some(Reading {
        item: ClipboardItem {
            text,
            html,
            rtf,
            png,
            files: None,
        },
        oversized,
        files,
    })
}

/// Where the copied files and folders are, when the copy is of files: Finder puts each on the
/// pasteboard as an item of its own.
fn files(board: &NSPasteboard, types: &NSArray<NSPasteboardType>) -> Vec<PathBuf> {
    // SAFETY: AppKit's constant string, valid for the life of the process.
    let file_url = unsafe { NSPasteboardTypeFileURL };
    if !has_type(types, &file_url.to_string()) {
        return Vec::new();
    }
    board
        .pasteboardItems()
        .into_iter()
        .flatten()
        .filter_map(|item| {
            let url = NSURL::URLWithString(&*item.stringForType(file_url)?)?;
            // A file reference URL names the file by its ID; this gives its path.
            let path = url.filePathURL()?.path()?;
            Some(PathBuf::from(path.to_string()))
        })
        .collect()
}

/// An image in another file format.
fn converted(data: &NSData, to: NSBitmapImageFileType) -> Result<Vec<u8>, LeftOut> {
    representation(data, to).map(|bytes| bytes.to_vec())
}

fn representation(data: &NSData, to: NSBitmapImageFileType) -> Result<Retained<NSData>, LeftOut> {
    let bitmap = NSBitmapImageRep::imageRepWithData(data).ok_or(LeftOut::Unreadable)?;
    let size = |side: isize| u32::try_from(side).map_err(|_| LeftOut::Unreadable);
    if !image::fits(size(bitmap.pixelsWide())?, size(bitmap.pixelsHigh())?) {
        return Err(LeftOut::TooLarge);
    }
    // SAFETY: an empty dictionary holds no object of the wrong type.
    let bytes = unsafe { bitmap.representationUsingType_properties(to, &NSDictionary::new()) }
        .ok_or(LeftOut::Unreadable)?;
    Ok(bytes)
}

fn write(board: &NSPasteboard, item: &ClipboardItem) -> Result<(), String> {
    let image = item
        .png
        .as_deref()
        .map(|png| {
            let png = NSData::with_bytes(&Image::received(png)?.1);
            let tiff = representation(&png, NSBitmapImageFileType::TIFF)
                .map_err(|_| "the copied image did not convert to TIFF")?;
            Ok::<_, &str>((png, tiff))
        })
        .transpose()?;
    // SAFETY: AppKit's constant strings, valid for the life of the process.
    let (string, html, rtf, png, tiff) = unsafe {
        (
            NSPasteboardTypeString,
            NSPasteboardTypeHTML,
            NSPasteboardTypeRTF,
            NSPasteboardTypePNG,
            NSPasteboardTypeTIFF,
        )
    };
    let entry = NSPasteboardItem::new();
    let mut set = true;
    // Richest first, as apps that copy order their types; a copy with an image is about the
    // image. TIFF too, for apps that read nothing else.
    if let Some((png_data, tiff_data)) = &image {
        set &= entry.setData_forType(png_data, png);
        set &= entry.setData_forType(tiff_data, tiff);
    }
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

/// The files and folders the general pasteboard holds a copy of, or none.
pub fn copied_files() -> Vec<PathBuf> {
    autoreleasepool(|_| {
        let board = NSPasteboard::generalPasteboard();
        board
            .types()
            .map_or_else(Vec::new, |types| files(&board, &types))
    })
}

/// Puts files on the pasteboard as Finder copies them: an item each, with its location and name.
fn write_files(board: &NSPasteboard, paths: &[PathBuf]) -> Result<(), String> {
    let (file_url_type, string) = unsafe { (NSPasteboardTypeFileURL, NSPasteboardTypeString) };
    let mut items = Vec::new();
    for path in paths {
        let url = file_url(path).map_err(|error| error.to_string())?;
        let location = url
            .absoluteString()
            .ok_or_else(|| "a file has no URL".to_owned())?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let item = NSPasteboardItem::new();
        let set = item.setString_forType(&location, file_url_type)
            && item.setString_forType(&NSString::from_str(name), string)
            && item.setData_forType(&NSData::new(), &NSString::from_str(MARKER));
        if !set {
            return Err("the pasteboard item refused a file".to_owned());
        }
        items.push(ProtocolObject::from_retained(item));
    }
    board.clearContents();
    let objects: Retained<NSArray<ProtocolObject<dyn NSPasteboardWriting>>> =
        NSArray::from_retained_slice(&items);
    if board.writeObjects(&objects) {
        Ok(())
    } else {
        Err("the pasteboard refused the files".to_owned())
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
            png: None,
            files: None,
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
    fn files_copied_in_finder_read_as_where_they_are() {
        let scratch = Scratch::new();
        let (changes, _rx) = ClipboardChanges::new();
        let local = Pasteboard::named(scratch.0.clone()).open(changes).unwrap();
        let dir = std::env::temp_dir().join(format!("deskstream-files-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Trip")).unwrap();
        std::fs::write(dir.join("notes.txt"), "hi").unwrap();
        let paths = [dir.join("Trip"), dir.join("notes.txt")];
        // As Finder copies: an item per file, each with its location, and their names as text.
        let urls: Vec<Retained<ProtocolObject<dyn NSPasteboardWriting>>> = paths
            .iter()
            .map(|path| {
                let url = NSURL::fileURLWithPath(&NSString::from_str(path.to_str().unwrap()));
                ProtocolObject::from_retained(url)
            })
            .collect();
        let board = scratch.board();
        board.clearContents();
        assert!(board.writeObjects(&NSArray::from_retained_slice(&urls)));
        let Some(Copied::Files { paths: read, .. }) = local.read() else {
            panic!("the files did not read as files");
        };
        let canonical = |path: &std::path::Path| path.canonicalize().unwrap();
        assert_eq!(
            read.iter().map(|path| canonical(path)).collect::<Vec<_>>(),
            paths.iter().map(|path| canonical(path)).collect::<Vec<_>>()
        );
        drop(local);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn received_files_are_quarantined_and_put_on_the_pasteboard_as_finder_would() {
        let dir = std::env::temp_dir().join(format!("deskstream-received-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Trip")).unwrap();
        std::fs::write(dir.join("notes.txt"), "hi").unwrap();
        let paths = [dir.join("Trip"), dir.join("notes.txt")];
        let scratch = Scratch::new();
        let pasteboard = Pasteboard::named(scratch.0.clone());

        let part = dir.join("part");
        std::fs::write(&part, "hi").unwrap();
        pasteboard.mark_received(&part).unwrap();
        // A file is marked as a part, then linked into place, which keeps the mark.
        std::fs::hard_link(&part, dir.join("linked.txt")).unwrap();
        std::fs::remove_file(&part).unwrap();
        pasteboard.mark_received(&paths[0]).unwrap();
        for path in [&paths[0], &dir.join("linked.txt")] {
            let read = std::process::Command::new("xattr")
                .args(["-p", "com.apple.quarantine"])
                .arg(path)
                .output()
                .unwrap();
            assert!(read.status.success(), "{path:?} was not marked");
        }
        assert!(pasteboard.free_space(&dir).unwrap() > 0);
        assert!(pasteboard.free_space(&dir.join("missing")).is_err());

        let (changes, rx) = ClipboardChanges::new();
        let local = pasteboard.open(changes).unwrap();
        local.write_files(&paths).unwrap();
        assert_eq!(local.read(), None, "what DeskStream wrote reads as its own");
        std::thread::sleep(POLL * 3);
        assert!(!rx.has_changed().unwrap(), "our own copy was reported");
        let board = scratch.board();
        let canonical = |path: &PathBuf| path.canonicalize().unwrap();
        assert_eq!(
            files(&board, &board.types().unwrap())
                .iter()
                .map(canonical)
                .collect::<Vec<_>>(),
            paths.iter().map(canonical).collect::<Vec<_>>()
        );
        let names = board.pasteboardItems().unwrap();
        let name = |index: usize| {
            names
                .objectAtIndex(index)
                .stringForType(unsafe { NSPasteboardTypeString })
                .unwrap()
                .to_string()
        };
        assert_eq!((name(0), name(1)), ("Trip".into(), "notes.txt".into()));
        drop(local);
        std::fs::remove_dir_all(dir).unwrap();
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

        local.write(&item(), None).unwrap();
        assert_eq!(local.read(), None, "what DeskStream wrote reads as its own");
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

        scratch.copy(&[("public.png", &crate::image::tests::too_wide())]);
        std::thread::sleep(POLL * 3);
        assert!(rx.has_changed().unwrap(), "the image was not reported");
        assert_eq!(rx.borrow_and_update().as_deref(), Some(&Copied::TooLarge));
        drop(local);
    }

    /// A 2 by 1 PNG: red, then fully transparent.
    fn png() -> Vec<u8> {
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 2, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&[255, 0, 0, 255, 0, 0, 0, 0])
            .unwrap();
        writer.finish().unwrap();
        png
    }

    #[test]
    fn a_file_copied_in_finder_goes_without_its_icon() {
        let scratch = Scratch::new();
        let (changes, _rx) = ClipboardChanges::new();
        let local = Pasteboard::named(scratch.0.clone()).open(changes).unwrap();
        let icon = converted(&NSData::with_bytes(&png()), NSBitmapImageFileType::TIFF).unwrap();
        scratch.copy(&[
            // Not a file's path, so the copy reads as its text, without the icon all the same.
            (
                "public.file-url",
                b"https://example.com/notes.txt".as_slice(),
            ),
            ("public.utf8-plain-text", b"notes.txt".as_slice()),
            ("public.tiff", &icon),
        ]);
        let Some(Copied::Item(read)) = local.read() else {
            panic!("the copy did not read");
        };
        assert_eq!(read.text.as_deref(), Some("notes.txt"));
        assert_eq!(read.png, None);
        drop(local);
    }

    #[test]
    fn images_go_as_png_and_land_as_png_and_tiff() {
        let scratch = Scratch::new();
        let (changes, _rx) = ClipboardChanges::new();
        let local = Pasteboard::named(scratch.0.clone()).open(changes).unwrap();
        let pixels = Image::from_png(&png()).unwrap();

        // An app that offers TIFF alone.
        let tiff = converted(&NSData::with_bytes(&png()), NSBitmapImageFileType::TIFF).unwrap();
        scratch.copy(&[("public.tiff", &tiff)]);
        let Some(Copied::Item(read)) = local.read() else {
            panic!("the TIFF did not read");
        };
        assert_eq!(Image::from_png(&read.png.unwrap()).unwrap(), pixels);

        local
            .write(
                &ClipboardItem {
                    png: Some(png()),
                    ..ClipboardItem::default()
                },
                None,
            )
            .unwrap();
        let board = scratch.board();
        let written = board
            .dataForType(&NSString::from_str("public.png"))
            .unwrap();
        assert_eq!(Image::from_png(&written.to_vec()).unwrap(), pixels);
        let tiff = board
            .dataForType(&NSString::from_str("public.tiff"))
            .unwrap();
        let back = converted(&tiff, NSBitmapImageFileType::PNG).unwrap();
        assert_eq!(Image::from_png(&back).unwrap(), pixels);

        // Bytes that do not decode are refused, and what was there stays.
        let broken = ClipboardItem {
            png: Some(b"not an image".to_vec()),
            text: Some("beside it".to_owned()),
            ..ClipboardItem::default()
        };
        assert!(local.write(&broken, None).is_err());
        let kept = board
            .dataForType(&NSString::from_str("public.png"))
            .unwrap();
        assert_eq!(Image::from_png(&kept.to_vec()).unwrap(), pixels);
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
