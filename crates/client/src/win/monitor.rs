//! The monitor the session opens on, and the others, where windows open.

use anyhow::{Context, Result};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW,
    HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromPoint,
    MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
use windows_core::{BOOL, PCWSTR};

use crate::geometry::Rect;
use crate::session::Screen;

/// A monitor: its mode, and where it sits on the desktop.
#[derive(Clone, Copy)]
pub struct Monitor {
    pub screen: Screen,
    /// The part of it outside the taskbar, in physical pixels.
    pub work_area: Rect,
    /// All of it, in physical pixels.
    pub bounds: Rect,
    handle: HMONITOR,
}

/// The mode and work area of the monitor under the pointer, in physical pixels.
pub fn under_pointer() -> Result<Monitor> {
    read(pointed()).context("could not read the monitor under the pointer")
}

/// The monitor with most of `window` on it.
pub fn of_window(window: HWND) -> Result<Monitor> {
    // SAFETY: plain call; a window that is gone gives the nearest monitor to nothing, the
    // primary one.
    let handle = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
    read(handle).context("could not read the window's monitor")
}

/// Every monitor: `first` first, then the others left to right and top to bottom. One that
/// cannot be read is left out.
pub fn all(first: &Monitor) -> Vec<Monitor> {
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
            Ok(monitor) => others.push(monitor),
            Err(error) => tracing::warn!("leaving a monitor out: {error:#}"),
        }
    }
    others.sort_by_key(|monitor| (monitor.bounds.left, monitor.bounds.top));
    std::iter::once(*first).chain(others).collect()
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

/// `monitor`'s mode, work area and bounds.
fn read(monitor: HMONITOR) -> Result<Monitor> {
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
        let rect = |rect: RECT| Rect {
            left: rect.left,
            top: rect.top,
            width: rect.right - rect.left,
            height: rect.bottom - rect.top,
        };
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
            work_area: rect(info.monitorInfo.rcWork),
            bounds: rect(info.monitorInfo.rcMonitor),
            handle: monitor,
        })
    }
}
