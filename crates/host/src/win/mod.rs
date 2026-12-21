//! Everything that needs Windows: Desktop Duplication of the screen, NVENC encoding through FFmpeg,
//! system sound loopback through WASAPI, and input injection.

mod capture;
pub mod desktop;
mod display;
mod encode_test;
mod encoder;
mod input;
mod platform;
mod scale;
pub mod service;
mod sound;

pub use display::{DisplayPublisher, publish as publish_displays};
pub use encode_test::Pattern;
pub(crate) use encode_test::encode_test;
pub use platform::WinPlatform;

use deskstream_proto::control::Machine;
use windows::Win32::Media::{TIMERR_NOERROR, timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::SystemInformation::{
    ComputerNamePhysicalDnsHostname, GetComputerNameExW, GetSystemFirmwareTable, RSMB,
};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_core::PWSTR;

/// Raises the calling thread above normal priority so background workloads do not preempt
/// video capture, encoding or QUIC packet I/O.
pub fn raise_thread_priority() {
    // SAFETY: GetCurrentThread returns a pseudo-handle valid for the calling thread.
    if let Err(error) =
        unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) }
    {
        tracing::debug!(%error, "could not raise host thread priority");
    }
}

/// Holds Windows at 1 ms timer resolution while a session runs so Desktop Duplication pacing
/// waits and QUIC pacing timers do not quantize to the default 15.625 ms tick.
pub(super) struct TimerResolution {
    active: bool,
}

impl TimerResolution {
    pub(super) fn new() -> Self {
        // SAFETY: plain WinMM call; matched by timeEndPeriod(1) in Drop when TIMERR_NOERROR.
        let active = unsafe { timeBeginPeriod(1) } == TIMERR_NOERROR;
        if !active {
            tracing::debug!("could not request 1 ms Windows timer resolution");
        }
        Self { active }
    }
}

impl Drop for TimerResolution {
    fn drop(&mut self) {
        if self.active {
            // SAFETY: matches the successful timeBeginPeriod(1) in new().
            unsafe {
                timeEndPeriod(1);
            }
        }
    }
}

/// The PC's name as Windows shows it in Settings, which clients show when pairing.
pub fn computer_name() -> String {
    let mut size = 0u32;
    // SAFETY: the first call only reports the size needed; the second fills a buffer that size.
    unsafe {
        let _ = GetComputerNameExW(ComputerNamePhysicalDnsHostname, None, &mut size);
        let mut name = vec![0u16; size as usize];
        if GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            Some(PWSTR(name.as_mut_ptr())),
            &mut size,
        )
        .is_ok()
        {
            let name = String::from_utf16_lossy(&name[..size as usize]);
            if !name.is_empty() {
                return name;
            }
        }
    }
    "PC".to_owned()
}

/// The shape of this PC from its firmware's chassis type, None when the firmware names none.
pub fn machine() -> Option<Machine> {
    // SAFETY: the first call only reports the size needed; the second fills a buffer that size.
    let raw = unsafe {
        let size = GetSystemFirmwareTable(RSMB, 0, None);
        let mut raw = vec![0u8; size as usize];
        let written = GetSystemFirmwareTable(RSMB, 0, Some(&mut raw));
        raw.truncate(written.min(size) as usize);
        raw
    };
    let machine = crate::machine::from_smbios(&raw);
    tracing::info!(smbios_bytes = raw.len(), ?machine, "this PC's chassis");
    machine
}

/// Desktop Duplication of a display in its own pixels, and input positions in them, need the
/// process to be aware of each monitor's scale. Call before anything touches a display.
pub fn enable_dpi_awareness() {
    // SAFETY: plain call. It fails only when the awareness was already set, as by a manifest.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}
