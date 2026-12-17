//! The monitor the session opens on.

use anyhow::{Context, Result};
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW,
    MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromPoint,
};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows_core::PCWSTR;

use crate::geometry::Rect;
use crate::session::Screen;

/// The monitor under the pointer, where the user is, which the window opens on.
pub struct Monitor {
    pub screen: Screen,
    /// The part of it outside the taskbar, in physical pixels.
    pub work_area: Rect,
}

/// The mode and work area of the monitor under the pointer, in physical pixels.
pub fn under_pointer() -> Result<Monitor> {
    let mut pointer = POINT::default();
    // SAFETY: an out pointer to a local. Without a pointer position, as on a secure desktop,
    // the top left of the primary monitor stands in.
    if let Err(error) = unsafe { GetCursorPos(&mut pointer) } {
        tracing::debug!("no pointer position, so the primary monitor: {error}");
    }
    // SAFETY: the structures are sized for the calls and outlive them.
    unsafe {
        let monitor = MonitorFromPoint(pointer, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        GetMonitorInfoW(
            monitor,
            (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>(),
        )
        .ok()
        .context("could not read the monitor under the pointer")?;
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        EnumDisplaySettingsW(
            PCWSTR(info.szDevice.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
        )
        .ok()
        .context("could not read the mode of the monitor under the pointer")?;
        let work = info.monitorInfo.rcWork;
        Ok(Monitor {
            screen: Screen {
                width: mode.dmPelsWidth,
                height: mode.dmPelsHeight,
                // Drivers report 0 or 1 for a hardware default; 60 is the safe guess.
                refresh: if mode.dmDisplayFrequency > 1 {
                    mode.dmDisplayFrequency
                } else {
                    60
                },
            },
            work_area: Rect {
                left: work.left,
                top: work.top,
                width: work.right - work.left,
                height: work.bottom - work.top,
            },
        })
    }
}
