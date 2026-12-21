//! The hidden top-level window survives between launcher windows so it receives
//! shell broadcasts and owns the same timers and wake target throughout.
use super::{CursorKind, PlatformControl, PlatformEvent, PlatformProxy, TimerKind, TrayState};
use anyhow::{Context, Result};
use deskstream_launcher::{
    chrome::{self, Bar, Edge, Region},
    ui::{InputEvent, Key},
};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use windows::Win32::{
    Foundation::{HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
    Graphics::{Dwm::*, Gdi::*},
    System::{
        DataExchange::{
            CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
        },
        LibraryLoader::GetModuleHandleW,
        Memory::{GlobalLock, GlobalSize, GlobalUnlock},
        Registry::{HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW},
    },
    UI::{
        HiDpi::*,
        Input::KeyboardAndMouse::*,
        Shell::{
            NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
        },
        WindowsAndMessaging::*,
    },
};
use windows_core::{BOOL, HSTRING, PCWSTR, w};

const TRAY_CLASS: PCWSTR = w!("deskstream.tray");
const WINDOW_CLASS: PCWSTR = w!("deskstream.launcher");
const WM_APP_WAKE: u32 = WM_APP + 1;
const WM_APP_TRAY: u32 = WM_APP + 2;
const WM_APP_REDRAW: u32 = WM_APP + 3;
const WM_MOUSELEAVE: u32 = 0x02a3;

static TRAY_HWND: AtomicUsize = AtomicUsize::new(0);
static WAKE_PENDING: AtomicBool = AtomicBool::new(false);

pub fn proxy() -> PlatformProxy {
    PlatformProxy(Arc::new(|| {
        let hwnd = TRAY_HWND.load(Ordering::Acquire);
        // The initial Wake drains anything sent before publishing the handle.
        if hwnd != 0
            && !WAKE_PENDING.swap(true, Ordering::AcqRel)
            && let Err(error) = post(HWND(hwnd as _), WM_APP_WAKE)
        {
            WAKE_PENDING.store(false, Ordering::Release);
            tracing::warn!("could not wake launcher: {error}");
        }
    }))
}

fn post(hwnd: HWND, message: u32) -> windows_core::Result<()> {
    // SAFETY: these messages carry no pointers across threads.
    unsafe { PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(0)) }
}

type Handler = Box<dyn FnMut(PlatformEvent, &mut dyn PlatformControl)>;

thread_local! {
    static SHELL: Shell = Shell::default();
}

#[derive(Default)]
struct Shell {
    handler: RefCell<Option<Handler>>,
    events: RefCell<VecDeque<PlatformEvent>>,
    error: Cell<Option<anyhow::Error>>,
    quitting: Cell<bool>,
    instance: Cell<HINSTANCE>,
    taskbar_created: Cell<u32>,
    tray_hwnd: Cell<HWND>,
    icon: Cell<HICON>,
    tray: RefCell<TrayState>,
    window: RefCell<Window>,
}

#[derive(Default)]
struct Window {
    hwnd: Option<HWND>,
    min_size: (f32, f32),
    bar: Bar,
    cursor: Option<CursorKind>,
    minimized: bool,
    tracking: bool,
    high_surrogate: Option<u16>,
    redraw_pending: bool,
    frame: Frame,
}

impl Shell {
    fn emit(mut self: &Self, event: PlatformEvent) {
        self.events.borrow_mut().push_back(event);
        // ShowWindow, DestroyWindow and clipboard access can synchronously
        // call back into either procedure. Only the outer call drains.
        let Ok(mut slot) = self.handler.try_borrow_mut() else {
            return;
        };
        if let Some(handler) = slot.as_mut() {
            while !self.quitting.get() {
                let Some(next) = self.events.borrow_mut().pop_front() else {
                    break;
                };
                handler(next, &mut self);
            }
        }
    }

    fn hwnd(&self) -> Option<HWND> {
        self.window.borrow().hwnd
    }

    fn notify(&self, add: bool) {
        let mut data = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.tray_hwnd.get(),
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_APP_TRAY,
            hIcon: self.icon.get(),
            ..Default::default()
        };
        for (out, ch) in data.szTip.iter_mut().zip("deskstream".encode_utf16()) {
            *out = ch;
        }
        let op = if add { NIM_ADD } else { NIM_DELETE };
        // Explorer may still be starting at sign-in. TaskbarCreated retries the add.
        if !unsafe { Shell_NotifyIconW(op, &data) }.as_bool() {
            tracing::warn!("tray icon operation {op:?} failed");
        }
    }
}

pub fn run(
    initial_light: bool,
    handler: impl FnMut(PlatformEvent, &mut dyn PlatformControl) + 'static,
) -> Result<()> {
    // The process may already have a DPI context from its manifest.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    SHELL.with(|mut shell| {
        // SAFETY: both classes and their shared resource icon live for the process.
        unsafe {
            let instance: HINSTANCE = GetModuleHandleW(None)?.into();
            shell.instance.set(instance);
            let icon = LoadIconW(Some(instance), PCWSTR(1 as _))
                .or_else(|_| LoadIconW(None, IDI_APPLICATION))?;
            shell.icon.set(icon);
            let taskbar = RegisterWindowMessageW(w!("TaskbarCreated"));
            if taskbar == 0 {
                return Err(windows_core::Error::from_thread()).context("register TaskbarCreated");
            }
            shell.taskbar_created.set(taskbar);
            let classes: [(PCWSTR, WNDPROC); 2] = [
                (TRAY_CLASS, Some(tray_proc)),
                (WINDOW_CLASS, Some(window_proc)),
            ];
            for (name, procedure) in classes {
                let class = WNDCLASSW {
                    hInstance: instance,
                    hIcon: icon,
                    lpszClassName: name,
                    lpfnWndProc: procedure,
                    style: CS_DBLCLKS,
                    ..Default::default()
                };
                if RegisterClassW(&class) == 0 {
                    return Err(windows_core::Error::from_thread())
                        .context("register launcher class");
                }
            }
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                TRAY_CLASS,
                w!("deskstream"),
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
            .context("create tray window")?;
            shell.tray_hwnd.set(hwnd);
            shell.notify(true);
            TRAY_HWND.store(hwnd.0 as usize, Ordering::Release);
        }
        shell.handler.replace(Some(Box::new(handler)));
        let theme = PlatformEvent::SystemThemeChanged(system_light(initial_light));
        shell.events.borrow_mut().push_front(theme);
        shell.emit(PlatformEvent::Wake);
        let result = message_loop();
        shell.quitting.set(true);
        TRAY_HWND.store(0, Ordering::Release);
        shell.notify(false);
        shell.close_window();
        // SAFETY: destroying the tray window also cancels its remaining timers.
        if let Err(error) = unsafe { DestroyWindow(shell.tray_hwnd.get()) } {
            tracing::warn!("could not destroy tray window: {error}");
        }
        shell.handler.take();
        result?;
        if let Some(error) = shell.error.take() {
            return Err(error);
        }
        Ok(())
    })
}

fn message_loop() -> Result<()> {
    let mut msg = MSG::default();
    // SAFETY: retrieve and dispatch this thread's messages unchanged.
    unsafe {
        loop {
            match GetMessageW(&mut msg, None, 0, 0).0 {
                -1 => {
                    return Err(windows_core::Error::from_thread()).context("get launcher message");
                }
                0 => return Ok(()),
                _ => {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }
}

fn system_light(fallback: bool) -> bool {
    let mut value = 0u32;
    let mut bytes = size_of::<u32>() as u32;
    // SAFETY: the requested DWORD fits the output buffer.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut value).cast()),
            Some(&mut bytes),
        )
    };
    if status.is_ok() { value != 0 } else { fallback }
}

const TIMERS: [TimerKind; 6] = [
    TimerKind::Retell,
    TimerKind::Pin,
    TimerKind::Permissions,
    TimerKind::HostCopied,
    TimerKind::Animation,
    TimerKind::Updates,
];

unsafe extern "system" fn tray_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    SHELL.with(|shell| {
        match msg {
            WM_APP_WAKE => {
                WAKE_PENDING.store(false, Ordering::Release);
                shell.emit(PlatformEvent::Wake);
            }
            WM_APP_TRAY => match l.0 as u32 {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => shell.emit(PlatformEvent::TrayOpen),
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    // TrackPopupMenuEx pumps messages. Keep no borrow of live tray state.
                    let state = shell.tray.borrow().clone();
                    match popup(hwnd, &state) {
                        // A nested wake may have reassigned the selected index.
                        Ok(Some(PlatformEvent::TrayAct(i)))
                            if state.hosts.get(i) != shell.tray.borrow().hosts.get(i) => {}
                        Ok(Some(event)) => shell.emit(event),
                        Ok(None) => (),
                        Err(error) => tracing::warn!("could not show tray menu: {error}"),
                    }
                }
                _ => (),
            },
            WM_TIMER => {
                if let Some(&kind) = TIMERS.get(w.0.wrapping_sub(1)) {
                    if kind == TimerKind::HostCopied {
                        cancel_timer(hwnd, w.0);
                    }
                    shell.emit(PlatformEvent::Timer(kind));
                }
            }
            WM_SETTINGCHANGE => {
                // SAFETY: Windows supplies a null or terminated section name for this message.
                if l.0 != 0
                    && unsafe { PCWSTR(l.0 as _).as_wide() == w!("ImmersiveColorSet").as_wide() }
                {
                    shell.emit(PlatformEvent::SystemThemeChanged(system_light(true)));
                }
            }
            m if m == shell.taskbar_created.get() => shell.notify(true),
            WM_CLOSE => shell.emit(PlatformEvent::TrayQuit),
            _ => return unsafe { DefWindowProcW(hwnd, msg, w, l) },
        }
        LRESULT(0)
    })
}

fn cancel_timer(hwnd: HWND, id: usize) {
    // Closing the window also cancels HostCopied when it has already expired.
    if let Err(error) = unsafe { KillTimer(Some(hwnd), id) } {
        tracing::debug!("could not cancel launcher timer {id}: {error}");
    }
}

struct Menu(HMENU);

impl Drop for Menu {
    fn drop(&mut self) {
        if let Err(error) = unsafe { DestroyMenu(self.0) } {
            tracing::warn!("could not destroy tray menu: {error}");
        }
    }
}

fn popup(hwnd: HWND, state: &TrayState) -> Result<Option<PlatformEvent>> {
    use PlatformEvent::*;
    // SAFETY: the local menu owns the handle until tracking finishes. Windows
    // copies each label. Escape menu mnemonics in user-supplied names.
    unsafe {
        let menu = Menu(CreatePopupMenu()?);
        let mut actions = Vec::new();
        let mut item = |label: &str, enabled, event| {
            let flags = if enabled {
                MF_STRING
            } else {
                MF_STRING | MF_GRAYED
            };
            actions.push(event);
            AppendMenuW(
                menu.0,
                flags,
                actions.len(),
                &HSTRING::from(label.replace('&', "&&")),
            )
        };
        let separator = || AppendMenuW(menu.0, MF_SEPARATOR, 0, None);
        item("Open deskstream", true, TrayOpen)?;
        if !state.host_status.is_empty() {
            separator()?;
            item(&state.host_status, true, TrayOpenHost)?;
            item("Pair a device…", state.host_running, TrayPairHost)?;
        }
        if !state.hosts.is_empty() {
            separator()?;
            for (index, host) in state.hosts.iter().enumerate() {
                item(&host.title, host.enabled, TrayAct(index))?;
            }
        }
        separator()?;
        let quit = if state.busy {
            "Quit (end the session first)"
        } else {
            "Quit"
        };
        item(quit, !state.busy, TrayQuit)?;
        let mut point = POINT::default();
        GetCursorPos(&mut point)?;
        // The foreground call and trailing message let clicks outside dismiss the menu.
        let _ = SetForegroundWindow(hwnd);
        let flags = TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON;
        let id = TrackPopupMenuEx(menu.0, flags.0, point.x, point.y, hwnd, None).0;
        if let Err(error) = post(hwnd, WM_NULL) {
            tracing::warn!("could not finish tray menu tracking: {error}");
        }
        Ok(if id > 0 {
            actions.into_iter().nth(id as usize - 1)
        } else {
            None
        })
    }
}

impl PlatformControl for &Shell {
    fn open_window(&mut self, size: (f32, f32), min_size: (f32, f32), light: bool) {
        self.window.borrow_mut().min_size = min_size;
        match create_window(self.instance.get(), size) {
            Ok(hwnd) => {
                self.window.borrow_mut().hwnd = Some(hwnd);
                style_window(hwnd, light);
                unsafe {
                    let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
                }
                self.resized(hwnd);
            }
            Err(error) => {
                self.error
                    .set(Some(error.context("create launcher window")));
                self.quit();
            }
        }
    }

    fn close_window(&mut self) {
        let hwnd = self.window.take().hwnd;
        if let Some(hwnd) = hwnd
            && let Err(error) = unsafe { DestroyWindow(hwnd) }
        {
            tracing::warn!("could not destroy launcher window: {error}");
        }
    }

    fn minimize_window(&mut self) {
        if let Some(hwnd) = self.hwnd() {
            unsafe {
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
            }
        }
    }

    fn focus_window(&mut self) {
        if let Some(hwnd) = self.hwnd() {
            unsafe {
                if IsIconic(hwnd).as_bool() {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                // Windows may deny foreground activation from a background process.
                let _ = SetForegroundWindow(hwnd);
            }
        }
    }

    // HTCAPTION starts the native move loop, including snap.
    fn start_window_drag(&mut self) {}

    fn set_window_theme(&mut self, light: bool) {
        if let Some(hwnd) = self.hwnd() {
            set_dark_frame(hwnd, !light);
        }
    }

    fn set_cursor(&mut self, cursor: CursorKind) {
        self.window.borrow_mut().cursor = Some(cursor);
        if self.window.borrow().tracking {
            apply_cursor(cursor);
        }
    }

    fn set_bar(&mut self, bar: Bar) {
        self.window.borrow_mut().bar = bar;
    }

    fn request_redraw(&mut self) {
        if let Some(hwnd) = self.hwnd() {
            self.redraw(hwnd);
        }
    }

    fn present(&mut self, pixels: &[u8], width_px: u32, height_px: u32) {
        if let Some(hwnd) = self.hwnd() {
            self.window
                .borrow_mut()
                .frame
                .update(pixels, width_px, height_px);
            if !unsafe { InvalidateRect(Some(hwnd), None, false) }.as_bool() {
                tracing::warn!("could not invalidate launcher window");
            }
        }
    }

    fn set_tray(&mut self, state: TrayState) {
        self.tray.replace(state);
    }

    fn set_timer(&mut self, kind: TimerKind, interval: Option<Duration>) {
        let id = TIMERS.iter().position(|&k| k == kind).expect("known timer") + 1;
        let hwnd = self.tray_hwnd.get();
        if let Some(interval) = interval {
            let ms = interval.as_millis().clamp(1, u32::MAX as u128) as u32;
            if unsafe { SetTimer(Some(hwnd), id, ms, None) } == 0 {
                tracing::warn!("could not set launcher timer {kind:?}");
            }
        } else {
            cancel_timer(hwnd, id);
        }
    }

    fn request_paste(&mut self) {
        match clipboard_text() {
            Ok(Some(text)) => self.emit(PlatformEvent::Input(InputEvent::Paste(text))),
            Ok(None) => (),
            Err(error) => tracing::warn!("could not paste text: {error:#}"),
        }
    }

    fn quit(&mut self) {
        if !self.quitting.replace(true) {
            unsafe {
                PostQuitMessage(0);
            }
        }
    }
}

fn create_window(instance: HINSTANCE, size: (f32, f32)) -> Result<HWND> {
    let mut point = POINT::default();
    let mut monitor = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: the monitor queries write to local buffers and the class
    // belongs to this instance. Center in physical work-area coordinates.
    unsafe {
        // Use the primary monitor if the input desktop is unavailable.
        let _ = GetCursorPos(&mut point);
        let display = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(display, &mut monitor).ok()?;
        let mut dpi = 0;
        let mut dpi_y = 0;
        if GetDpiForMonitor(display, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y).is_err() {
            dpi = GetDpiForSystem();
        }
        let scale = dpi as f32 / 96.0;
        let work = monitor.rcWork;
        // Centering an oversized default would put the title bar off screen.
        let width = ((size.0 * scale).round() as i32).min(work.right - work.left);
        let height = ((size.1 * scale).round() as i32).min(work.bottom - work.top);
        let x = work.left + (work.right - work.left - width) / 2;
        let y = work.top + (work.bottom - work.top - height) / 2;
        Ok(CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            WINDOW_CLASS,
            w!("deskstream"),
            WS_POPUP | WS_THICKFRAME | WS_MINIMIZEBOX | WS_SYSMENU | WS_CLIPCHILDREN,
            x,
            y,
            width,
            height,
            None,
            None,
            Some(instance),
            None,
        )?)
    }
}

fn style_window(hwnd: HWND, light: bool) {
    // MARGINS is four signed widths (left, right, top, bottom). The generated
    // binding also requires the otherwise unused Win32_UI_Controls feature.
    windows_core::link!("dwmapi.dll" "system" fn DwmExtendFrameIntoClientArea(hwnd: HWND, margins: *const [i32; 4]) -> windows_core::HRESULT);
    let corners = DWMWCP_ROUND;
    // Both hints are optional on older versions of Windows.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&raw const corners).cast(),
            size_of_val(&corners) as u32,
        );
        let _ = DwmExtendFrameIntoClientArea(hwnd, &[0, 0, 0, 1]);
    }
    set_dark_frame(hwnd, !light);
}

fn set_dark_frame(hwnd: HWND, dark: bool) {
    let dark = BOOL::from(dark);
    // The immersive frame attribute is unsupported on early Windows 10 builds.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&raw const dark).cast(),
            size_of::<BOOL>() as u32,
        );
    }
}

#[derive(Default)]
struct Frame {
    bgra: Vec<u8>,
    width: i32,
    height: i32,
}

impl Frame {
    fn update(&mut self, pixels: &[u8], width: u32, height: u32) {
        assert_eq!(pixels.len(), width as usize * height as usize * 4);
        self.width = width as i32;
        self.height = height as i32;
        self.bgra.resize(pixels.len(), 0);
        let (output, _) = self.bgra.as_chunks_mut::<4>();
        for (dst, &[r, g, b, a]) in output.iter_mut().zip(pixels.as_chunks::<4>().0) {
            *dst = [b, g, r, a];
        }
    }

    fn blit(&self, dc: HDC) {
        if self.bgra.is_empty() {
            return;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: self.width,
                biHeight: -self.height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: the top-down DIB describes the retained bytes exactly.
        let lines = unsafe {
            StretchDIBits(
                dc,
                0,
                0,
                self.width,
                self.height,
                0,
                0,
                self.width,
                self.height,
                Some(self.bgra.as_ptr().cast()),
                &info,
                DIB_RGB_COLORS,
                SRCCOPY,
            )
        };
        if lines == 0 {
            tracing::debug!("launcher paint copied no lines");
        }
    }
}

impl Shell {
    fn redraw(&self, hwnd: HWND) {
        let mut window = self.window.borrow_mut();
        if !window.redraw_pending && !window.minimized {
            match post(hwnd, WM_APP_REDRAW) {
                Ok(()) => window.redraw_pending = true,
                Err(error) => tracing::warn!("could not schedule launcher redraw: {error}"),
            }
        }
    }

    fn resized(&self, hwnd: HWND) {
        let mut rect = RECT::default();
        if let Err(error) = unsafe { GetClientRect(hwnd, &mut rect) } {
            tracing::warn!("could not measure launcher window: {error}");
            return;
        }
        self.emit(PlatformEvent::WindowResized {
            width_px: rect.right as u32,
            height_px: rect.bottom as u32,
            scale: scale(hwnd),
        });
        self.redraw(hwnd);
    }
}

fn scale(hwnd: HWND) -> f32 {
    unsafe { GetDpiForWindow(hwnd) as f32 / 96.0 }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    SHELL.with(|shell| {
        // Creation asks for frame geometry before CreateWindowExW returns.
        match msg {
            WM_NCCALCSIZE => return LRESULT(0),
            WM_GETMINMAXINFO => {
                let (width, height) = shell.window.borrow().min_size;
                let scale = scale(hwnd);
                // SAFETY: WM_GETMINMAXINFO supplies writable tracking bounds.
                unsafe {
                    (*(l.0 as *mut MINMAXINFO)).ptMinTrackSize = POINT {
                        x: (width * scale).ceil() as i32,
                        y: (height * scale).ceil() as i32,
                    };
                }
                return LRESULT(0);
            }
            _ => (),
        }
        if shell.hwnd() != Some(hwnd) {
            return unsafe { DefWindowProcW(hwnd, msg, w, l) };
        }
        match msg {
            WM_NCHITTEST => {
                let bar = shell.window.borrow().bar;
                return LRESULT(hit_test(hwnd, bar, point(l)) as isize);
            }
            WM_CLOSE => shell.emit(PlatformEvent::WindowCloseRequested),
            WM_SIZE => {
                let minimized = w.0 as u32 == SIZE_MINIMIZED;
                let was_minimized = shell.window.borrow().minimized;
                if minimized != was_minimized {
                    shell.window.borrow_mut().minimized = minimized;
                    shell.emit(PlatformEvent::WindowMinimized(minimized));
                }
                if !minimized {
                    shell.resized(hwnd);
                }
            }
            WM_DPICHANGED => {
                // SAFETY: copy Windows' suggested bounds before SetWindowPos reenters.
                let r = unsafe { *(l.0 as *const RECT) };
                if let Err(error) = unsafe {
                    SetWindowPos(
                        hwnd,
                        None,
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                } {
                    tracing::warn!("could not apply launcher DPI change: {error}");
                }
                // A scale change need not change the physical size.
                shell.resized(hwnd);
            }
            WM_ACTIVATE => {
                let focused = w.0 as u32 & 0xffff != WA_INACTIVE;
                if !focused {
                    shell.window.borrow_mut().high_surrogate = None;
                }
                shell.emit(PlatformEvent::WindowFocused(focused));
            }
            WM_APP_REDRAW => {
                shell.window.borrow_mut().redraw_pending = false;
                shell.emit(PlatformEvent::Redraw);
            }
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                // SAFETY: only the blit borrows the frame. BeginPaint can send messages.
                unsafe {
                    let dc = BeginPaint(hwnd, &mut paint);
                    shell.window.borrow().frame.blit(dc);
                    let _ = EndPaint(hwnd, &paint);
                }
            }
            WM_SETCURSOR if l.0 as u32 & 0xffff == HTCLIENT => {
                let cursor = shell.window.borrow().cursor.unwrap_or(CursorKind::Default);
                apply_cursor(cursor);
                return LRESULT(1);
            }
            WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_LBUTTONUP => {
                let point = point(l);
                let scale = scale(hwnd);
                let (x, y) = (point.x as f32 / scale, point.y as f32 / scale);
                let event = match msg {
                    WM_MOUSEMOVE => {
                        if !shell.window.borrow().tracking {
                            let mut track = TRACKMOUSEEVENT {
                                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                                dwFlags: TME_LEAVE,
                                hwndTrack: hwnd,
                                ..Default::default()
                            };
                            match unsafe { TrackMouseEvent(&mut track) } {
                                Ok(()) => shell.window.borrow_mut().tracking = true,
                                Err(error) => {
                                    tracing::warn!("could not track mouse leave: {error}")
                                }
                            }
                        }
                        InputEvent::PointerMoved { x, y }
                    }
                    WM_LBUTTONUP => {
                        // Capture may already have moved to another window.
                        if unsafe { GetCapture() } == hwnd {
                            unsafe {
                                let _ = ReleaseCapture();
                            }
                        }
                        InputEvent::PointerUp { x, y }
                    }
                    _ => {
                        unsafe {
                            SetCapture(hwnd);
                        }
                        if msg == WM_LBUTTONDBLCLK {
                            InputEvent::PointerDoubleClick { x, y }
                        } else {
                            InputEvent::PointerDown { x, y }
                        }
                    }
                };
                shell.emit(PlatformEvent::Input(event));
            }
            WM_MOUSELEAVE => {
                shell.window.borrow_mut().tracking = false;
                shell.emit(PlatformEvent::Input(InputEvent::PointerExited));
            }
            WM_MOUSEWHEEL => {
                // Positive wheel motion scrolls up. Preserve fractional notches.
                let delta_y = -((w.0 >> 16) as i16 as f32) * 48.0 / WHEEL_DELTA as f32;
                shell.emit(PlatformEvent::Input(InputEvent::Scroll { delta_y }));
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                if let Some(event) = key_down(VIRTUAL_KEY(w.0 as u16), l.0 & (1 << 30) != 0) {
                    shell.emit(PlatformEvent::Input(event));
                } else {
                    return unsafe { DefWindowProcW(hwnd, msg, w, l) };
                }
            }
            WM_CHAR => {
                let text = character(&mut shell.window.borrow_mut().high_surrogate, w.0 as u16);
                if let Some(ch) = text {
                    shell.emit(PlatformEvent::Input(InputEvent::TextInput(ch.to_string())));
                }
            }
            _ => return unsafe { DefWindowProcW(hwnd, msg, w, l) },
        }
        LRESULT(0)
    })
}

fn point(l: LPARAM) -> POINT {
    POINT {
        x: i32::from(l.0 as i16),
        y: i32::from((l.0 >> 16) as i16),
    }
}

fn hit_test(hwnd: HWND, bar: Bar, mut point: POINT) -> u32 {
    let mut client = RECT::default();
    // SAFETY: both out parameters are local to this query.
    let (dpi, border) = unsafe {
        if !ScreenToClient(hwnd, &mut point).as_bool() || GetClientRect(hwnd, &mut client).is_err()
        {
            return HTCLIENT;
        }
        let dpi = GetDpiForWindow(hwnd);
        let border = GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi)
            + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi);
        (dpi, border)
    };
    match chrome::region(
        bar,
        (point.x as f32, point.y as f32),
        (client.right as f32, client.bottom as f32),
        dpi as f32 / 96.0,
        border as f32,
    ) {
        Region::Client => HTCLIENT,
        Region::Caption => HTCAPTION,
        Region::Edge(Edge::Left) => HTLEFT,
        Region::Edge(Edge::Right) => HTRIGHT,
        Region::Edge(Edge::Top) => HTTOP,
        Region::Edge(Edge::Bottom) => HTBOTTOM,
        Region::Edge(Edge::TopLeft) => HTTOPLEFT,
        Region::Edge(Edge::TopRight) => HTTOPRIGHT,
        Region::Edge(Edge::BottomLeft) => HTBOTTOMLEFT,
        Region::Edge(Edge::BottomRight) => HTBOTTOMRIGHT,
    }
}

fn apply_cursor(cursor: CursorKind) {
    let resource = match cursor {
        CursorKind::Default => IDC_ARROW,
        CursorKind::Pointer => IDC_HAND,
        CursorKind::Text => IDC_IBEAM,
    };
    // SAFETY: system cursors are shared and never destroyed by the launcher.
    unsafe {
        if let Ok(cursor) = LoadCursorW(None, resource) {
            SetCursor(Some(cursor));
        }
    }
}

fn key_down(vk: VIRTUAL_KEY, repeat: bool) -> Option<InputEvent> {
    let pressed = |vk: VIRTUAL_KEY| unsafe { GetKeyState(vk.0.into()) < 0 };
    let shift = pressed(VK_SHIFT);
    let command = pressed(VK_CONTROL);
    // Leave system shortcuts and AltGr text entry to Windows.
    if pressed(VK_MENU) {
        return None;
    }
    let key = match vk {
        VK_RETURN if !repeat => Key::Enter,
        VK_SPACE if !repeat => Key::Space,
        VK_ESCAPE => Key::Escape,
        VK_TAB => Key::Tab,
        VK_BACK => Key::Backspace,
        VK_DELETE => Key::Delete,
        VK_LEFT => Key::Left,
        VK_RIGHT => Key::Right,
        VK_HOME => Key::Home,
        VK_END => Key::End,
        VK_A if command => Key::A,
        VK_C if command => Key::C,
        VK_V if command => Key::V,
        VK_X if command => Key::X,
        _ => return None,
    };
    Some(InputEvent::KeyDown {
        key,
        shift,
        command,
    })
}

fn character(high: &mut Option<u16>, unit: u16) -> Option<char> {
    let first = high.take();
    match unit {
        0..=0x1f | 0x7f => None,
        0xd800..=0xdbff => {
            *high = Some(unit);
            None
        }
        0xdc00..=0xdfff => char::decode_utf16([first?, unit]).next()?.ok(),
        _ => char::from_u32(unit.into()),
    }
}

fn clipboard_text() -> Result<Option<String>> {
    const CF_UNICODETEXT: u32 = 13;
    // SAFETY: the clipboard stays open until the locked block is released.
    // Bound reads by the allocation even if the owner omitted the terminator.
    unsafe {
        if IsClipboardFormatAvailable(CF_UNICODETEXT).is_err() {
            return Ok(None);
        }
        OpenClipboard(None).context("open clipboard")?;
        let result = (|| {
            let handle = HGLOBAL(GetClipboardData(CF_UNICODETEXT)?.0);
            let len = GlobalSize(handle) / size_of::<u16>();
            let ptr = GlobalLock(handle);
            anyhow::ensure!(!ptr.is_null(), "could not lock clipboard data");
            let units = std::slice::from_raw_parts(ptr.cast::<u16>(), len);
            let end = units.iter().position(|&c| c == 0).unwrap_or(len);
            let text = String::from_utf16_lossy(&units[..end]);
            // The final unlock returns zero even on success.
            let _ = GlobalUnlock(handle);
            Ok(Some(text))
        })();
        CloseClipboard().context("close clipboard")?;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[test]
    fn synchronous_events_wait_until_the_handler_returns() {
        let trace = Rc::new(RefCell::new(Vec::new()));
        let record = trace.clone();
        SHELL.with(|shell| {
            shell
                .handler
                .replace(Some(Box::new(move |event, _| match event {
                    PlatformEvent::Wake => {
                        record.borrow_mut().push("start");
                        SHELL.with(|s| {
                            s.emit(PlatformEvent::WindowFocused(true));
                            s.emit(PlatformEvent::Redraw);
                        });
                        record.borrow_mut().push("end");
                    }
                    PlatformEvent::WindowFocused(true) => record.borrow_mut().push("focus"),
                    PlatformEvent::Redraw => record.borrow_mut().push("draw"),
                    other => panic!("unexpected event {other:?}"),
                })));
            shell.emit(PlatformEvent::Wake);
            shell.handler.take();
        });
        assert_eq!(*trace.borrow(), ["start", "end", "focus", "draw"]);
    }

    #[test]
    fn close_releases_the_expose_buffer() {
        let shell = Shell::default();
        shell
            .window
            .borrow_mut()
            .frame
            .update(&[32, 16, 0, 64], 1, 1);
        assert_eq!(shell.window.borrow().frame.bgra, [0, 16, 32, 64]);
        (&shell).close_window();
        assert_eq!(shell.window.borrow().frame.bgra.capacity(), 0);
    }

    #[test]
    fn text_keeps_spaces_and_surrogate_pairs_but_skips_shortcuts() {
        let mut high = None;
        let text: String = "a \u{16}🖥\r\u{7f}"
            .encode_utf16()
            .filter_map(|unit| character(&mut high, unit))
            .collect();
        assert_eq!(text, "a 🖥");
    }
}
