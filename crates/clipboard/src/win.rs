//! The Windows clipboard. A hidden message-only window on a thread of its own hears each change
//! (`AddClipboardFormatListener`), and reads and writes for the session too: the clipboard
//! belongs to the window that empties it, and one thread keeps the opens from racing each other.
//! Files from the other machine go on the clipboard from a second thread ([`files`]).

mod files;

use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::Duration;

use deskstream_net::{Clipboard, ClipboardChanges, Copied, LocalClipboard, RemoteFiles};
use deskstream_proto::share::{ClipboardItem, MAX_CLIPBOARD_BYTES};
use tracing::warn;
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData,
    IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
    RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::{CF_DIBV5, CF_HDROP, CF_UNICODETEXT, DROPEFFECT_COPY};
use windows::Win32::UI::Shell::{
    CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, CFSTR_PREFERREDDROPEFFECT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
    KillTimer, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SetTimer, WM_APP,
    WM_CLIPBOARDUPDATE, WM_CLOSE, WM_DESTROY, WM_TIMER, WNDCLASSEXW, WNDPROC,
};
use windows_core::{PCWSTR, w};

use crate::image::{self, Image};
use crate::{Reading, hdrop, html, text};

/// The most a bitmap may take to be read: the largest image converted, with room for its header.
const MAX_DIB_BYTES: usize = image::MAX_PIXELS as usize * 4 + 4096;

/// Posted when a request waits.
const WM_REQUEST: u32 = WM_APP + 1;
/// A change is read only once the clipboard has been quiet this long. An app that copies through
/// OLE (any .NET or WinForms app) announces its copy before it renders it, and reading it then holds
/// the clipboard open while that app is trying to flush, so its copy fails.
const SETTLE: Duration = Duration::from_millis(100);
const SETTLE_TIMER: usize = 1;
/// Another app may hold the clipboard open for a moment; tries this often, this far apart.
const OPEN_TRIES: u32 = 10;
const OPEN_GAP: Duration = Duration::from_millis(10);

pub struct WindowsClipboard;

impl Clipboard for WindowsClipboard {
    fn mark_received(&self, path: &Path) -> io::Result<()> {
        mark_received(path)
    }

    fn free_space(&self, folder: &Path) -> io::Result<u64> {
        free_space(folder)
    }

    fn open(&self, changes: ClipboardChanges) -> Result<Box<dyn LocalClipboard>, String> {
        Ok(Box::new(Watching {
            files: Mutex::new(None),
            watcher: Worker::start(
                "the clipboard watcher",
                "deskstream-clipboard",
                |requests, ready| {
                    run(changes, requests, ready);
                },
            )?,
        }))
    }
}

/// The window's handle as a number, which may cross threads; only its own thread uses it as a
/// window.
#[derive(Clone, Copy)]
struct Window(isize);

impl Window {
    fn of(hwnd: HWND) -> Self {
        Self(hwnd.0 as isize)
    }

    fn hwnd(self) -> HWND {
        HWND(self.0 as *mut _)
    }
}

/// A thread with a window that takes requests of type `R` and goes when this is dropped.
struct Worker<R> {
    /// What it is, for errors.
    what: &'static str,
    window: Window,
    requests: Mutex<mpsc::Sender<R>>,
    thread: Option<JoinHandle<()>>,
}

impl<R: Send + 'static> Worker<R> {
    /// Starts `run` on a thread named `name`, which reports its window, or why it has none, on
    /// `ready` before taking requests.
    fn start(
        what: &'static str,
        name: &str,
        run: impl FnOnce(mpsc::Receiver<R>, &mpsc::Sender<Result<Window, String>>) + Send + 'static,
    ) -> Result<Self, String> {
        let (requests, requested) = mpsc::channel();
        let (ready, started) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name(name.into())
            .spawn(move || run(requested, &ready))
            .map_err(|error| format!("could not start {what}: {error}"))?;
        let window = match started.recv() {
            Ok(Ok(window)) => window,
            Ok(Err(reason)) => {
                let _ = thread.join();
                return Err(reason);
            }
            Err(_) => {
                let _ = thread.join();
                return Err(format!("{what} crashed while starting"));
            }
        };
        Ok(Self {
            what,
            window,
            requests: Mutex::new(requests),
            thread: Some(thread),
        })
    }

    fn ask(&self, request: R) -> Result<(), String> {
        let requests = self.requests.lock().unwrap_or_else(PoisonError::into_inner);
        requests
            .send(request)
            .map_err(|_| format!("{} stopped", self.what))?;
        // SAFETY: posting to a window that may be gone fails harmlessly.
        unsafe { PostMessageW(Some(self.window.hwnd()), WM_REQUEST, WPARAM(0), LPARAM(0)) }
            .map_err(|error| format!("could not reach {}: {error}", self.what))
    }

    /// Asks with a reply channel and waits for the reply.
    fn call<T>(&self, request: impl FnOnce(mpsc::Sender<T>) -> R) -> Result<T, String> {
        let (reply, answer) = mpsc::channel();
        self.ask(request(reply))?;
        answer.recv().map_err(|_| format!("{} stopped", self.what))
    }
}

impl<R> Drop for Worker<R> {
    fn drop(&mut self) {
        // SAFETY: posting to a window that may be gone fails harmlessly.
        let _ = unsafe { PostMessageW(Some(self.window.hwnd()), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            warn!("{} crashed", self.what);
        }
    }
}

enum Request {
    Read(mpsc::Sender<Option<Copied>>),
    Write(ClipboardItem, mpsc::Sender<Result<(), String>>),
    WriteFiles(Vec<PathBuf>, mpsc::Sender<Result<(), String>>),
}

struct Watching {
    /// Started at the first copy with files. Dropped first, so the files it offered leave the
    /// clipboard with the session.
    files: Mutex<Option<Worker<files::Offer>>>,
    watcher: Worker<Request>,
}

impl Watching {
    fn offer(&self, text: Option<String>, files: Arc<dyn RemoteFiles>) -> Result<(), String> {
        let mut started = self.files.lock().unwrap_or_else(PoisonError::into_inner);
        let worker = match &mut *started {
            Some(worker) => worker,
            none => none.insert(Worker::start(
                "the file offer",
                "deskstream-files",
                files::run,
            )?),
        };
        worker.call(|reply| files::Offer { text, files, reply })?
    }
}

impl LocalClipboard for Watching {
    fn read(&self) -> Option<Copied> {
        self.watcher.call(Request::Read).ok().flatten()
    }

    /// A copy with files goes on as virtual files with its text beside them; the Mac sends nothing
    /// else with files.
    fn write(
        &self,
        item: &ClipboardItem,
        files: Option<Arc<dyn RemoteFiles>>,
    ) -> Result<(), String> {
        match files {
            Some(files) => self.offer(item.text.clone(), files),
            None => self
                .watcher
                .call(|reply| Request::Write(item.clone(), reply))?,
        }
    }

    fn write_files(&self, paths: &[PathBuf]) -> Result<(), String> {
        self.watcher
            .call(|reply| Request::WriteFiles(paths.to_vec(), reply))?
    }
}

/// The formats this layer reads and writes, registered once per thread.
#[derive(Clone, Copy)]
struct Formats {
    html: u32,
    rtf: u32,
    /// What browsers and image apps put beside a bitmap.
    png: u32,
    /// Marks what DeskStream wrote, so the watcher does not report it back.
    marker: u32,
    /// Set by password managers and similar apps on copies that clipboard histories and syncing
    /// must leave alone.
    exclude: u32,
    /// Each holds a DWORD; 0 asks to keep the copy out of clipboard histories or off other
    /// devices.
    history: u32,
    cloud: u32,
    /// Explorer's virtual files: their names, and each one's bytes.
    descriptor: u32,
    contents: u32,
    /// Whether a paste copies or moves.
    drop_effect: u32,
}

impl Formats {
    fn register() -> Self {
        // SAFETY: plain calls with static strings.
        unsafe {
            Self {
                html: RegisterClipboardFormatW(w!("HTML Format")),
                rtf: RegisterClipboardFormatW(w!("Rich Text Format")),
                png: RegisterClipboardFormatW(w!("PNG")),
                marker: RegisterClipboardFormatW(w!("deskstream.remote")),
                exclude: RegisterClipboardFormatW(w!(
                    "ExcludeClipboardContentFromMonitorProcessing"
                )),
                history: RegisterClipboardFormatW(w!("CanIncludeInClipboardHistory")),
                cloud: RegisterClipboardFormatW(w!("CanUploadToCloudClipboard")),
                descriptor: RegisterClipboardFormatW(CFSTR_FILEDESCRIPTORW),
                contents: RegisterClipboardFormatW(CFSTR_FILECONTENTS),
                drop_effect: RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT),
            }
        }
    }
}

struct Context {
    changes: ClipboardChanges,
    requests: mpsc::Receiver<Request>,
    formats: Formats,
}

thread_local! {
    static CONTEXT: RefCell<Option<Context>> = const { RefCell::new(None) };
}

fn run(
    changes: ClipboardChanges,
    requests: mpsc::Receiver<Request>,
    ready: &mpsc::Sender<Result<Window, String>>,
) {
    let formats = Formats::register();
    let window = match create() {
        Ok(window) => window,
        Err(reason) => {
            let _ = ready.send(Err(reason));
            return;
        }
    };
    CONTEXT.with(|context| {
        *context.borrow_mut() = Some(Context {
            changes,
            requests,
            formats,
        });
    });
    // SAFETY: the window was made on this thread.
    if let Err(error) = unsafe { AddClipboardFormatListener(window) } {
        // SAFETY: as above.
        let _ = unsafe { DestroyWindow(window) };
        let _ = ready.send(Err(format!("could not listen to the clipboard: {error}")));
        return;
    }
    let _ = ready.send(Ok(Window::of(window)));
    pump();
    CONTEXT.with(|context| context.borrow_mut().take());
}

/// Runs this thread's messages until its window goes.
fn pump() {
    // SAFETY: a standard message loop on the thread that owns the window.
    unsafe {
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).0 > 0 {
            DispatchMessageW(&message);
        }
    }
}

fn create() -> Result<HWND, String> {
    message_window(w!("deskstream.clipboard"), Some(window_proc))
}

/// A message-only window of `class`, which `procedure` handles, on this thread.
fn message_window(class: PCWSTR, procedure: WNDPROC) -> Result<HWND, String> {
    // SAFETY: the class and window are made on this thread with valid, static arguments.
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|error| error.to_string())?;
        let description = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: procedure,
            hInstance: instance.into(),
            lpszClassName: class,
            ..Default::default()
        };
        // Registering twice in one process fails harmlessly; the first registration stays.
        RegisterClassExW(&description);
        CreateWindowExW(
            Default::default(),
            class,
            w!(""),
            Default::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|error| format!("could not make a window for the clipboard: {error}"))
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CLIPBOARDUPDATE => {
            // SAFETY: the window belongs to this thread; setting the timer again restarts it.
            unsafe { SetTimer(Some(hwnd), SETTLE_TIMER, SETTLE.as_millis() as u32, None) };
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == SETTLE_TIMER => {
            // SAFETY: as above.
            let _ = unsafe { KillTimer(Some(hwnd), SETTLE_TIMER) };
            CONTEXT.with(|context| {
                if let Some(context) = &*context.borrow()
                    && let Some(copied) = read(&context.formats, hwnd).and_then(Reading::copied)
                {
                    context.changes.copied(copied);
                }
            });
            LRESULT(0)
        }
        WM_REQUEST => {
            CONTEXT.with(|context| {
                let Some(context) = &*context.borrow() else {
                    return;
                };
                while let Ok(request) = context.requests.try_recv() {
                    match request {
                        Request::Read(reply) => {
                            let _ =
                                reply.send(read(&context.formats, hwnd).and_then(Reading::copied));
                        }
                        Request::Write(item, reply) => {
                            let _ = reply.send(write(&context.formats, hwnd, &item));
                        }
                        Request::WriteFiles(paths, reply) => {
                            let _ = reply.send(write_files(&context.formats, hwnd, &paths));
                        }
                    }
                }
            });
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: the window belongs to this thread.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: as above.
            unsafe {
                let _ = RemoveClipboardFormatListener(hwnd);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        // SAFETY: the default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

/// The clipboard, open until this is dropped.
struct Open;

impl Open {
    fn new(hwnd: HWND) -> Option<Self> {
        for _ in 0..OPEN_TRIES {
            // SAFETY: the window belongs to this thread.
            if unsafe { OpenClipboard(Some(hwnd)) }.is_ok() {
                return Some(Self);
            }
            std::thread::sleep(OPEN_GAP);
        }
        None
    }

    /// A format's bytes, or None when it is not there or larger than `limit`.
    fn data(&self, format: u32, limit: usize) -> Result<Option<Vec<u8>>, TooLarge> {
        // SAFETY: the clipboard is open; the handle stays valid until it closes, and the locked
        // memory is GlobalSize bytes long.
        unsafe {
            let Ok(handle) = GetClipboardData(format) else {
                return Ok(None);
            };
            let memory = HGLOBAL(handle.0);
            let size = GlobalSize(memory);
            if size > limit {
                return Err(TooLarge);
            }
            let pointer = GlobalLock(memory);
            if pointer.is_null() {
                return Ok(None);
            }
            let bytes = std::slice::from_raw_parts(pointer.cast::<u8>(), size).to_vec();
            let _ = GlobalUnlock(memory);
            Ok(Some(bytes))
        }
    }

    /// Whether a DWORD opt-out `format` leaves the copy free to share: absent or nonzero. One
    /// that is present but cannot be read keeps the copy private.
    fn allows(&self, format: u32) -> bool {
        if !available(format) {
            return true;
        }
        // GlobalSize may round the block up, so only the first four bytes are the value.
        self.data(format, 64)
            .ok()
            .flatten()
            .and_then(|value| Some(u32::from_le_bytes(value.get(..4)?.try_into().ok()?)))
            .is_some_and(|value| value != 0)
    }

    /// Puts `bytes` on the clipboard as `format`.
    fn set(&self, format: u32, bytes: &[u8]) -> Result<(), String> {
        let memory = global(bytes)?;
        // SAFETY: the clipboard owns the memory after a successful SetClipboardData; it is freed
        // here otherwise.
        unsafe {
            if let Err(error) = SetClipboardData(format, Some(HANDLE(memory.0))) {
                let _ = GlobalFree(Some(memory));
                return Err(format!("the clipboard refused format {format}: {error}"));
            }
        }
        Ok(())
    }
}

/// Movable memory holding `bytes`, which the caller hands on or frees.
fn global(bytes: &[u8]) -> Result<HGLOBAL, String> {
    // SAFETY: the memory is allocated, then filled within its size while locked.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))
            .map_err(|error| format!("could not allocate {} bytes: {error}", bytes.len()))?;
        let pointer = GlobalLock(memory);
        if pointer.is_null() {
            let _ = GlobalFree(Some(memory));
            return Err("could not lock clipboard memory".to_owned());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), pointer.cast::<u8>(), bytes.len());
        let _ = GlobalUnlock(memory);
        Ok(memory)
    }
}

/// `text` as CF_UNICODETEXT holds it: UTF-16 with CRLF line ends and a NUL.
fn wide_text(text: &str) -> Vec<u8> {
    text::to_crlf(text)
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

impl Drop for Open {
    fn drop(&mut self) {
        // SAFETY: this guard opened it.
        let _ = unsafe { CloseClipboard() };
    }
}

fn available(format: u32) -> bool {
    // SAFETY: plain query.
    unsafe { IsClipboardFormatAvailable(format) }.is_ok()
}

/// Data larger than a copy may be.
struct TooLarge;

/// What the clipboard holds, or None when it is ours or private.
fn read(formats: &Formats, hwnd: HWND) -> Option<Reading> {
    let Some(open) = Open::new(hwnd) else {
        warn!("another app kept the clipboard open; this copy is not shared");
        return None;
    };
    // Checked while open, so no other copy can take this one's place before the reads.
    if available(formats.marker)
        || available(formats.exclude)
        || [formats.history, formats.cloud]
            .into_iter()
            .any(|format| !open.allows(format))
    {
        return None;
    }
    let mut oversized = false;
    let mut fetch = |format: u32, limit: usize| {
        open.data(format, limit).unwrap_or_else(|TooLarge| {
            oversized = true;
            None
        })
    };
    let text = fetch(CF_UNICODETEXT.0.into(), 2 * MAX_CLIPBOARD_BYTES + 2)
        .and_then(|bytes| {
            let units: Vec<u16> = bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| u16::from_le_bytes(*pair))
                .collect();
            String::from_utf16(text::until_nul_wide(&units)).ok()
        })
        .map(|text| text::from_crlf(&text));
    let html = fetch(formats.html, MAX_CLIPBOARD_BYTES)
        .and_then(|bytes| html::from_cf_html(text::until_nul(&bytes)));
    let rtf = fetch(formats.rtf, MAX_CLIPBOARD_BYTES).map(|bytes| text::until_nul(&bytes).to_vec());
    // Screenshots offer a bitmap alone, which Windows also offers as CF_DIBV5 whatever its form.
    let png = fetch(formats.png, MAX_CLIPBOARD_BYTES);
    let dib = png
        .is_none()
        .then(|| fetch(CF_DIBV5.0.into(), MAX_DIB_BYTES))
        .flatten();
    // Converting a large bitmap takes a moment, which other apps should not wait for.
    drop(open);
    let png = match (png, dib) {
        (Some(png), _) => Some(image::checked_png(png)),
        (None, dib) => dib.map(|dib| image::png_from_dib(&dib)),
    }
    .and_then(|png| image::sent(png, &mut oversized));
    Some(Reading {
        item: ClipboardItem {
            text,
            html,
            rtf,
            png,
            files: None,
        },
        oversized,
        files: Vec::new(),
    })
}

fn write(formats: &Formats, hwnd: HWND, item: &ClipboardItem) -> Result<(), String> {
    let image = item
        .png
        .as_deref()
        .map(Image::received)
        .transpose()?
        .map(|(image, png)| (png, image.dibv5()));
    let open = Open::new(hwnd).ok_or("another app keeps the clipboard open")?;
    // SAFETY: the clipboard is open; emptying makes this window its owner.
    unsafe { EmptyClipboard() }
        .map_err(|error| format!("could not empty the clipboard: {error}"))?;
    // Richest first: an app that takes the first format it knows then keeps the formatting. A
    // copy with an image is about the image. Windows offers the bitmap as CF_DIB and CF_BITMAP
    // too.
    if let Some((png, dib)) = image {
        open.set(formats.png, &png)?;
        drop(png);
        open.set(CF_DIBV5.0.into(), &dib)?;
    }
    if let Some(rtf) = &item.rtf {
        let mut bytes = rtf.clone();
        bytes.push(0);
        open.set(formats.rtf, &bytes)?;
    }
    if let Some(document) = &item.html {
        let mut bytes = html::to_cf_html(document);
        bytes.push(0);
        open.set(formats.html, &bytes)?;
    }
    if let Some(text) = &item.text {
        open.set(CF_UNICODETEXT.0.into(), &wide_text(text))?;
    }
    open.set(formats.marker, &[0])
}

/// The files and folders the clipboard holds a copy of, or none.
pub fn copied_files() -> Vec<PathBuf> {
    let Some(open) = Open::new(HWND::default()) else {
        warn!("another app kept the clipboard open; no files were read from it");
        return Vec::new();
    };
    match open.data(CF_HDROP.0.into(), MAX_CLIPBOARD_BYTES) {
        Ok(Some(bytes)) => hdrop::paths(&bytes),
        Ok(None) => Vec::new(),
        Err(TooLarge) => {
            warn!("the clipboard lists more files than are sent at once");
            Vec::new()
        }
    }
}

/// Puts files on the clipboard as Explorer copies them, so a paste copies them.
fn write_files(formats: &Formats, hwnd: HWND, paths: &[PathBuf]) -> Result<(), String> {
    let open = Open::new(hwnd).ok_or("another app keeps the clipboard open")?;
    // SAFETY: the clipboard is open; emptying makes this window its owner.
    unsafe { EmptyClipboard() }
        .map_err(|error| format!("could not empty the clipboard: {error}"))?;
    open.set(CF_HDROP.0.into(), &hdrop::build(paths))?;
    open.set(formats.drop_effect, &DROPEFFECT_COPY.0.to_le_bytes())?;
    open.set(formats.marker, &[0])
}

/// Marks a received file as from the internet, as browsers do, so Windows warns before running
/// it. Folders carry no mark on Windows; the files in them do.
pub fn mark_received(path: &Path) -> io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    std::fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n")
}

pub fn free_space(folder: &Path) -> io::Result<u64> {
    let folder = windows_core::HSTRING::from(folder);
    let mut free = 0u64;
    // SAFETY: a NUL-terminated path and a valid out pointer.
    unsafe { GetDiskFreeSpaceExW(&folder, Some(&mut free), None, None) }
        .map_err(|error| io::Error::other(error.to_string()))?;
    Ok(free)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    /// The item a watcher reported.
    fn reported_item(reported: &Option<std::sync::Arc<Copied>>) -> ClipboardItem {
        match reported.as_deref() {
            Some(Copied::Item(item)) => item.clone(),
            other => panic!("reported {other:?}"),
        }
    }

    /// Runs on the machine's real clipboard, so only where nobody is using it: an SSH session's
    /// window station has a clipboard of its own.
    #[test]
    #[ignore = "uses the clipboard of the window station it runs in"]
    fn copies_by_other_apps_are_reported_and_ours_are_not() {
        let (changes, mut rx) = ClipboardChanges::new();
        let local = WindowsClipboard.open(changes).unwrap();
        let item = ClipboardItem {
            text: Some("Grüße\nzwei".into()),
            html: Some("<html><body><b>Grüße</b></body></html>".into()),
            rtf: Some(b"{\\rtf1\\ansi Gr\\'fc\\'dfe}".to_vec()),
            png: None,
            files: None,
        };
        local.write(&item, None).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(!rx.has_changed().unwrap(), "our own copy was reported");
        assert_eq!(local.read(), None, "what DeskStream wrote reads as its own");

        // Another app copies, here a second window that knows nothing of the marker.
        let other = std::thread::spawn(|| {
            let hwnd = create().unwrap();
            let open = Open::new(hwnd).unwrap();
            // SAFETY: the clipboard is open.
            unsafe { EmptyClipboard() }.unwrap();
            let formats = Formats::register();
            let text: Vec<u8> = "one\r\ntwo"
                .encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect();
            open.set(CF_UNICODETEXT.0.into(), &text).unwrap();
            let mut cf_html = html::to_cf_html("<html><body><i>two</i></body></html>");
            cf_html.push(0);
            open.set(formats.html, &cf_html).unwrap();
            drop(open);
            // SAFETY: made on this thread.
            unsafe { DestroyWindow(hwnd) }.unwrap();
        });
        other.join().unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            rx.has_changed().unwrap(),
            "another app's copy was not reported"
        );
        let reported = reported_item(&rx.borrow_and_update());
        assert_eq!(reported.text.as_deref(), Some("one\ntwo"));
        assert!(reported.html.as_deref().unwrap().contains("<i>two</i>"));
        let read = reported_item(&local.read().map(std::sync::Arc::new));
        assert_eq!(read.text.as_deref(), Some("one\ntwo"));

        // Our copy, read raw, is what Windows apps expect.
        local.write(&item, None).unwrap();
        let check = std::thread::spawn(|| {
            let hwnd = create().unwrap();
            let open = Open::new(hwnd).unwrap();
            let formats = Formats::register();
            let text = open
                .data(CF_UNICODETEXT.0.into(), 1 << 20)
                .ok()
                .flatten()
                .unwrap();
            let rtf = open.data(formats.rtf, 1 << 20).ok().flatten().unwrap();
            drop(open);
            // SAFETY: made on this thread.
            unsafe { DestroyWindow(hwnd) }.unwrap();
            (text, rtf)
        });
        let (text, rtf) = check.join().unwrap();
        let expected: Vec<u8> = "Grüße\r\nzwei"
            .encode_utf16()
            .chain([0])
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(&text[..expected.len()], expected);
        assert_eq!(text::until_nul(&rtf), item.rtf.unwrap());
        drop(local);
    }

    fn received_dir(name: &str) -> (PathBuf, [PathBuf; 2]) {
        let dir = std::env::temp_dir().join(format!("deskstream-{name}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Trip")).unwrap();
        std::fs::write(dir.join("notes.txt"), "hi").unwrap();
        let paths = [dir.join("Trip"), dir.join("notes.txt")];
        (dir, paths)
    }

    #[test]
    fn received_files_are_marked_as_from_the_internet() {
        let (dir, [folder, file]) = received_dir("marked");
        WindowsClipboard.mark_received(&folder).unwrap();
        WindowsClipboard.mark_received(&file).unwrap();
        // A file is marked as a part, then linked into place, which keeps the mark.
        let linked = dir.join("linked.txt");
        std::fs::hard_link(&file, &linked).unwrap();
        let zone = |path: &Path| {
            let mut stream = path.as_os_str().to_owned();
            stream.push(":Zone.Identifier");
            std::fs::read_to_string(stream)
        };
        assert!(zone(&file).unwrap().contains("ZoneId=3"));
        assert!(zone(&linked).unwrap().contains("ZoneId=3"));
        assert!(zone(&folder).is_err(), "a folder was marked");
        assert!(WindowsClipboard.free_space(&dir).unwrap() > 0);
        assert!(WindowsClipboard.free_space(&dir.join("missing")).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    #[ignore = "uses the clipboard of the window station it runs in"]
    fn received_files_are_put_on_the_clipboard_as_explorer_copies_them() {
        let (dir, paths) = received_dir("written");
        let (changes, rx) = ClipboardChanges::new();
        let local = WindowsClipboard.open(changes).unwrap();
        local.write_files(&paths).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(!rx.has_changed().unwrap(), "our own copy was reported");
        assert_eq!(local.read(), None, "what DeskStream wrote reads as its own");
        assert_eq!(copied_files(), paths);
        let effect = std::thread::spawn(|| {
            let hwnd = create().unwrap();
            let open = Open::new(hwnd).unwrap();
            let effect = open
                .data(Formats::register().drop_effect, 16)
                .ok()
                .flatten()
                .unwrap();
            drop(open);
            // SAFETY: made on this thread.
            unsafe { DestroyWindow(hwnd) }.unwrap();
            effect
        })
        .join()
        .unwrap();
        assert_eq!(effect[..4], DROPEFFECT_COPY.0.to_le_bytes());
        drop(local);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Formats another app adds to its copy, as `(format, bytes)`.
    type Extra = fn(&Formats) -> Vec<(u32, Vec<u8>)>;

    /// Copies `text`, if any, as another app would, with `extra` formats.
    fn copy_as_other_app(text: Option<&str>, extra: Extra) {
        let text: Option<Vec<u8>> = text.map(|text| {
            text.encode_utf16()
                .chain([0])
                .flat_map(u16::to_le_bytes)
                .collect()
        });
        std::thread::spawn(move || {
            let hwnd = create().unwrap();
            let open = Open::new(hwnd).unwrap();
            // SAFETY: the clipboard is open.
            unsafe { EmptyClipboard() }.unwrap();
            if let Some(text) = text {
                open.set(CF_UNICODETEXT.0.into(), &text).unwrap();
            }
            for (format, bytes) in extra(&Formats::register()) {
                open.set(format, &bytes).unwrap();
            }
            drop(open);
            // SAFETY: made on this thread.
            unsafe { DestroyWindow(hwnd) }.unwrap();
        })
        .join()
        .unwrap();
    }

    #[test]
    #[ignore = "uses the clipboard of the window station it runs in"]
    fn copies_marked_private_are_not_reported() {
        let (changes, mut rx) = ClipboardChanges::new();
        let local = WindowsClipboard.open(changes).unwrap();
        let private: [Extra; 4] = [
            |formats| vec![(formats.exclude, vec![])],
            |formats| vec![(formats.history, vec![0; 4])],
            // A block longer than its DWORD, as GlobalSize may report.
            |formats| vec![(formats.cloud, vec![0; 8])],
            // Present but not a DWORD: kept private rather than guessed at.
            |formats| vec![(formats.history, vec![1])],
        ];
        for extra in private {
            copy_as_other_app(Some("a password"), extra);
            std::thread::sleep(Duration::from_millis(300));
            assert!(!rx.has_changed().unwrap(), "a private copy was reported");
            assert_eq!(local.read(), None);
        }
        copy_as_other_app(Some("shareable"), |formats| {
            vec![
                (formats.history, 1u32.to_le_bytes().to_vec()),
                (formats.cloud, vec![1, 0, 0, 0, 0, 0, 0, 0]),
            ]
        });
        std::thread::sleep(Duration::from_millis(300));
        let reported = reported_item(&rx.borrow_and_update());
        assert_eq!(reported.text.as_deref(), Some("shareable"));
        drop(local);
    }

    #[test]
    #[ignore = "uses the clipboard of the window station it runs in"]
    fn a_copy_too_large_to_share_is_reported_as_such() {
        let (changes, mut rx) = ClipboardChanges::new();
        let local = WindowsClipboard.open(changes).unwrap();
        copy_as_other_app(None, |formats| {
            vec![(formats.rtf, vec![b'a'; MAX_CLIPBOARD_BYTES + 1])]
        });
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(rx.borrow_and_update().as_deref(), Some(&Copied::TooLarge));

        copy_as_other_app(None, |formats| {
            vec![(formats.png, crate::image::tests::too_wide())]
        });
        std::thread::sleep(Duration::from_millis(300));
        assert!(rx.has_changed().unwrap(), "the image was not reported");
        assert_eq!(rx.borrow_and_update().as_deref(), Some(&Copied::TooLarge));
        drop(local);
    }

    #[test]
    #[ignore = "uses the clipboard of the window station it runs in"]
    fn a_bitmap_goes_as_png_and_an_image_comes_as_a_bitmap_too() {
        use windows::Win32::System::Ole::CF_DIB;
        let (changes, mut rx) = ClipboardChanges::new();
        let local = WindowsClipboard.open(changes).unwrap();

        // A screenshot: a bitmap alone, 2 by 1, red then blue, bottom-up 24-bit.
        copy_as_other_app(None, |_| {
            let mut dib = Vec::new();
            for value in [40u32, 2, 1] {
                dib.extend(value.to_le_bytes());
            }
            dib.extend([1, 0, 24, 0]);
            dib.extend([0; 24]);
            dib.extend([0, 0, 255, 255, 0, 0, 0, 0]);
            vec![(CF_DIB.0.into(), dib)]
        });
        std::thread::sleep(Duration::from_millis(300));
        let reported = reported_item(&rx.borrow_and_update());
        let image = Image::from_png(&reported.png.unwrap()).unwrap();
        assert_eq!((image.width(), image.height()), (2, 1));
        assert_eq!(image.rgba(), [255, 0, 0, 255, 0, 0, 255, 255]);

        // The other machine's image, half transparent, lands as PNG, encoded here, and as a bitmap.
        let mut png = Vec::new();
        let mut encoder = png::Encoder::new(&mut png, 1, 2);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&[0, 255, 0, 128, 10, 20, 30, 255])
            .unwrap();
        writer.finish().unwrap();
        let item = ClipboardItem {
            png: Some(png),
            ..ClipboardItem::default()
        };
        local.write(&item, None).unwrap();
        let check_written = || {
            std::thread::spawn(|| {
                let hwnd = create().unwrap();
                let open = Open::new(hwnd).unwrap();
                let formats = Formats::register();
                let png = open.data(formats.png, 1 << 20).ok().flatten().unwrap();
                let dib = open
                    .data(CF_DIBV5.0.into(), 1 << 20)
                    .ok()
                    .flatten()
                    .unwrap();
                // Apps that ask for the older form get it too.
                assert!(available(CF_DIB.0.into()));
                drop(open);
                // SAFETY: made on this thread.
                unsafe { DestroyWindow(hwnd) }.unwrap();
                (png, dib)
            })
            .join()
            .unwrap()
        };
        let (written, dib) = check_written();
        let pixels = [0, 255, 0, 128, 10, 20, 30, 255];
        assert_eq!(Image::from_png(&written).unwrap().rgba(), pixels);
        assert_eq!(Image::from_dib(&dib).unwrap().rgba(), pixels);

        // Bytes that do not decode are refused, and what was there stays.
        let broken = ClipboardItem {
            png: Some(b"not an image".to_vec()),
            text: Some("beside it".to_owned()),
            ..ClipboardItem::default()
        };
        assert!(local.write(&broken, None).is_err());
        let (written, _) = check_written();
        assert_eq!(Image::from_png(&written).unwrap().rgba(), pixels);
        drop(local);
    }

    #[test]
    #[ignore = "uses the clipboard of the window station it runs in"]
    fn an_image_copied_by_a_windows_app_reads() {
        let (changes, mut rx) = ClipboardChanges::new();
        let local = WindowsClipboard.open(changes).unwrap();
        // .NET puts a GDI bitmap, from which Windows makes the device-independent forms.
        let script = "Add-Type -AssemblyName System.Windows.Forms, System.Drawing; \
            $b = New-Object Drawing.Bitmap 3, 2; \
            [Drawing.Graphics]::FromImage($b).Clear([Drawing.Color]::White); \
            $b.SetPixel(0, 0, [Drawing.Color]::Red); \
            $b.SetPixel(2, 1, [Drawing.Color]::Blue); \
            [Windows.Forms.Clipboard]::SetImage($b)";
        let status = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Sta", "-Command", script])
            .status()
            .unwrap();
        assert!(status.success());
        std::thread::sleep(Duration::from_millis(300));
        let reported = reported_item(&rx.borrow_and_update());
        let image = Image::from_png(&reported.png.unwrap()).unwrap();
        assert_eq!((image.width(), image.height()), (3, 2));
        let (red, white, blue) = ([255, 0, 0, 255], [255; 4], [0, 0, 255, 255]);
        assert_eq!(
            image.rgba(),
            [red, white, white, white, white, blue].concat()
        );
        drop(local);
    }

    #[test]
    #[ignore = "uses the clipboard of the window station it runs in"]
    fn text_copied_by_a_dotnet_app_reads() {
        let (changes, mut rx) = ClipboardChanges::new();
        let local = WindowsClipboard.open(changes).unwrap();
        let script = "Add-Type -AssemblyName System.Windows.Forms; \
            [Windows.Forms.Clipboard]::SetText('from dotnet')";
        let status = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Sta", "-Command", script])
            .status()
            .unwrap();
        assert!(status.success());
        std::thread::sleep(Duration::from_millis(300));
        let reported = reported_item(&rx.borrow_and_update());
        assert_eq!(reported.text.as_deref(), Some("from dotnet"));
        drop(local);
    }
}
