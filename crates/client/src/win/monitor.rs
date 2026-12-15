//! The monitor the session opens on.

use anyhow::{Context, Result};
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MONITORINFOEXW, MonitorFromPoint,
};
use windows_core::PCWSTR;

pub struct Screen {
    pub width: u32,
    pub height: u32,
    pub refresh: u32,
}

/// The primary monitor's mode in physical pixels.
pub fn primary() -> Result<Screen> {
    // SAFETY: the structures are sized for the calls and outlive them.
    unsafe {
        let monitor = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        GetMonitorInfoW(
            monitor,
            (&mut info as *mut MONITORINFOEXW).cast::<MONITORINFO>(),
        )
        .ok()
        .context("could not read the primary monitor")?;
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
        .context("could not read the primary monitor's mode")?;
        Ok(Screen {
            width: mode.dmPelsWidth,
            height: mode.dmPelsHeight,
            // Drivers report 0 or 1 for a hardware default; 60 is the safe guess.
            refresh: if mode.dmDisplayFrequency > 1 {
                mode.dmDisplayFrequency
            } else {
                60
            },
        })
    }
}
