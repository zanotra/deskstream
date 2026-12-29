//! This PC's monitors, which windows open on and move between.

use anyhow::{Context, Result};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, DISPLAY_DEVICEW, ENUM_CURRENT_SETTINGS, EnumDisplayDevicesW, EnumDisplayMonitors,
    EnumDisplaySettingsW, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EDD_GET_DEVICE_INTERFACE_NAME, MONITORINFOF_PRIMARY,
};
use windows_core::{BOOL, PCWSTR};

use crate::geometry::Rect;
use crate::session::Screen;

/// A monitor: its mode, and where it sits on the desktop.
#[derive(Clone)]
pub struct Monitor {
    /// What Windows calls the monitor itself, for as long as it stays on the same connector. The
    /// number in `\\.\DISPLAY1` can go to another one at the next start.
    pub name: String,
    pub screen: Screen,
    /// The part of it outside the taskbar, in physical pixels.
    pub work_area: Rect,
    /// All of it, in physical pixels.
    pub bounds: Rect,
    main: bool,
}

/// The monitor with most of `window` on it.
pub fn of_window(window: HWND) -> Result<Monitor> {
    // SAFETY: plain call; a window that is gone gives the nearest monitor to nothing, the
    // primary one.
    let handle = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
    read(handle).context("could not read the window's monitor")
}

/// Every monitor: the main one first, then the others left to right and top to bottom. One that
/// cannot be read is left out.
pub fn all() -> Vec<Monitor> {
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
    let mut monitors = Vec::new();
    for handle in handles {
        match read(handle) {
            Ok(monitor) => monitors.push(monitor),
            Err(error) => tracing::warn!("leaving a monitor out: {error:#}"),
        }
    }
    monitors.sort_by_key(|monitor| (!monitor.main, monitor.bounds.left, monitor.bounds.top));
    monitors
}

unsafe extern "system" fn collect(handle: HMONITOR, _: HDC, _: *mut RECT, list: LPARAM) -> BOOL {
    // SAFETY: `all` passes a pointer to its Vec, alive for the whole enumeration.
    let list = unsafe { &mut *(list.0 as *mut Vec<HMONITOR>) };
    list.push(handle);
    true.into()
}

/// The name of the monitor that shows the picture of `adapter`, such as `\\.\DISPLAY1`, or the
/// adapter's own when Windows has none.
fn name(adapter: &[u16]) -> String {
    let mut device = DISPLAY_DEVICEW {
        cb: std::mem::size_of::<DISPLAY_DEVICEW>() as u32,
        ..Default::default()
    };
    // SAFETY: the adapter's name ends in a NUL, and the structure is sized for the call.
    let found = unsafe {
        EnumDisplayDevicesW(
            PCWSTR(adapter.as_ptr()),
            0,
            &mut device,
            EDD_GET_DEVICE_INTERFACE_NAME,
        )
    };
    let text = |wide: &[u16]| {
        let end = wide.iter().position(|&unit| unit == 0);
        String::from_utf16_lossy(&wide[..end.unwrap_or(wide.len())])
    };
    Some(text(&device.DeviceID))
        .filter(|name| found.as_bool() && !name.is_empty())
        .unwrap_or_else(|| text(adapter))
}

/// `monitor`'s name, mode, work area and bounds.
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
            name: name(&info.szDevice),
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
            main: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        })
    }
}
