//! What the launcher asks of Windows itself: one copy running, starting at sign-in, whether to
//! animate, opening a file, attaching to a parent console for CLI subcommands, and a last word
//! when it cannot start.

use std::path::Path;

use anyhow::{Context, Result};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, ERROR_CANCELLED, ERROR_FILE_NOT_FOUND, GetLastError, HANDLE,
    WAIT_OBJECT_0,
};
use windows::Win32::System::Console::{
    ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE,
    STD_OUTPUT_HANDLE, SetStdHandle,
};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetExitCodeProcess, INFINITE, SetEvent, WaitForSingleObject,
};
use windows::Win32::UI::Input::KeyboardAndMouse::GetDoubleClickTime;
use windows::Win32::UI::Shell::{
    IsUserAnAdmin, SE_ERR_NOASSOC, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    ShellExecuteExW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    MB_ICONERROR, MB_ICONINFORMATION, MB_OK, MessageBoxW, SPI_GETCLIENTAREAANIMATION, SW_HIDE,
    SW_SHOWNORMAL, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SystemParametersInfoW,
};
use windows_core::{HSTRING, PCWSTR, w};

const RUN_KEY: windows_core::PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const RUN_VALUE: windows_core::PCWSTR = w!("deskstream");
/// The sign-in entry from before the rename.
const OLD_RUN_VALUE: windows_core::PCWSTR = w!("macstream");

/// Attaches to the parent process's console when running a CLI subcommand from a terminal,
/// preserving any standard handle that was already redirected (such as pipes from the launcher).
/// Returns true if a console was attached or standard output/error is already connected.
pub fn attach_parent_console() -> bool {
    let valid =
        |handle: Result<HANDLE, _>| handle.ok().filter(|h| !h.is_invalid() && !h.0.is_null());
    // SAFETY: plain queries of this process's standard handles.
    let saved_in = valid(unsafe { GetStdHandle(STD_INPUT_HANDLE) });
    let saved_out = valid(unsafe { GetStdHandle(STD_OUTPUT_HANDLE) });
    let saved_err = valid(unsafe { GetStdHandle(STD_ERROR_HANDLE) });

    // SAFETY: attaches only to the parent's existing console; fails cleanly when there is none.
    let attached = unsafe { AttachConsole(ATTACH_PARENT_PROCESS) }.is_ok();
    if attached {
        // Restore any handle that was already redirected to a file or pipe before AttachConsole.
        if let Some(handle) = saved_in {
            let _ = unsafe { SetStdHandle(STD_INPUT_HANDLE, handle) };
        }
        if let Some(handle) = saved_out {
            let _ = unsafe { SetStdHandle(STD_OUTPUT_HANDLE, handle) };
        }
        if let Some(handle) = saved_err {
            let _ = unsafe { SetStdHandle(STD_ERROR_HANDLE, handle) };
        }
    }
    attached || saved_out.is_some() || saved_err.is_some()
}

/// The running launcher's request to show itself. Holding it marks this copy as the one running.
pub struct Instance(HANDLE);

// SAFETY: an event handle may be waited on and signalled from any thread.
unsafe impl Send for Instance {}

impl Instance {
    /// Claims the launcher for this process, or None after asking the copy already running to
    /// show its window.
    pub fn claim(_data_dir: &Path) -> Result<Option<Self>> {
        let name = w!(r"Local\deskstream-launcher");
        // SAFETY: plain call; the name is a static wide string.
        let event = unsafe { CreateEventW(None, false, false, name) }
            .context("could not create the launcher's event")?;
        // SAFETY: plain call, read straight after the call that set it.
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            // SAFETY: the handle came from CreateEventW above.
            unsafe { SetEvent(event) }.context("could not reach the running launcher")?;
            return Ok(None);
        }
        Ok(Some(Self(event)))
    }

    fn wait(&self) {
        // SAFETY: the handle stays open for the life of the process.
        unsafe { WaitForSingleObject(self.0, INFINITE) };
    }

    /// Calls `show` each time another copy starts, for as long as the process runs.
    pub fn listen(self, show: impl Fn() + Send + 'static) -> Result<()> {
        std::thread::Builder::new()
            .name("deskstream-instance".into())
            .spawn(move || {
                loop {
                    self.wait();
                    show();
                }
            })
            .context("could not start the launcher's instance thread")?;
        Ok(())
    }
}

/// Whether Settings > Accessibility > Visual effects > Animation effects is on.
pub fn animates() -> bool {
    let mut on = windows_core::BOOL(1);
    // SAFETY: the setting is a BOOL written to the pointer given.
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut on).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    // Unreadable means an unusual Windows; animating is its default.
    read.is_err() || on.as_bool()
}

pub fn double_click_time() -> i64 {
    // SAFETY: plain call with no arguments.
    i64::from(unsafe { GetDoubleClickTime() })
}

/// Whether Windows starts the launcher at sign-in.
pub fn starts_at_sign_in() -> bool {
    has_run_value(RUN_VALUE)
}

fn has_run_value(name: windows_core::PCWSTR) -> bool {
    // SAFETY: plain call with no output buffer; only the result is read.
    let found = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            name,
            RRF_RT_REG_SZ,
            None,
            None,
            None,
        )
    };
    found.is_ok()
}

/// Replaces the sign-in entry from before the rename, which starts an executable that is gone,
/// with one for this launcher.
pub fn carry_over_sign_in(data_dir: Option<&Path>) -> Result<()> {
    if !has_run_value(OLD_RUN_VALUE) {
        return Ok(());
    }
    start_at_sign_in(true, data_dir)?;
    // SAFETY: plain call with static wide strings.
    unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, OLD_RUN_VALUE) }
        .ok()
        .context("could not remove the sign-in entry from before the rename")
}

/// Adds or removes the sign-in entry. Adding again points it at this executable, wherever it now
/// is, and at `data_dir` when the launcher keeps its data somewhere other than the default.
pub fn start_at_sign_in(enabled: bool, data_dir: Option<&Path>) -> Result<()> {
    if !enabled {
        // SAFETY: plain call with static wide strings.
        let removed = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, RUN_VALUE) };
        if removed == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        return removed
            .ok()
            .context("could not remove DeskStream from sign-in");
    }
    let exe = std::env::current_exe().context("could not find the launcher's executable")?;
    let mut command = format!("\"{}\" --background", exe.display());
    if let Some(dir) = data_dir {
        let mut dir = dir.display().to_string();
        // A backslash before the closing quote would escape it.
        if dir.ends_with('\\') {
            dir.push('\\');
        }
        command.push_str(&format!(" --data-dir \"{dir}\""));
    }
    let command = HSTRING::from(command);
    let bytes = (command.len() + 1) * size_of::<u16>();
    // SAFETY: the data pointer and its length, terminator included, describe `command`.
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            RUN_VALUE,
            REG_SZ.0,
            Some(command.as_ptr().cast()),
            u32::try_from(bytes).context("the launcher's path is too long")?,
        )
    }
    .ok()
    .context("could not add DeskStream to sign-in")
}

/// Opens `path` in the app Windows opens its kind of file with, or in Notepad when there is
/// none, as for a JSON file on a fresh Windows.
pub fn open_file(path: &Path) -> Result<()> {
    let file = HSTRING::from(path.as_os_str());
    // SAFETY: plain call with owned wide strings that outlive it.
    let opened = unsafe { ShellExecuteW(None, w!("open"), &file, None, None, SW_SHOWNORMAL) };
    // The result is an error code when at most 32.
    let code = opened.0 as usize;
    if code > 32 {
        return Ok(());
    }
    if code == SE_ERR_NOASSOC as usize {
        std::process::Command::new("notepad.exe")
            .arg(path)
            .spawn()
            .with_context(|| format!("could not open {} in Notepad", path.display()))?;
        return Ok(());
    }
    anyhow::bail!("could not open {} (Windows error {code})", path.display())
}

/// Opens a web page in the default browser.
pub fn open_url(url: &str) -> Result<()> {
    // SAFETY: plain call with owned wide strings that outlive it.
    let opened = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(url),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    // The result is an error code when at most 32.
    let code = opened.0 as usize;
    if code <= 32 {
        anyhow::bail!("could not open {url} (Windows error {code})");
    }
    Ok(())
}

/// Whether this process has an administrator's rights.
pub fn is_administrator() -> bool {
    // SAFETY: plain call.
    unsafe { IsUserAnAdmin() }.as_bool()
}

/// Runs `exe` with `parameters` as an administrator once the UAC prompt is accepted, and returns
/// its exit code, or None when the prompt is declined.
pub fn run_elevated(exe: &Path, parameters: &str) -> Result<Option<u32>> {
    let file = HSTRING::from(exe.as_os_str());
    let parameters = HSTRING::from(parameters);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        // The calling thread has no message loop, so the call must finish before it returns.
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    // SAFETY: `info` and the strings it points to outlive the call.
    if let Err(error) = unsafe { ShellExecuteExW(&mut info) } {
        if error.code() == ERROR_CANCELLED.to_hresult() {
            return Ok(None);
        }
        return Err(error).with_context(|| format!("could not run {}", exe.display()));
    }
    let process = info.hProcess;
    anyhow::ensure!(
        !process.is_invalid(),
        "Windows did not say whether {} ran",
        exe.display()
    );
    // SAFETY: SEE_MASK_NOCLOSEPROCESS hands over the process handle, closed below.
    let waited = unsafe { WaitForSingleObject(process, INFINITE) };
    let mut code = 0;
    // SAFETY: as above; `code` is a valid out parameter.
    let status = unsafe { GetExitCodeProcess(process, &mut code) };
    // SAFETY: as above.
    let _ = unsafe { CloseHandle(process) };
    anyhow::ensure!(
        waited == WAIT_OBJECT_0,
        "could not wait for {} to finish",
        exe.display()
    );
    status.with_context(|| format!("could not read how {} exited", exe.display()))?;
    Ok(Some(code))
}

/// Copies plain text to the Windows clipboard as Unicode text.
pub fn copy_text(text: &str) -> Result<()> {
    const CF_UNICODETEXT: u32 = 13;
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = wide.len() * size_of::<u16>();
    // SAFETY: Win32 clipboard sequence; `OpenClipboard` is always paired with `CloseClipboard`.
    unsafe {
        OpenClipboard(None).context("could not open the clipboard")?;
        let result = (|| -> Result<()> {
            EmptyClipboard().context("could not clear the clipboard")?;
            let mem = GlobalAlloc(GMEM_MOVEABLE, bytes).context("could not allocate clipboard")?;
            let ptr = GlobalLock(mem);
            if ptr.is_null() {
                anyhow::bail!("could not lock clipboard memory");
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr.cast::<u16>(), wide.len());
            let _ = GlobalUnlock(mem);
            SetClipboardData(CF_UNICODETEXT, Some(HANDLE(mem.0)))
                .context("could not copy to the clipboard")?;
            Ok(())
        })();
        let _ = CloseClipboard();
        result
    }
}

/// Shows `text` in a message box: the launcher has no console to say it on.
pub fn tell(text: &str, error: bool) {
    let icon = if error {
        MB_ICONERROR
    } else {
        MB_ICONINFORMATION
    };
    // SAFETY: plain call with owned wide strings that outlive it.
    unsafe { MessageBoxW(None, &HSTRING::from(text), w!("DeskStream"), MB_OK | icon) };
}
