//! The monitor the host shares, and a D3D11 device on the GPU that drives it: Desktop Duplication
//! hands over textures only on that GPU, and NVENC reads them there.

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput5,
};
use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use windows_core::{Interface, PCWSTR};

use crate::windows_input::Rect;

pub struct Display {
    pub adapter: IDXGIAdapter1,
    pub output: IDXGIOutput5,
    /// Where it sits on the desktop, in pixels.
    pub rect: Rect,
    pub refresh_hz: f64,
}

/// The primary monitor: the one at the desktop's origin.
pub fn primary() -> Result<Display, String> {
    // SAFETY: plain DXGI and GDI calls on live objects with valid out parameters.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()
            .map_err(|error| format!("could not create a DXGI factory: {error}"))?;
        let mut adapter_index = 0;
        while let Ok(adapter) = factory.EnumAdapters1(adapter_index) {
            adapter_index += 1;
            let mut output_index = 0;
            while let Ok(output) = adapter.EnumOutputs(output_index) {
                output_index += 1;
                let Ok(desc) = output.GetDesc() else {
                    continue;
                };
                let bounds = desc.DesktopCoordinates;
                if !desc.AttachedToDesktop.as_bool() || bounds.left != 0 || bounds.top != 0 {
                    continue;
                }
                let output: IDXGIOutput5 = output.cast().map_err(|error| {
                    format!("the display cannot be duplicated on this Windows: {error}")
                })?;
                let mut mode = DEVMODEW {
                    dmSize: size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                let refresh_hz = if EnumDisplaySettingsW(
                    PCWSTR(desc.DeviceName.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &mut mode,
                )
                .as_bool()
                {
                    f64::from(mode.dmDisplayFrequency)
                } else {
                    0.0
                };
                return Ok(Display {
                    adapter,
                    output,
                    rect: Rect {
                        left: bounds.left,
                        top: bounds.top,
                        width: bounds.right - bounds.left,
                        height: bounds.bottom - bounds.top,
                    },
                    refresh_hz,
                });
            }
        }
        Err("Windows lists no primary display".to_owned())
    }
}

/// The GPU with the most memory of its own, for work that needs no display.
pub fn largest_adapter() -> Result<IDXGIAdapter1, String> {
    // SAFETY: plain DXGI calls on live objects.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()
            .map_err(|error| format!("could not create a DXGI factory: {error}"))?;
        let mut best: Option<(usize, IDXGIAdapter1)> = None;
        let mut index = 0;
        while let Ok(adapter) = factory.EnumAdapters1(index) {
            index += 1;
            let memory = adapter
                .GetDesc1()
                .map_or(0, |desc| desc.DedicatedVideoMemory);
            if best.as_ref().is_none_or(|(most, _)| memory > *most) {
                best = Some((memory, adapter));
            }
        }
        best.map(|(_, adapter)| adapter)
            .ok_or_else(|| "DXGI lists no GPU".to_owned())
    }
}

/// Every monitor together, which absolute pointer input spans.
pub fn virtual_screen() -> Rect {
    // SAFETY: plain metric queries.
    unsafe {
        Rect {
            left: GetSystemMetrics(SM_XVIRTUALSCREEN),
            top: GetSystemMetrics(SM_YVIRTUALSCREEN),
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
        }
    }
}

pub struct Device {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
}

// SAFETY: a D3D11 device is free-threaded, and its immediate context is multithread protected
// below, so the session's threads may share them.
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

impl Device {
    /// A hardware device on `adapter` that FFmpeg and the video processor can use.
    pub fn new(adapter: &IDXGIAdapter1) -> Result<Self, String> {
        let mut device = None;
        let mut context = None;
        // SAFETY: the out pointers live across the call and the feature level slice is valid.
        unsafe {
            D3D11CreateDevice(
                adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        }
        .map_err(|error| {
            format!("could not create a D3D11 device on the display's GPU: {error}")
        })?;
        let device = device.ok_or("D3D11 returned no device")?;
        let context = context.ok_or("D3D11 returned no immediate context")?;
        // Capture, the video processor and FFmpeg all use the immediate context.
        let multithread: ID3D11Multithread = device
            .cast()
            .map_err(|error| format!("the D3D11 device has no multithread protection: {error}"))?;
        // SAFETY: plain COM call; it returns the previous setting, not a status.
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
        Ok(Self { device, context })
    }
}
