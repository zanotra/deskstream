//! The monitor the session opens on, and the others.

use anyhow::{Context, Result};
use windows::Win32::Foundation::{LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW,
    HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromPoint,
};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows_core::{BOOL, PCWSTR};

use crate::geometry::Rect;
use crate::session::Screen;

/// The monitor under the pointer, where the user is, which the window opens on.
pub struct Monitor {
    pub screen: Screen,
    /// The part of it outside the taskbar, in physical pixels.
    pub work_area: Rect,
    handle: HMONITOR,
}

/// The mode and work area of the monitor under the pointer, in physical pixels.
pub fn under_pointer() -> Result<Monitor> {
    let (monitor, _) = read(pointed()).context("could not read the monitor under the pointer")?;
    Ok(monitor)
}

/// Every monitor's mode: `first` first, then the others left to right and top to bottom. One
/// that cannot be read is left out.
pub fn all(first: &Monitor) -> Vec<Screen> {
    let mut handles: Vec<HMONITOR> = Vec::new();
    // SAFETY: the callback runs during the call, and the LPARAM points at `handles`, which
    // outlives it.
    let listed = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut handles as *mut Vec<HMONITOR> as isize),
        )
    };
    if !listed.as_bool() {
        tracing::warn!("Windows did not list the monitors");
    }
    let mut others = Vec::new();
    for handle in handles.into_iter().filter(|&handle| handle != first.handle) {
        match read(handle) {
            Ok((monitor, bounds)) => others.push(((bounds.left, bounds.top), monitor.screen)),
            Err(error) => tracing::warn!("leaving a monitor out: {error:#}"),
        }
    }
    others.sort_by_key(|(at, _)| *at);
    std::iter::once(first.screen)
        .chain(others.into_iter().map(|(_, screen)| screen))
        .collect()
}

unsafe extern "system" fn collect(handle: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
    // SAFETY: `all` passes a pointer to its Vec, alive for the whole enumeration.
    let list = unsafe { &mut *(list.0 as *mut Vec<HMONITOR>) };
    list.push(handle);
    true.into()
}

fn pointed() -> HMONITOR {
    let mut pointer = POINT::default();
    // SAFETY: an out pointer to a local. Without a pointer position, as on a secure desktop,
    // the top left of the primary monitor stands in.
    if let Err(error) = unsafe { GetCursorPos(&mut pointer) } {
        tracing::debug!("no pointer position, so the primary monitor: {error}");
    }
    // SAFETY: plain call with a point.
    unsafe { MonitorFromPoint(pointer, MONITOR_DEFAULTTONEAREST) }
}

/// `monitor`'s mode and work area, and where it sits on the desktop.
fn read(monitor: HMONITOR) -> Result<(Monitor, RECT)> {
    // SAFETY: the structures are sized for the calls and outlive them.
    unsafe {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        GetMonitorInfoW(
            monitor,
            (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>(),
        )
        .ok()
        .context("could not read a monitor")?;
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
        .context("could not read a monitor's mode")?;
        let work = info.monitorInfo.rcWork;
        let monitor = Monitor {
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
            handle: monitor,
        };
        Ok((monitor, info.monitorInfo.rcMonitor))
    }
}
