//! Files copied on the other machine, put on the clipboard as virtual files: Explorer pastes them
//! by reading each across as it goes, so nothing crosses until it is pasted. OLE serves a paste on
//! the thread that offered it, and each read waits on the network, so offers live on a thread of
//! their own and the watcher never waits on a paste.

use std::cell::RefCell;
use std::ffi::c_void;
use std::io::{self, Read};
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};

use deskstream_net::RemoteFiles;
use deskstream_proto::share::FileEntry;
use tracing::{info, warn};
use windows::Win32::Foundation::{
    DV_E_DVASPECT, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED, E_NOTIMPL, E_OUTOFMEMORY, E_POINTER,
    E_UNEXPECTED, HWND, LPARAM, LRESULT, OLE_E_ADVISENOTSUPPORTED, S_FALSE, S_OK,
    STG_E_ACCESSDENIED, STG_E_FILENOTFOUND, STG_E_INVALIDFUNCTION, STG_E_INVALIDPOINTER,
    STG_E_READFAULT, WPARAM,
};
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows::Win32::System::Com::{
    DATADIR_GET, DVASPECT_CONTENT, FORMATETC, IAdviseSink, IBindCtx, IDataObject, IDataObject_Impl,
    IEnumFORMATETC, IEnumSTATDATA, ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE,
    STATFLAG, STATSTG, STGC, STGM_READ, STGMEDIUM, STGMEDIUM_0, STGTY_STREAM, STREAM_SEEK,
    STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET, TYMED, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::Ole::{
    CF_UNICODETEXT, DROPEFFECT_COPY, OleInitialize, OleSetClipboard, OleUninitialize,
};
use windows::Win32::UI::Shell::{
    FD_ATTRIBUTES, FD_FILESIZE, FD_PROGRESSUI, FD_UNICODE, FILEDESCRIPTORW,
    IDataObjectAsyncCapability, IDataObjectAsyncCapability_Impl, SHCreateStdEnumFmtEtc,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DefWindowProcW, DestroyWindow, PostQuitMessage, WM_CLOSE, WM_DESTROY,
};
use windows_core::{BOOL, HRESULT, Interface, Ref, implement, w};

use super::{Formats, WM_REQUEST, Window, global, message_window, pump, wide_text};

/// The most a copy to another stream reads at once.
const COPY_CHUNK: usize = 1 << 20;

/// Files to put on the clipboard, with the copy's text beside them.
pub(super) struct Offer {
    pub text: Option<String>,
    pub files: Arc<dyn RemoteFiles>,
    pub reply: mpsc::Sender<Result<(), String>>,
}

struct Context {
    requests: mpsc::Receiver<Offer>,
    formats: Formats,
    /// The last offer put on the clipboard, which may since have been replaced.
    current: Option<IDataObject>,
}

thread_local! {
    static CONTEXT: RefCell<Option<Context>> = const { RefCell::new(None) };
}

pub(super) fn run(requests: mpsc::Receiver<Offer>, ready: &mpsc::Sender<Result<Window, String>>) {
    // SAFETY: once on this thread, undone as it ends.
    if let Err(error) = unsafe { OleInitialize(None) } {
        let _ = ready.send(Err(format!("could not start OLE: {error}")));
        return;
    }
    match message_window(w!("deskstream.files"), Some(window_proc)) {
        Ok(window) => {
            CONTEXT.with(|context| {
                *context.borrow_mut() = Some(Context {
                    requests,
                    formats: Formats::register(),
                    current: None,
                });
            });
            let _ = ready.send(Ok(Window::of(window)));
            pump();
            let current = CONTEXT
                .with(|context| context.borrow_mut().take())
                .and_then(|context| context.current);
            // Nothing could serve its files any more.
            if let Some(current) = current
                && is_current(&current)
                // SAFETY: on the thread OLE was started on.
                && let Err(error) = unsafe { OleSetClipboard(None::<&IDataObject>) }
            {
                warn!(%error, "could not take the other machine's files off the clipboard");
            }
        }
        Err(reason) => {
            let _ = ready.send(Err(reason));
        }
    }
    // SAFETY: started above.
    unsafe { OleUninitialize() };
}

/// Whether `offer` is still on the clipboard. The windows crate's wrapper reads S_FALSE, which
/// means it is not, as success.
fn is_current(offer: &IDataObject) -> bool {
    windows_core::link!("ole32.dll" "system" fn OleIsCurrentClipboard(pdataobj : *mut c_void) -> HRESULT);
    // SAFETY: a live data object, on the thread that put it there.
    unsafe { OleIsCurrentClipboard(offer.as_raw()) == S_OK }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_REQUEST => {
            // Taken one at a time, so OLE never runs while the context is borrowed.
            while let Some((offer, formats)) = CONTEXT.with(|context| {
                let context = context.borrow();
                let context = context.as_ref()?;
                Some((context.requests.try_recv().ok()?, context.formats))
            }) {
                let reply = offer.reply.clone();
                let result = put(formats, offer).map(|object| {
                    CONTEXT.with(|context| {
                        if let Some(context) = &mut *context.borrow_mut() {
                            context.current = Some(object);
                        }
                    });
                });
                let _ = reply.send(result);
            }
            LRESULT(0)
        }
        WM_CLOSE => {
            // SAFETY: the window belongs to this thread.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            // SAFETY: as above.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: the default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn put(formats: Formats, offer: Offer) -> Result<IDataObject, String> {
    let (descriptor, contents) = descriptor(offer.files.entries());
    let object: IDataObject = VirtualFiles {
        formats,
        descriptor,
        contents,
        text: offer.text.as_deref().map(wide_text),
        files: offer.files,
        pastes: AtomicU32::new(0),
    }
    .into();
    // SAFETY: on the thread OLE was started on, which keeps pumping messages for it.
    unsafe { OleSetClipboard(&object) }
        .map_err(|error| format!("could not offer the files: {error}"))?;
    Ok(object)
}

/// The FILEGROUPDESCRIPTORW for `entries`, and for each descriptor in it the file's index in the
/// copy and its size, or None for a folder. A path Explorer could not take whole is left out.
fn descriptor(entries: &[FileEntry]) -> (Vec<u8>, Vec<Option<(u32, u64)>>) {
    let mut bytes = vec![0; 4];
    let mut contents = Vec::new();
    let mut skipped = 0usize;
    for (index, entry) in (0u32..).zip(entries) {
        let Some(names) = entry.names() else {
            continue;
        };
        let names: Vec<String> = names.into_iter().map(deskstream_net::file_name).collect();
        let path: Vec<u16> = names.join("\\").encode_utf16().collect();
        let mut name = [0u16; 260];
        // The path and its NUL must fit in MAX_PATH.
        if path.len() >= name.len() {
            skipped += 1;
            continue;
        }
        name[..path.len()].copy_from_slice(&path);
        let descriptor = FILEDESCRIPTORW {
            dwFlags: (FD_ATTRIBUTES.0 | FD_FILESIZE.0 | FD_PROGRESSUI.0 | FD_UNICODE.0) as u32,
            dwFileAttributes: if entry.folder {
                FILE_ATTRIBUTE_DIRECTORY.0
            } else {
                FILE_ATTRIBUTE_NORMAL.0
            },
            nFileSizeHigh: (entry.size >> 32) as u32,
            nFileSizeLow: entry.size as u32,
            cFileName: name,
            ..Default::default()
        };
        // SAFETY: a packed struct of plain data, read as the bytes it is.
        bytes.extend_from_slice(unsafe {
            std::slice::from_raw_parts(
                (&raw const descriptor).cast::<u8>(),
                size_of::<FILEDESCRIPTORW>(),
            )
        });
        contents.push((!entry.folder).then_some((index, entry.size)));
    }
    let count = u32::try_from(contents.len()).unwrap_or(u32::MAX);
    bytes[..4].copy_from_slice(&count.to_le_bytes());
    if skipped > 0 {
        info!(
            skipped,
            "paths too long for Explorer are left out of a paste"
        );
    }
    (bytes, contents)
}

#[implement(IDataObject, IDataObjectAsyncCapability)]
struct VirtualFiles {
    formats: Formats,
    descriptor: Vec<u8>,
    contents: Vec<Option<(u32, u64)>>,
    /// UTF-16 with CRLF line ends and a NUL.
    text: Option<Vec<u8>>,
    files: Arc<dyn RemoteFiles>,
    /// How many pastes are reading the files in the background.
    pastes: AtomicU32,
}

impl VirtualFiles {
    /// The formats offered, richest first, with the medium each comes in.
    fn offered(&self) -> Vec<(u32, TYMED)> {
        let formats = &self.formats;
        let mut offered = vec![
            (formats.descriptor, TYMED_HGLOBAL),
            (formats.contents, TYMED_ISTREAM),
            (formats.drop_effect, TYMED_HGLOBAL),
            (formats.marker, TYMED_HGLOBAL),
        ];
        if self.text.is_some() {
            offered.push((CF_UNICODETEXT.0.into(), TYMED_HGLOBAL));
        }
        offered
    }

    /// The file a FILECONTENTS request's `lindex` names: its index in the copy and its size.
    fn file_at(&self, lindex: i32) -> Option<(u32, u64)> {
        usize::try_from(lindex)
            .ok()
            .and_then(|at| self.contents.get(at).copied().flatten())
    }

    /// `format` when it is one this offers, in a medium it offers it in.
    fn check<'a>(&self, format: *const FORMATETC) -> Result<&'a FORMATETC, HRESULT> {
        // SAFETY: COM passes a valid FORMATETC or null, alive for the call.
        let format = unsafe { format.as_ref() }.ok_or(E_POINTER)?;
        if format.dwAspect != DVASPECT_CONTENT.0 {
            return Err(DV_E_DVASPECT);
        }
        let asked = u32::from(format.cfFormat);
        let (_, tymed) = self
            .offered()
            .into_iter()
            .find(|(offered, _)| *offered == asked)
            .ok_or(DV_E_FORMATETC)?;
        if format.tymed & tymed.0 as u32 == 0 {
            return Err(DV_E_TYMED);
        }
        if asked == self.formats.contents && self.file_at(format.lindex).is_none() {
            return Err(DV_E_LINDEX);
        }
        Ok(format)
    }
}

/// Without this the shell copies on the thread that asked for the paste, and a folder's window
/// takes no input until the last byte has crossed.
impl IDataObjectAsyncCapability_Impl for VirtualFiles_Impl {
    fn SetAsyncMode(&self, _: BOOL) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn GetAsyncMode(&self) -> windows_core::Result<BOOL> {
        Ok(true.into())
    }

    fn StartOperation(&self, _: Ref<IBindCtx>) -> windows_core::Result<()> {
        self.pastes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn InOperation(&self) -> windows_core::Result<BOOL> {
        Ok((self.pastes.load(Ordering::Relaxed) > 0).into())
    }

    fn EndOperation(&self, _: HRESULT, _: Ref<IBindCtx>, _: u32) -> windows_core::Result<()> {
        // Another app calls this, so an end without a start must not wrap.
        self.pastes
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |pastes| {
                pastes.checked_sub(1)
            })
            .map(|_| ())
            .map_err(|_| E_UNEXPECTED.into())
    }
}

impl IDataObject_Impl for VirtualFiles_Impl {
    fn GetData(&self, format: *const FORMATETC) -> windows_core::Result<STGMEDIUM> {
        let format = self.check(format)?;
        let asked = u32::from(format.cfFormat);
        if asked == self.formats.contents {
            let (index, size) = self.file_at(format.lindex).ok_or(DV_E_LINDEX)?;
            let stream: IStream = RemoteStream {
                files: self.files.clone(),
                index,
                size,
                position: Mutex::new(Position {
                    at: 0,
                    reader: None,
                }),
            }
            .into();
            return Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: ManuallyDrop::new(Some(stream)),
                },
                pUnkForRelease: ManuallyDrop::new(None),
            });
        }
        let effect = DROPEFFECT_COPY.0.to_le_bytes();
        let bytes: &[u8] = if asked == self.formats.descriptor {
            &self.descriptor
        } else if asked == self.formats.drop_effect {
            &effect
        } else if asked == self.formats.marker {
            &[0]
        } else {
            self.text.as_deref().unwrap_or_default()
        };
        let memory = global(bytes).map_err(|_| E_OUTOFMEMORY)?;
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: memory },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, format: *const FORMATETC) -> HRESULT {
        self.check(format).map_or_else(|error| error, |_| S_OK)
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, _: *mut FORMATETC) -> HRESULT {
        E_NOTIMPL
    }

    fn SetData(
        &self,
        _: *const FORMATETC,
        _: *const STGMEDIUM,
        _: BOOL,
    ) -> windows_core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, direction: u32) -> windows_core::Result<IEnumFORMATETC> {
        if direction != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let formats: Vec<FORMATETC> = self
            .offered()
            .into_iter()
            .map(|(format, tymed)| FORMATETC {
                // Registered formats are below 0x10000.
                cfFormat: format as u16,
                ptd: std::ptr::null_mut(),
                dwAspect: DVASPECT_CONTENT.0,
                lindex: -1,
                tymed: tymed.0 as u32,
            })
            .collect();
        // SAFETY: the enumerator copies the formats.
        unsafe { SHCreateStdEnumFmtEtc(&formats) }
    }

    fn DAdvise(
        &self,
        _: *const FORMATETC,
        _: u32,
        _: Ref<IAdviseSink>,
    ) -> windows_core::Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> windows_core::Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> windows_core::Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

/// One of the other machine's files, read across from wherever the paste seeks to.
#[implement(IStream)]
struct RemoteStream {
    files: Arc<dyn RemoteFiles>,
    index: u32,
    size: u64,
    position: Mutex<Position>,
}

struct Position {
    at: u64,
    /// Open from `at` on, until a seek moves away from it.
    reader: Option<Box<dyn Read + Send>>,
}

impl RemoteStream {
    /// Fills `buffer` from where the stream is, short only at its end; how many bytes it read.
    fn fill(&self, buffer: &mut [u8]) -> Result<usize, HRESULT> {
        let mut position = self.position.lock().unwrap_or_else(PoisonError::into_inner);
        let Position { at, reader } = &mut *position;
        let left = usize::try_from(self.size.saturating_sub(*at)).unwrap_or(usize::MAX);
        let want = buffer.len().min(left);
        let mut done = 0;
        while done < want {
            let source = reader.get_or_insert_with(|| self.files.open(self.index, *at));
            match source.read(&mut buffer[done..want]) {
                Ok(0) => {
                    *reader = None;
                    warn!("a pasted file ended before its size");
                    return Err(STG_E_READFAULT);
                }
                Ok(read) => {
                    done += read;
                    *at += read as u64;
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    *reader = None;
                    return Err(read_failed(&error));
                }
            }
        }
        // Whole only once the other side ended it cleanly, which an empty file needs asking.
        if *at == self.size {
            let source = reader.get_or_insert_with(|| self.files.open(self.index, *at));
            loop {
                match source.read(&mut [0]) {
                    Ok(0) => break,
                    Ok(_) => {
                        *reader = None;
                        warn!("a pasted file came longer than listed");
                        return Err(STG_E_READFAULT);
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(error) => {
                        *reader = None;
                        return Err(read_failed(&error));
                    }
                }
            }
        }
        Ok(done)
    }
}

fn read_failed(error: &io::Error) -> HRESULT {
    warn!(kind = ?error.kind(), "a pasted file could not be read");
    if error.kind() == io::ErrorKind::NotFound {
        STG_E_FILENOTFOUND
    } else {
        STG_E_READFAULT
    }
}

impl ISequentialStream_Impl for RemoteStream_Impl {
    fn Read(&self, pv: *mut c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        if pv.is_null() {
            return STG_E_INVALIDPOINTER;
        }
        // SAFETY: COM hands a buffer of `cb` bytes, cleared here so it may be read as a slice.
        let buffer = unsafe {
            std::ptr::write_bytes(pv.cast::<u8>(), 0, cb as usize);
            std::slice::from_raw_parts_mut(pv.cast::<u8>(), cb as usize)
        };
        let (read, result) = match self.fill(buffer) {
            Ok(read) if read == buffer.len() => (read, S_OK),
            Ok(read) => (read, S_FALSE),
            Err(error) => (0, error),
        };
        if !pcbread.is_null() {
            // SAFETY: non-null, so where COM wants the count.
            unsafe { *pcbread = read as u32 };
        }
        result
    }

    fn Write(&self, _: *const c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for RemoteStream_Impl {
    fn Seek(
        &self,
        distance: i64,
        origin: STREAM_SEEK,
        moved: *mut u64,
    ) -> windows_core::Result<()> {
        let mut position = self.position.lock().unwrap_or_else(PoisonError::into_inner);
        let base = match origin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => position.at,
            STREAM_SEEK_END => self.size,
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        let to = base
            .checked_add_signed(distance)
            .ok_or(STG_E_INVALIDFUNCTION)?;
        if to != position.at {
            position.at = to;
            position.reader = None;
        }
        if !moved.is_null() {
            // SAFETY: non-null, so where COM wants the new position.
            unsafe { *moved = to };
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> windows_core::Result<()> {
        Err(STG_E_ACCESSDENIED.into())
    }

    fn CopyTo(
        &self,
        target: Ref<IStream>,
        cb: u64,
        pcbread: *mut u64,
        pcbwritten: *mut u64,
    ) -> windows_core::Result<()> {
        let target = target.ok()?;
        let mut buffer = vec![0; COPY_CHUNK];
        let (mut read, mut written) = (0u64, 0u64);
        while read < cb {
            let want = usize::try_from(cb - read).map_or(COPY_CHUNK, |left| left.min(COPY_CHUNK));
            let filled = self.fill(&mut buffer[..want])?;
            if filled == 0 {
                break;
            }
            read += filled as u64;
            let mut wrote = 0u32;
            // SAFETY: `filled` bytes of the buffer are valid for the call.
            unsafe { target.Write(buffer.as_ptr().cast(), filled as u32, Some(&mut wrote)) }
                .ok()?;
            written += u64::from(wrote);
        }
        // SAFETY: each is null or where COM wants the count.
        unsafe {
            if !pcbread.is_null() {
                *pcbread = read;
            }
            if !pcbwritten.is_null() {
                *pcbwritten = written;
            }
        }
        Ok(())
    }

    fn Commit(&self, _: &STGC) -> windows_core::Result<()> {
        Ok(())
    }

    fn Revert(&self) -> windows_core::Result<()> {
        Ok(())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> windows_core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> windows_core::Result<()> {
        Err(STG_E_INVALIDFUNCTION.into())
    }

    fn Stat(&self, stat: *mut STATSTG, _: &STATFLAG) -> windows_core::Result<()> {
        // SAFETY: COM passes where the description goes, or null.
        let stat = unsafe { stat.as_mut() }.ok_or(STG_E_INVALIDPOINTER)?;
        *stat = STATSTG {
            r#type: STGTY_STREAM.0 as u32,
            cbSize: self.size,
            grfMode: STGM_READ,
            ..Default::default()
        };
        Ok(())
    }

    fn Clone(&self) -> windows_core::Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::path::Path;
    use std::process::Child;
    use std::sync::atomic::{AtomicBool, AtomicU64};
    use std::time::{Duration, Instant};

    use deskstream_net::{Clipboard, ClipboardChanges};
    use deskstream_proto::share::ClipboardItem;
    use windows::Win32::System::DataExchange::IsClipboardFormatAvailable;
    use windows::Win32::System::Ole::{OleGetClipboard, ReleaseStgMedium};
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW};

    use super::*;
    use crate::win::WindowsClipboard;

    /// Where [`paste_where_another_test_says`] pastes.
    const PASTE_INTO: &str = "DESKSTREAM_PASTE_INTO";

    /// Made in the folder once the call that pastes has returned.
    const RETURNED: &str = "paste-returned";

    /// Runs [`paste_where_another_test_says`] in another process.
    fn paste_into(folder: &Path) -> Child {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--ignored", "--exact", "--test-threads=1"])
            .arg("win::files::tests::paste_where_another_test_says")
            .env(PASTE_INTO, folder)
            .spawn()
            .unwrap()
    }

    /// Pastes the clipboard into the folder `PASTE_INTO` names through the folder's drop target,
    /// as Explorer does, for a test that needs the paste in another process, and waits for what
    /// the shell copies in the background. Without it, does nothing.
    #[test]
    #[ignore = "run by another test"]
    fn paste_where_another_test_says() {
        use windows::Win32::Foundation::POINTL;
        use windows::Win32::System::Ole::IDropTarget;
        use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;
        use windows::Win32::UI::Shell::{BHID_SFUIObject, IShellItem, SHCreateItemFromParsingName};
        use windows_core::HSTRING;

        let Some(folder) = std::env::var_os(PASTE_INTO) else {
            return;
        };
        // SAFETY: OLE started and stopped on this thread, with the objects released between.
        unsafe {
            OleInitialize(None).unwrap();
            let object = OleGetClipboard().unwrap();
            let item: IShellItem =
                SHCreateItemFromParsingName(&HSTRING::from(folder.as_os_str()), None).unwrap();
            let target: IDropTarget = item.BindToHandler(None, &BHID_SFUIObject).unwrap();
            let mut effect = DROPEFFECT_COPY;
            let keys = MODIFIERKEYS_FLAGS(0);
            target
                .DragEnter(&object, keys, POINTL::default(), &mut effect)
                .unwrap();
            target
                .Drop(&object, keys, POINTL::default(), &mut effect)
                .unwrap();
            assert_eq!(effect, DROPEFFECT_COPY);
            std::fs::write(Path::new(&folder).join(RETURNED), []).unwrap();
            let background: IDataObjectAsyncCapability = object.cast().unwrap();
            let returned = Instant::now();
            while background.InOperation().unwrap().as_bool() {
                assert!(
                    returned.elapsed() < Duration::from_secs(30),
                    "the shell never ended the paste"
                );
                let mut message = MSG::default();
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&message);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            drop((background, target, item, object));
            OleUninitialize();
        }
    }

    /// Files held in memory, as the other machine would serve them, and those opened from their
    /// start, in order.
    struct Memory(Vec<FileEntry>, Vec<Vec<u8>>, Arc<Mutex<Vec<u32>>>);

    impl RemoteFiles for Memory {
        fn entries(&self) -> &[FileEntry] {
            &self.0
        }

        fn open(&self, index: u32, offset: u64) -> Box<dyn Read + Send> {
            if offset == 0 {
                self.2.lock().unwrap().push(index);
            }
            let bytes = self.1[index as usize][offset as usize..].to_vec();
            Box::new(io::Cursor::new(bytes))
        }
    }

    fn patterned(len: usize) -> Vec<u8> {
        (0..len).map(|at| (at * 7 % 251) as u8).collect()
    }

    fn entry(path: &str, size: usize, folder: bool) -> FileEntry {
        FileEntry {
            path: path.to_owned(),
            size: size as u64,
            folder,
            modified: None,
        }
    }

    fn asking(format: u32, lindex: i32, tymed: TYMED) -> FORMATETC {
        FORMATETC {
            cfFormat: format as u16,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex,
            tymed: tymed.0 as u32,
        }
    }

    fn read_stream(stream: &IStream) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut buffer = vec![0u8; 100_000];
        loop {
            let mut read = 0u32;
            // SAFETY: the buffer is as long as said.
            unsafe {
                stream.Read(
                    buffer.as_mut_ptr().cast(),
                    buffer.len() as u32,
                    Some(&mut read),
                )
            }
            .ok()
            .unwrap();
            bytes.extend_from_slice(&buffer[..read as usize]);
            if (read as usize) < buffer.len() {
                return bytes;
            }
        }
    }

    /// The second file from byte 1000, read through OLE as a paste that seeks would.
    fn read_from_1000() -> Vec<u8> {
        std::thread::spawn(|| {
            // SAFETY: a test thread of its own, which reads through OLE and stops it again.
            unsafe {
                OleInitialize(None).unwrap();
                let contents = Formats::register().contents;
                let object = OleGetClipboard().unwrap();
                let mut medium = object.GetData(&asking(contents, 1, TYMED_ISTREAM)).unwrap();
                let stream = (*medium.u.pstm).clone().unwrap();
                stream.Seek(1000, STREAM_SEEK_SET, None).unwrap();
                let tail = read_stream(&stream);
                drop(stream);
                ReleaseStgMedium(&mut medium);
                drop(object);
                OleUninitialize();
                tail
            }
        })
        .join()
        .unwrap()
    }

    #[test]
    #[ignore = "uses the clipboard of the window station it runs in"]
    fn files_from_the_other_machine_paste_in_explorer() {
        let (changes, rx) = ClipboardChanges::new();
        let local = WindowsClipboard.open(changes).unwrap();
        let photo = patterned(300_000);
        let notes = patterned(1000);
        let item = ClipboardItem {
            text: Some("Photos\nnotes.txt".to_owned()),
            ..ClipboardItem::default()
        };
        let mut listed = vec![
            entry("Photos", 0, true),
            entry("Photos/a.bin", photo.len(), false),
            entry("Photos/odd:name?.txt", 5, false),
            entry("empty.txt", 0, false),
            entry("notes.txt", notes.len(), false),
        ];
        let mut served = vec![
            Vec::new(),
            photo.clone(),
            b"hello".to_vec(),
            Vec::new(),
            notes.clone(),
        ];
        // Many small ones, some in a folder between the others.
        listed.push(entry("Notes", 0, true));
        served.push(Vec::new());
        for at in 0..60 {
            let folder = if at < 30 { "Notes/" } else { "" };
            listed.push(entry(&format!("{folder}{at:02}.txt"), 100 + at, false));
            served.push(patterned(100 + at));
        }
        let files: Vec<u32> = (0u32..)
            .zip(&listed)
            .filter(|(_, entry)| !entry.folder && entry.size > 0)
            .map(|(index, _)| index)
            .collect();
        let opened = Arc::new(Mutex::new(Vec::new()));
        local
            .write(
                &item,
                Some(Arc::new(Memory(listed, served, Arc::clone(&opened)))),
            )
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(!rx.has_changed().unwrap(), "the offer was reported back");
        assert_eq!(local.read(), None, "the offer reads as DeskStream's own");

        assert_eq!(read_from_1000(), photo[1000..]);

        // Explorer's own paste, from another process as Ctrl+V in a folder does it.
        let folder = tempfile::tempdir().unwrap();
        let status = paste_into(folder.path()).wait().unwrap();
        assert!(status.success());
        let read = |path: &str| std::fs::read(folder.path().join(path)).unwrap();
        assert_eq!(read("Photos\\a.bin"), photo);
        assert_eq!(read("Photos\\odd_name_.txt"), b"hello");
        assert_eq!(read("empty.txt"), b"");
        assert_eq!(read("notes.txt"), notes);
        for at in 0..60 {
            let folder = if at < 30 { "Notes\\" } else { "" };
            assert_eq!(read(&format!("{folder}{at:02}.txt")), patterned(100 + at));
        }
        // Small files are fetched ahead only of a paste that opens them in list order. An empty
        // one may be passed over.
        let mut opened = opened.lock().unwrap().clone();
        opened.retain(|index| files.contains(index));
        assert_eq!(opened, files, "Explorer opened the files in another order");
        folder.close().unwrap();

        // Nothing could serve the files once the session ends.
        drop(local);
        let descriptor = Formats::register().descriptor;
        let offered = std::thread::spawn(move || {
            // SAFETY: plain query.
            unsafe { IsClipboardFormatAvailable(descriptor) }.is_ok()
        })
        .join()
        .unwrap();
        assert!(
            !offered,
            "the files stayed on the clipboard after the session"
        );
    }

    /// One file whose bytes come only once `open` is set, then a little at a time.
    struct Slow {
        listed: Vec<FileEntry>,
        bytes: Vec<u8>,
        open: Arc<AtomicBool>,
        served: Arc<AtomicU64>,
    }

    struct SlowReader {
        bytes: io::Cursor<Vec<u8>>,
        open: Arc<AtomicBool>,
        served: Arc<AtomicU64>,
    }

    impl RemoteFiles for Slow {
        fn entries(&self) -> &[FileEntry] {
            &self.listed
        }

        fn open(&self, _: u32, offset: u64) -> Box<dyn Read + Send> {
            Box::new(SlowReader {
                bytes: io::Cursor::new(self.bytes[offset as usize..].to_vec()),
                open: Arc::clone(&self.open),
                served: Arc::clone(&self.served),
            })
        }
    }

    impl Read for SlowReader {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            while !self.open.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(5));
            let most = buffer.len().min(64 << 10);
            let read = self.bytes.read(&mut buffer[..most])?;
            self.served.fetch_add(read as u64, Ordering::Relaxed);
            Ok(read)
        }
    }

    #[test]
    #[ignore = "uses the clipboard of the window station it runs in"]
    fn a_slow_paste_runs_in_the_background_and_outlives_a_newer_copy() {
        let (changes, _rx) = ClipboardChanges::new();
        let local = WindowsClipboard.open(changes).unwrap();
        let bytes = patterned(8 << 20);
        let (open, served) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
        );
        let slow = Slow {
            listed: vec![entry("slow.bin", bytes.len(), false)],
            bytes: bytes.clone(),
            open: Arc::clone(&open),
            served: Arc::clone(&served),
        };
        local
            .write(&ClipboardItem::default(), Some(Arc::new(slow)))
            .unwrap();
        let folder = tempfile::tempdir().unwrap();
        let mut pasting = paste_into(folder.path());
        let started = Instant::now();
        while !folder.path().join(RETURNED).exists() && started.elapsed() < Duration::from_secs(10)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let returned = folder.path().join(RETURNED).exists();
        open.store(true, Ordering::Release);

        let newer = Memory(
            vec![entry("newer.txt", 5, false)],
            vec![b"newer".to_vec()],
            Arc::default(),
        );
        local
            .write(&ClipboardItem::default(), Some(Arc::new(newer)))
            .unwrap();
        let served = served.load(Ordering::Relaxed);
        assert!(pasting.wait().unwrap().success());
        assert!(
            returned,
            "the paste held its thread until the file's bytes came"
        );
        assert!(
            served < bytes.len() as u64,
            "the newer copy waited for the whole paste"
        );
        assert_eq!(
            std::fs::read(folder.path().join("slow.bin")).unwrap(),
            bytes
        );
        folder.close().unwrap();
    }
}
