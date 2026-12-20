//! Per-thread Windows desktop attachment (`OpenInputDesktop` + `SetThreadDesktop`).
//!
//! When the host runs as `NT AUTHORITY\SYSTEM` inside the active console session, capture and
//! input threads start on `winsta0\default`. Calling [`ThreadDesktop::sync_to_input`] moves the
//! calling thread onto whichever desktop currently receives input (such as `Winlogon` during UAC
//! prompts, lock screens, or the sign-in screen, and back to `Default` afterwards).
//!
//! A handle assigned with `SetThreadDesktop` cannot be closed while the thread is still attached
//! to it, so [`ThreadDesktop`] retains its active handle until the next switch or drop, then
//! restores the thread's initial desktop before closing the owned handle.

use std::marker::PhantomData;

use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::StationsAndDesktops::{
    CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, DESKTOP_CREATEWINDOW,
    DESKTOP_ENUMERATE, DESKTOP_HOOKCONTROL, DESKTOP_READOBJECTS, DESKTOP_SWITCHDESKTOP,
    DESKTOP_WRITEOBJECTS, GetThreadDesktop, GetUserObjectInformationW, HDESK, OpenInputDesktop,
    SetThreadDesktop, UOI_NAME,
};
use windows::Win32::System::Threading::GetCurrentThreadId;

/// Whether a thread currently attached to `current` should call `SetThreadDesktop` to switch to
/// `target`. Compares desktop names case-insensitively and switches conservatively when either
/// name could not be queried.
fn should_switch_desktop(current: Option<&str>, target: Option<&str>) -> bool {
    match (current, target) {
        (Some(cur), Some(tgt)) => !cur.eq_ignore_ascii_case(tgt),
        _ => true,
    }
}

/// Access rights needed to query a desktop's name, attach a thread to it, duplicate its output,
/// and inject keyboard/mouse input.
const INPUT_DESKTOP_ACCESS: DESKTOP_ACCESS_FLAGS = DESKTOP_ACCESS_FLAGS(
    DESKTOP_READOBJECTS.0
        | DESKTOP_WRITEOBJECTS.0
        | DESKTOP_SWITCHDESKTOP.0
        | DESKTOP_CREATEWINDOW.0
        | DESKTOP_ENUMERATE.0
        | DESKTOP_HOOKCONTROL.0,
);

/// Result of attempting to align the calling thread with Windows' active input desktop.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DesktopSwitch {
    /// The thread is already attached to the active input desktop.
    Unchanged,
    /// The thread moved onto a different input desktop.
    Switched {
        from: Option<String>,
        to: Option<String>,
    },
}

/// Closes an opened `HDESK` on drop unless ownership is handed over to [`ThreadDesktop`].
struct DesktopGuard(Option<HDESK>);

impl DesktopGuard {
    fn handle(&self) -> HDESK {
        self.0.unwrap_or_default()
    }

    fn take(mut self) -> HDESK {
        self.0.take().unwrap_or_default()
    }
}

impl Drop for DesktopGuard {
    fn drop(&mut self) {
        if let Some(desk) = self.0.take() {
            // SAFETY: `desk` was returned by `OpenInputDesktop` and is not assigned to this thread.
            let _ = unsafe { CloseDesktop(desk) };
        }
    }
}

/// Tracks and updates the calling thread's assigned Windows desktop.
///
/// Must stay on the thread that created it (`!Send`, `!Sync`) because `SetThreadDesktop` applies
/// strictly to the calling thread.
pub struct ThreadDesktop {
    /// The desktop originally attached to this thread (owned by the OS, never closed here).
    initial: Option<HDESK>,
    /// The `OpenInputDesktop` handle currently assigned to this thread, if we switched.
    owned: Option<HDESK>,
    /// Name of the desktop this thread is currently attached to, when known.
    current_name: Option<String>,
    /// Keep `!Send` and `!Sync` explicit.
    _thread_bound: PhantomData<*const ()>,
}

impl ThreadDesktop {
    /// Captures the calling thread's current desktop state without switching.
    pub fn current() -> Self {
        // SAFETY: `GetCurrentThreadId` and `GetThreadDesktop` take no pointers; the returned
        // initial desktop handle is owned by the system and must not be closed by us.
        let initial = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok();
        let current_name = initial.and_then(desktop_name);
        Self {
            initial,
            owned: None,
            current_name,
            _thread_bound: PhantomData,
        }
    }

    /// Attaches the calling thread to Windows' current active input desktop when it differs from
    /// the thread's current desktop.
    ///
    /// Fails with access denied when running as a normal user while the secure desktop
    /// (`Winlogon`) is active; succeeds as `NT AUTHORITY\SYSTEM`.
    pub fn sync_to_input(&mut self) -> Result<DesktopSwitch, String> {
        // SAFETY: plain Win32 call; the returned handle is closed by `DesktopGuard` unless
        // moved into `self.owned` after `SetThreadDesktop` succeeds.
        let opened =
            unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, INPUT_DESKTOP_ACCESS) }
                .map_err(|error| format!("OpenInputDesktop failed: {error}"))?;
        let guard = DesktopGuard(Some(opened));
        let target_name = desktop_name(guard.handle());

        if !should_switch_desktop(self.current_name.as_deref(), target_name.as_deref()) {
            return Ok(DesktopSwitch::Unchanged);
        }

        // SAFETY: `guard.handle()` is a valid desktop handle opened with read/write/switch access.
        // Neither the capture nor input thread owns windows or hooks on its current desktop.
        unsafe { SetThreadDesktop(guard.handle()) }
            .map_err(|error| format!("SetThreadDesktop failed: {error}"))?;

        let new_desk = guard.take();
        let previous = self.owned.replace(new_desk);
        if let Some(prev) = previous {
            // SAFETY: this thread is now attached to `new_desk`, so `prev` is no longer in use
            // and can be closed cleanly without leaking a kernel handle.
            let _ = unsafe { CloseDesktop(prev) };
        }
        let from = std::mem::replace(&mut self.current_name, target_name.clone());
        Ok(DesktopSwitch::Switched {
            from,
            to: target_name,
        })
    }
}

impl Drop for ThreadDesktop {
    fn drop(&mut self) {
        if let Some(owned) = self.owned.take() {
            if let Some(initial) = self.initial {
                // SAFETY: restoring the thread's initial desktop detaches `owned` so `CloseDesktop`
                // succeeds cleanly.
                let _ = unsafe { SetThreadDesktop(initial) };
            }
            // SAFETY: `owned` was opened by `OpenInputDesktop` and detached above.
            let _ = unsafe { CloseDesktop(owned) };
        }
    }
}

/// Reads a desktop's name (such as `"Default"` or `"Winlogon"`) via `GetUserObjectInformationW`.
fn desktop_name(desk: HDESK) -> Option<String> {
    let mut needed = 0u32;
    // SAFETY: first call with `None` only queries the byte length required for `UOI_NAME`.
    let _ =
        unsafe { GetUserObjectInformationW(HANDLE(desk.0), UOI_NAME, None, 0, Some(&mut needed)) };
    if needed == 0 {
        return None;
    }
    let mut wide = vec![0u16; (needed as usize).div_ceil(2)];
    let mut written = 0u32;
    // SAFETY: `wide` holds at least `needed` bytes and `desk` is a live desktop handle.
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desk.0),
            UOI_NAME,
            Some(wide.as_mut_ptr().cast()),
            needed,
            Some(&mut written),
        )
    }
    .ok()?;
    let units = ((written as usize) / 2).min(wide.len());
    let text = String::from_utf16_lossy(&wide[..units]);
    let trimmed = text.trim_end_matches('\0');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[test]
fn switch_on_changed_or_unknown_desktop() {
    assert!(!should_switch_desktop(Some("Default"), Some("Default")));
    assert!(!should_switch_desktop(Some("default"), Some("DEFAULT")));
    assert!(should_switch_desktop(Some("Default"), Some("Winlogon")));
    assert!(should_switch_desktop(Some("Winlogon"), Some("Default")));
    assert!(should_switch_desktop(None, Some("Default")));
    assert!(should_switch_desktop(Some("Default"), None));
}
