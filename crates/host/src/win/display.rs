//! The monitors the host can share, and the D3D11 device on the GPU that drives one: Desktop
//! Duplication hands over textures only on that GPU, and NVENC reads them there.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak, mpsc};

use deskstream_net::host::Host;
use deskstream_proto::control::{self, DisplayBounds, DisplayId};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, ERROR_SUCCESS, GetLastError, HMODULE, HWND, LPARAM, LRESULT, LUID,
    WPARAM,
};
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
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, PostMessageW,
    PostQuitMessage, RegisterClassW, WM_APP, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE, WNDCLASSW,
    WS_POPUP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};
use windows_core::w;
use windows_core::{Interface, PCWSTR};

use crate::windows_input::Rect;

pub struct Display {
    pub id: DisplayId,
    pub adapter: IDXGIAdapter1,
    pub output: IDXGIOutput5,
    /// Where it sits on the desktop, in pixels.
    pub rect: Rect,
    pub refresh_hz: f64,
    /// Windows' name for it, such as `\\.\DISPLAY1`, which `QueryDisplayConfig` names too.
    device: String,
}

impl Display {
    /// The monitor at the desktop's origin, which has the taskbar's start button.
    fn primary(&self) -> bool {
        self.rect.left == 0 && self.rect.top == 0
    }
}

/// The number Windows gives a display, from its device name: 2 for `\\.\DISPLAY2`.
fn number(device: &str) -> Option<u32> {
    device.strip_prefix(r"\\.\DISPLAY")?.parse().ok()
}

/// Every monitor attached to the desktop.
fn attached() -> Result<Vec<Display>, String> {
    let mut displays = Vec::new();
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
                let device = String::from_utf16_lossy(&desc.DeviceName)
                    .trim_end_matches('\0')
                    .to_owned();
                let Some(id) = number(&device) else {
                    continue;
                };
                if !desc.AttachedToDesktop.as_bool() {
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
                let bounds = desc.DesktopCoordinates;
                displays.push(Display {
                    id: DisplayId(id),
                    adapter: adapter.clone(),
                    output,
                    rect: Rect {
                        left: bounds.left,
                        top: bounds.top,
                        width: bounds.right - bounds.left,
                        height: bounds.bottom - bounds.top,
                    },
                    refresh_hz,
                    device,
                });
            }
        }
    }
    Ok(displays)
}

/// The monitor a session shows: `wanted` while it is attached, else the primary one.
pub fn find(wanted: Option<DisplayId>) -> Result<Display, String> {
    let mut displays = attached()?.into_iter();
    match wanted {
        Some(id) => displays
            .find(|display| display.id == id)
            .ok_or_else(|| format!("Windows no longer shows display {}", id.0)),
        None => displays
            .find(Display::primary)
            .ok_or_else(|| "Windows lists no primary display".to_owned()),
    }
}

/// Every display a session can show, as clients see them.
pub fn list() -> Vec<control::Display> {
    let displays = match attached() {
        Ok(displays) => displays,
        Err(error) => {
            tracing::warn!("{error}");
            return Vec::new();
        }
    };
    let names = friendly_names();
    displays
        .into_iter()
        .map(|display| control::Display {
            id: display.id,
            name: names
                .get(&display.device)
                .cloned()
                .unwrap_or_else(|| format!("Display {}", display.id.0)),
            bounds: DisplayBounds {
                x: display.rect.left,
                y: display.rect.top,
                width: display.rect.width.max(0) as u32,
                height: display.rect.height.max(0) as u32,
            },
            pixels: (
                display.rect.width.max(0) as u32,
                display.rect.height.max(0) as u32,
            ),
            refresh_hz: display.refresh_hz.round() as u32,
            main: display.primary(),
            for_session: false,
            yours: false,
        })
        .collect()
}

pub struct DisplayPublisher {
    window: Option<usize>,
    stop: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for DisplayPublisher {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(handle) = self.window {
            // SAFETY: only the owning thread destroys the window. Post without passing pointers.
            if let Err(error) =
                unsafe { PostMessageW(Some(HWND(handle as _)), WM_CLOSE, WPARAM(0), LPARAM(0)) }
            {
                tracing::warn!(%error, "cannot wake display listener");
                return;
            }
        }
        if let Some(thread) = self.thread.take()
            && thread.join().is_err()
        {
            tracing::warn!("display listener panicked");
        }
    }
}

unsafe extern "system" fn display_event(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: Windows dispatched this message to our window on the owning thread.
    unsafe {
        match message {
            WM_DISPLAYCHANGE => {
                // Enumerate outside the synchronous broadcast so other windows can respond.
                if let Err(error) = PostMessageW(Some(hwnd), WM_APP, WPARAM(0), LPARAM(0)) {
                    tracing::warn!(%error, "cannot schedule display refresh");
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

fn display_window() -> windows_core::Result<HWND> {
    // SAFETY: static class name and procedure. HWND_MESSAGE would miss broadcast messages,
    // so create a hidden top-level popup without WS_VISIBLE.
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        let class = w!("deskstream.displays");
        let description = WNDCLASSW {
            lpfnWndProc: Some(display_event),
            hInstance: instance,
            lpszClassName: class,
            ..Default::default()
        };
        if RegisterClassW(&description) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(windows_core::Error::from_thread());
        }
        CreateWindowExW(
            Default::default(),
            class,
            w!(""),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        )
    }
}

fn listen(host: Host, ready: mpsc::Sender<Option<usize>>, stopped: mpsc::Receiver<()>) {
    let window = display_window();
    // Enumerate after subscribing so no change can land between the two.
    host.set_displays(list());
    let window = match window {
        Ok(window) => window,
        Err(error) => {
            tracing::warn!(%error, "cannot create display listener, polling instead");
            if ready.send(None).is_err() {
                return;
            }
            while matches!(
                stopped.recv_timeout(std::time::Duration::from_secs(2)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ) {
                host.set_displays(list());
            }
            return;
        }
    };
    if ready.send(Some(window.0 as usize)).is_err() {
        return;
    }
    // SAFETY: this thread owns the window and dispatches its own message queue.
    unsafe {
        let mut msg = MSG::default();
        loop {
            match GetMessageW(&mut msg, None, 0, 0).0 {
                -1 => {
                    tracing::warn!(error = %windows_core::Error::from_thread(), "display listener stopped");
                    break;
                }
                0 => break,
                _ if msg.message == WM_APP => host.set_displays(list()),
                _ => {
                    DispatchMessageW(&msg);
                }
            }
        }
    }
}

pub fn publish(host: Host) -> DisplayPublisher {
    let (stop, stopped) = mpsc::channel();
    let (ready, started) = mpsc::channel();
    let publisher = host.clone();
    let thread = std::thread::Builder::new()
        .name("deskstream-displays".into())
        .spawn(move || listen(publisher, ready, stopped))
        .inspect_err(|error| tracing::warn!(%error, "will not notice display changes"))
        .ok();
    let window = started.recv().unwrap_or_else(|_| {
        host.set_displays(list());
        None
    });
    DisplayPublisher {
        window,
        stop: Some(stop),
        thread,
    }
}

/// Each active monitor's own name, such as "LG ULTRAGEAR", by the device name of the display
/// showing it. Empty when Windows will not say, and the displays go by number instead.
fn friendly_names() -> HashMap<String, String> {
    let mut names = HashMap::new();
    let (mut path_count, mut mode_count) = (0, 0);
    // SAFETY: the counts size the arrays passed next; each request packet is the size its
    // header says.
    unsafe {
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
            != ERROR_SUCCESS
        {
            return names;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        ) != ERROR_SUCCESS
        {
            return names;
        }
        for path in &paths[..path_count as usize] {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut source.header) != 0
                || DisplayConfigGetDeviceInfo(&mut target.header) != 0
            {
                continue;
            }
            let text = |wide: &[u16]| {
                let end = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
                String::from_utf16_lossy(&wide[..end])
            };
            let name = text(&target.monitorFriendlyDeviceName);
            if !name.is_empty() {
                names.insert(text(&source.viewGdiDeviceName), name);
            }
        }
    }
    names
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

/// The device of the host's one stream, for a switch or a session taking over to start on. That
/// is far sooner than on a new one: the driver need not load, and NVENC has already set up on it.
/// It is held weakly, because even an idle device can keep a laptop's GPU awake.
///
/// Streams running at once would each need their own: on a shared one they slow each other down.
#[derive(Default)]
pub struct Devices {
    last: Mutex<Weak<Device>>,
}

impl Devices {
    /// The device in use on `adapter`, else a new one, as after a driver update or a reset, which
    /// leaves the old one unusable.
    pub fn on(&self, adapter: &IDXGIAdapter1) -> Result<Arc<Device>, String> {
        let gpu = luid(adapter)?;
        if let Some(device) = self.in_use()
            && device.gpu == gpu
            && !device.removed()
        {
            return Ok(device);
        }
        Device::new(adapter).map(Arc::new)
    }

    /// The stream is on `device` from here on. A switch says so only once it has succeeded, since
    /// until then the stream may go back to the device it had.
    pub fn moved_to(&self, device: &Arc<Device>) {
        *self.last.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(device);
    }

    /// The stream's device, while the stream or a session taking over still holds it.
    pub fn in_use(&self) -> Option<Arc<Device>> {
        self.last
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade()
    }
}

/// Names the GPU until Windows or its driver restarts.
fn luid(adapter: &IDXGIAdapter1) -> Result<LUID, String> {
    // SAFETY: plain query on a live adapter.
    unsafe { adapter.GetDesc1() }
        .map(|desc| desc.AdapterLuid)
        .map_err(|error| format!("could not identify the display's GPU: {error}"))
}

pub struct Device {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    gpu: LUID,
    /// How many [`Reserved`] there are.
    reserved: AtomicUsize,
}

/// Keeps captures off a device until it is dropped.
pub struct Reserved<'a>(&'a Device);

impl Drop for Reserved<'_> {
    fn drop(&mut self) {
        self.0.reserved.fetch_sub(1, Ordering::Release);
    }
}

// SAFETY: a D3D11 device is free-threaded, and its immediate context is multithread protected
// below, so the session's threads may share them.
unsafe impl Send for Device {}
unsafe impl Sync for Device {}

impl Device {
    /// A hardware device on `adapter` that FFmpeg and the video processor can use.
    pub fn new(adapter: &IDXGIAdapter1) -> Result<Self, String> {
        let gpu = luid(adapter)?;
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
        Ok(Self {
            device,
            context,
            gpu,
            reserved: AtomicUsize::new(0),
        })
    }

    /// Has the captures on the device leave it alone, to open an encoder on it. A capture waiting
    /// for a still display to change holds the device's lock all the while, so each of the many
    /// calls that open an encoder could wait as long as it does.
    pub fn reserve(&self) -> Reserved<'_> {
        self.reserved.fetch_add(1, Ordering::Release);
        Reserved(self)
    }

    /// Whether a capture has to leave the device alone for now.
    pub fn reserved(&self) -> bool {
        self.reserved.load(Ordering::Acquire) > 0
    }

    /// Whether Windows took the GPU away from it, after which every call on it fails.
    fn removed(&self) -> bool {
        // SAFETY: plain query on a live device.
        unsafe { self.device.GetDeviceRemovedReason() }.is_err()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    #[ignore = "needs a GPU with video support, which Windows' software one lacks"]
    fn a_stream_starts_on_the_last_ones_device_only_while_it_is_held() {
        let devices = Devices::default();
        assert!(devices.in_use().is_none());
        let first = devices.on(&largest_adapter().unwrap()).unwrap();
        devices.moved_to(&first);
        let second = devices.on(&largest_adapter().unwrap()).unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        drop(first);
        assert!(Arc::ptr_eq(&second, &devices.in_use().unwrap()));
        drop(second);
        assert!(devices.in_use().is_none(), "nothing keeps an idle device");
    }

    #[test]
    #[ignore = "needs a GPU with video support, which Windows' software one lacks"]
    fn a_failed_switch_to_another_gpu_leaves_the_streams_device_in_use() {
        let adapter = largest_adapter().unwrap();
        let devices = Devices::default();
        let running = Arc::new(Device {
            gpu: LUID::default(),
            ..Device::new(&adapter).unwrap()
        });
        devices.moved_to(&running);
        let other = devices.on(&adapter).unwrap();
        assert!(!Arc::ptr_eq(&running, &other));
        drop(other);
        assert!(Arc::ptr_eq(&running, &devices.in_use().unwrap()));
    }
}
