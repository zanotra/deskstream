//! The session's windows: Win32 windows on the main thread, each showing one of the session's
//! streams, with the keyboard captured through a low-level hook while one has focus so system
//! shortcuts reach the host, and the mouse taken from each window's own messages. The host's
//! pointer is drawn as a local cursor rather than in the video, so it moves without waiting for
//! the network.
//!
//! The first window shows stream 0 and is the session's: closing it ends the session. Each other
//! window shows a stream of its own, which closing it closes.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use deskstream_net::client::{ClientSession, ClientStream};
use deskstream_proto::control::{CursorImage, Slot, StreamInfo, Target, VirtualMode};
use deskstream_proto::input::MouseButton;
use tokio::sync::watch;
use tracing::debug;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow,
    ScreenToClient,
};
use windows::Win32::Media::{TIMERR_NOERROR, timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetCapture, MAPVK_VK_TO_VSC_EX, MapVirtualKeyW, ReleaseCapture, SetCapture, TME_LEAVE,
    TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::Shell::{DragFinish, DragQueryFileW, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DispatchMessageW, GWL_STYLE, GetClientRect,
    GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowLongW, GetWindowPlacement, HC_ACTION,
    HCURSOR, HTCLIENT, HWND_TOP, IDC_ARROW, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_UP, LoadCursorW,
    LoadIconW, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SIZE_MINIMIZED,
    SPI_GETCLIENTAREAANIMATION, SW_HIDE, SW_SHOW, SW_SHOWNORMAL, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SetCursor, SetForegroundWindow, SetWindowLongW, SetWindowPlacement, SetWindowPos,
    SetWindowsHookExW, ShowWindow, SystemParametersInfoW, TranslateMessage, UnhookWindowsHookEx,
    WA_INACTIVE, WH_KEYBOARD_LL, WINDOWPLACEMENT, WM_ACTIVATE, WM_APP, WM_CLOSE, WM_DESTROY,
    WM_DPICHANGED, WM_DROPFILES, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_SETCURSOR, WM_SIZE, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW, WS_EX_ACCEPTFILES,
    WS_OVERLAPPEDWINDOW, WS_POPUP, WindowFromPoint, XBUTTON1,
};
use windows_core::{HSTRING, PCWSTR, w};

mod others;

use others::{Event, Place, close_window, handle_events, open_at_connect, open_window, tell_main};

use super::cursor::OwnedCursor;
use super::d3d::Device;
use super::monitor::Monitor;
use super::render::{WinPipeline, WindowHandle};
use crate::data::Data;
use crate::displays::AtConnect;
use crate::geometry::{Rect, normalize};
use crate::menu::Menu;
use crate::pointer;
use crate::render::{self, Feed, Shared};
use crate::session::Videos;
use crate::settings::{SessionSettings, Window as WindowSettings};
use crate::stats::Summary;
use crate::window::{Command, Delta, Ending, Event as WindowEvent, Position, Show, Spot, Window};
use crate::windows::Windows;
use crate::{Ended, View};

/// Posted when the host's pointer changes shape or hides, or the video changes size.
const WM_POINTER_CHANGED: u32 = WM_APP + 2;
/// Posted to the session's window when [`Event`]s wait for it.
const WM_EVENTS: u32 = WM_APP + 3;
/// The pointer left the window. The windows crate has it only with the large common controls
/// feature.
const WM_MOUSELEAVE: u32 = 0x02a3;
/// How far a new window sits from the one that asked for it, in pixels.
const CASCADE: i32 = 32;

/// Posts `message` to `window`, from any thread.
fn post(window: WindowHandle, message: u32) {
    // SAFETY: posting to a window that may already be gone fails harmlessly.
    let _ = unsafe {
        PostMessageW(
            Some(HWND(window.0 as *mut _)),
            message,
            WPARAM(0),
            LPARAM(0),
        )
    };
}

fn handle(hwnd: HWND) -> WindowHandle {
    WindowHandle(hwnd.0 as isize)
}

/// The window's pixels per DIP, from its display's scale.
fn scale(hwnd: HWND) -> f32 {
    // SAFETY: plain call; it gives 0 for a window that is gone.
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 { 1.0 } else { dpi as f32 / 96.0 }
}

/// Whether Settings > Accessibility > Visual effects > Animation effects is off.
fn reduced_motion() -> bool {
    let mut on = windows_core::BOOL(1);
    // SAFETY: the setting is a BOOL written to the pointer given.
    let read = unsafe {
        SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&raw mut on).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    // Unreadable means an unusual Windows; animating is its default.
    read.is_ok() && !on.as_bool()
}

/// Where a mouse message's `lparam` puts the pointer, in the window's pixels.
fn client(lparam: LPARAM) -> (i32, i32) {
    (
        lparam.0 as u16 as i16 as i32,
        (lparam.0 >> 16) as u16 as i16 as i32,
    )
}

pub fn enable_dpi_awareness() {
    // SAFETY: plain call. It fails only when awareness was already set, which is fine.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

/// One window and the stream it shows.
struct State {
    hwnd: HWND,
    controls: Rc<Window>,
    windowed: Option<WINDOWPLACEMENT>,
    host_pointer: watch::Receiver<Option<CursorImage>>,
    /// The host's pointer at `pointer_scale` window pixels per video pixel.
    shown_pointer: HostPointer,
    pointer_scale: f64,
    /// The stream, for switching from the display it shows.
    stream: watch::Receiver<StreamInfo>,
    /// Whether Windows will say when the pointer leaves the window, which the menu's button
    /// fades on.
    leave_tracked: bool,
    /// The stream of a window other than the session's, which dropping closes.
    own: Option<Own>,
}

/// What a window other than the session's holds of its stream.
struct Own {
    stream: ClientStream,
    renderer: std::thread::JoinHandle<Summary>,
    /// Closes the window when the host closes its stream.
    closed: tokio::task::JoinHandle<()>,
}

enum HostPointer {
    /// The host hides its pointer, or has not said what it looks like. Until it does, any pointer
    /// is in the video.
    Hidden,
    Shown(OwnedCursor),
    /// The shape could not be made into a cursor; an arrow keeps the pointer usable.
    Failed,
}

impl HostPointer {
    fn handle(&self) -> Option<HCURSOR> {
        match self {
            Self::Hidden => None,
            Self::Shown(cursor) => Some(cursor.handle()),
            // SAFETY: loads a shared system cursor.
            Self::Failed => unsafe { LoadCursorW(None, IDC_ARROW) }.ok(),
        }
    }
}

/// Window creation can re-enter Win32. Keep its inputs alive outside the App borrow.
struct Common {
    session: Arc<ClientSession>,
    render: Arc<render::Session>,
    runtime: tokio::runtime::Handle,
    main: HWND,
    events: Arc<Mutex<Vec<Event>>>,
    settings: SessionSettings,
    made: Option<VirtualMode>,
    data: Data,
}

struct App {
    common: Rc<Common>,
    windows: Vec<State>,
    shown: Arc<Windows>,
    /// What each video mode asks for on the session's screen.
    videos: Videos,
    /// The windows to open at connect, as the host makes displays for them.
    at_connect: AtConnect<Monitor>,
    /// The window that asked to remove a display last, which hears if the host would not.
    removing: Option<HWND>,
    /// The session window a drag is over, or was last while it is over anything else.
    dragged_over: Option<HWND>,
    /// Render threads of windows that closed, joined once the session ends.
    closed: Vec<std::thread::JoinHandle<Summary>>,
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

/// Runs `f` on the session's windows. Win32 calls that send messages re-enter the window
/// procedure, so `f` must not make them; a re-entrant call finds the state busy and does nothing.
fn with_app<R>(f: impl FnOnce(&mut App) -> R) -> Option<R> {
    APP.with(|app| app.try_borrow_mut().ok()?.as_mut().map(f))
}

/// Runs `f` on window `hwnd`, as [`with_app`] does.
fn with_state<R>(hwnd: HWND, f: impl FnOnce(&mut State) -> R) -> Option<R> {
    with_app(|app| app.window(hwnd).map(f)).flatten()
}

/// What the session's first window starts from.
pub struct Start {
    pub session: Arc<ClientSession>,
    pub device: Device,
    pub feed: Feed,
    pub view: View,
    pub work_area: Rect,
    pub shown: Arc<Windows>,
    pub made: Option<VirtualMode>,
    pub videos: Videos,
    /// How many displays the session asked the host to make.
    pub asked: usize,
    /// The monitors other than the one the session's window opens on, which the windows opened
    /// at connect fill.
    pub free_monitors: Vec<Monitor>,
}

/// Keeps Windows at 1 ms timer resolution while a session runs so QUIC timers and render
/// wakeups do not quantize to the default 15.625 ms system tick.
struct TimerResolution {
    active: bool,
}

impl TimerResolution {
    fn new() -> Self {
        // SAFETY: plain WinMM call; matched by timeEndPeriod(1) in Drop when TIMERR_NOERROR.
        let active = unsafe { timeBeginPeriod(1) } == TIMERR_NOERROR;
        if !active {
            debug!("could not request 1 ms Windows timer resolution");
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

/// Shows the session until the user closes its window or the session ends.
pub fn run(runtime: &tokio::runtime::Runtime, start: Start, data: &Data) -> Result<Ended> {
    let _timer = TimerResolution::new();
    let Start {
        session,
        device,
        feed,
        view,
        work_area,
        shown,
        made,
        videos,
        asked,
        free_monitors,
    } = start;
    let shared = Arc::new(new_shared(&view.settings, &feed, videos.clone()));
    let hwnd = create(&title(&session.host_name), work_area.centered(1280, 720))?;
    // Enter borderless fullscreen before creating the swap chain so DXGI allocates at the full
    // monitor size on a WS_POPUP window without an initial ResizeBuffers.
    let windowed = enter_fullscreen(hwnd);
    shared.set_fullscreen(windowed.is_some());
    let mut client = RECT::default();
    // SAFETY: valid window and out pointer.
    unsafe { GetClientRect(hwnd, &mut client) }.context("could not size the window")?;
    shared.set_window((client.right as u32, client.bottom as u32), scale(hwnd));
    let window = handle(hwnd);
    let events = Arc::new(Mutex::new(Vec::new()));
    let controls = Window::new(
        Arc::clone(&shared),
        &view.settings,
        session.input.clone(),
        &session,
        feed.session.audio.sound.clone(),
        data.clone(),
    );
    APP.with(|app| {
        *app.borrow_mut() = Some(App {
            common: Rc::new(Common {
                session: Arc::clone(&session),
                render: Arc::clone(&feed.session),
                runtime: runtime.handle().clone(),
                main: hwnd,
                events: Arc::clone(&events),
                settings: view.settings.clone(),
                made,
                data: data.clone(),
            }),
            windows: vec![State {
                hwnd,
                controls: Rc::clone(&controls),
                windowed,
                host_pointer: session.cursor.clone(),
                shown_pointer: HostPointer::Hidden,
                pointer_scale: 0.0,
                stream: session.stream.clone(),
                leave_tracked: false,
                own: None,
            }],
            shown,
            videos,
            at_connect: AtConnect::new(view.settings.connect_windows, asked, free_monitors),
            removing: None,
            dragged_over: None,
            closed: Vec::new(),
        })
    });
    let pointer_changes = {
        let mut changes = session.cursor.clone();
        runtime.spawn(async move {
            while changes.changed().await.is_ok() {
                post(window, WM_POINTER_CHANGED);
            }
        })
    };
    let made_displays = {
        let (mut made, events) = (session.made.clone(), Arc::clone(&events));
        runtime.spawn(async move {
            while made.changed().await.is_ok() {
                tell_main(&events, window, Event::DisplayMade);
            }
        })
    };
    let remove_refusals = {
        let (mut refused, events) = (session.remove_refused.clone(), Arc::clone(&events));
        runtime.spawn(async move {
            while refused.changed().await.is_ok() {
                let Some((display, reason)) = refused.borrow_and_update().clone() else {
                    continue;
                };
                tell_main(&events, window, Event::RemoveRefused(display, reason));
            }
        })
    };

    let ending = Ending::default();
    let close = move || post(window, WM_CLOSE);
    let end = ending.on_failure(close);
    let renderer = render::spawn(
        {
            let vsync = view.settings.vsync;
            move |codec| WinPipeline::new(device, window, codec, vsync)
        },
        runtime.handle().clone(),
        feed,
        Arc::clone(&shared),
        move || post(window, WM_POINTER_CHANGED),
        end.clone(),
    )
    .context("could not start the render thread")?;
    let tasks = ending.watch(runtime, &view, close)?;

    // SAFETY: the hook procedure only runs on this thread, inside the message loop below.
    let hook = unsafe {
        SetWindowsHookExW(
            WH_KEYBOARD_LL,
            Some(keyboard_hook),
            Some(GetModuleHandleW(None)?.into()),
            0,
        )
    }
    .context("could not capture the keyboard")?;

    ending.run(runtime, &session, &shared, end, || {
        // SAFETY: plain calls on our own window.
        let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
        let _ = unsafe { SetForegroundWindow(hwnd) };
        open_at_connect();
        // SAFETY: standard message loop on the thread that owns the windows.
        unsafe {
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    });
    // SAFETY: the hook was installed above. Failing to remove it only matters to a process that
    // goes on running, and this one is about to exit.
    let _ = unsafe { UnhookWindowsHookEx(hook) };
    pointer_changes.abort();
    made_displays.abort();
    remove_refusals.abort();
    for task in tasks {
        task.abort();
    }
    let others = with_app(|app| std::mem::take(&mut app.closed)).unwrap_or_default();
    // Their frames ended with the session.
    for other in others {
        let _ = other.join();
    }
    let renderer = renderer.join();
    APP.with(|app| app.borrow_mut().take());
    Ok(ending.finish(&session, controls.sound().as_ref(), renderer))
}

fn title(host: &str) -> String {
    format!("{host} (DeskStream)")
}

/// A window's render state, with the menu and stats as the settings start them.
fn new_shared(settings: &SessionSettings, feed: &Feed, videos: Videos) -> Shared {
    let WindowSettings {
        menu_button,
        menu_button_at,
    } = settings.window;
    let shared = feed.shared(
        Menu::new(menu_button_at, menu_button, reduced_motion()),
        videos,
    );
    if settings.overlay.at_start {
        shared.toggle_stats();
    }
    shared
}

/// A session window at `placed`, on the monitor it belongs to.
fn create(title: &str, placed: Rect) -> Result<HWND> {
    // SAFETY: the class and window are created on this thread with valid, static arguments.
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            // winresource assigns the app icon group ID 1. Windows picks its small icon
            // from the same group when hIconSm is empty.
            hIcon: LoadIconW(
                Some(instance.into()),
                PCWSTR(std::ptr::without_provenance(1)),
            )
            .context("could not load the session icon from resource 1")?,
            lpszClassName: w!("deskstream.session"),
            ..Default::default()
        };
        // Registering twice in one process fails harmlessly; the first registration stays.
        RegisterClassExW(&class);
        CreateWindowExW(
            // Files dropped on the window go to the host.
            WS_EX_ACCEPTFILES,
            PCWSTR(w!("deskstream.session").as_ptr()),
            &HSTRING::from(title),
            WS_OVERLAPPEDWINDOW,
            placed.left,
            placed.top,
            placed.width,
            placed.height,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .context("could not create the session window")
    }
}

/// The paths of the files and folders in a drop.
fn dropped(drop: HDROP) -> Vec<std::path::PathBuf> {
    // SAFETY: index u32::MAX asks for the count; each path is read into a buffer of the length
    // the first call says, with room for its NUL.
    unsafe {
        let count = DragQueryFileW(drop, u32::MAX, None);
        (0..count)
            .filter_map(|index| {
                let len = DragQueryFileW(drop, index, None) as usize;
                let mut path = vec![0u16; len + 1];
                let read = DragQueryFileW(drop, index, Some(&mut path)) as usize;
                String::from_utf16(&path[..read]).ok().map(Into::into)
            })
            .collect()
    }
}

/// Switches `hwnd` into borderless fullscreen on its monitor and returns its saved windowed
/// placement so exiting fullscreen restores it.
fn enter_fullscreen(hwnd: HWND) -> Option<WINDOWPLACEMENT> {
    // SAFETY: Win32 calls on our own window with valid structures.
    unsafe {
        let mut placement = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        let mut monitor = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(hwnd, &mut placement).is_err()
            || !GetMonitorInfoW(
                MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY),
                &mut monitor,
            )
            .as_bool()
        {
            return None;
        }
        // A window entering fullscreen before its first ShowWindow reports SW_HIDE; restoring
        // that later would hide the window instead of returning to windowed mode.
        if placement.showCmd == SW_HIDE.0 as u32 {
            placement.showCmd = SW_SHOWNORMAL.0 as u32;
        }
        let style = GetWindowLongW(hwnd, GWL_STYLE);
        let borderless = (style & !(WS_OVERLAPPEDWINDOW.0 as i32)) | (WS_POPUP.0 as i32);
        SetWindowLongW(hwnd, GWL_STYLE, borderless);
        let area = monitor.rcMonitor;
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            area.left,
            area.top,
            area.right - area.left,
            area.bottom - area.top,
            SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
        );
        Some(placement)
    }
}

/// Switches between a normal window and borderless fullscreen on its monitor.
fn toggle_fullscreen(hwnd: HWND) {
    let saved = with_state(hwnd, |state| state.windowed.take()).flatten();
    match saved {
        Some(placement) => {
            // SAFETY: Win32 calls on our own window with valid structures.
            unsafe {
                let style = GetWindowLongW(hwnd, GWL_STYLE);
                let overlapped = (style & !(WS_POPUP.0 as i32)) | (WS_OVERLAPPEDWINDOW.0 as i32);
                SetWindowLongW(hwnd, GWL_STYLE, overlapped);
                let _ = SetWindowPlacement(hwnd, &placement);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
                );
            }
        }
        None => {
            if let Some(placement) = enter_fullscreen(hwnd) {
                with_state(hwnd, |state| state.windowed = Some(placement));
            }
        }
    }
    with_state(hwnd, |state| {
        state
            .controls
            .shared
            .set_fullscreen(state.windowed.is_some());
    });
}

fn dispatch(hwnd: HWND, event: impl FnOnce(&Window) -> WindowEvent) -> bool {
    let Some(controls) = with_state(hwnd, |state| Rc::clone(&state.controls)) else {
        return false;
    };
    let effects = controls.dispatch(event(&controls));
    // SAFETY: capture keeps a drag going outside the window. Focus may
    // already have passed capture to another session window.
    unsafe {
        match effects.capture {
            Some(true) => {
                SetCapture(hwnd);
            }
            Some(false) if GetCapture() == hwnd => {
                if let Err(error) = ReleaseCapture() {
                    debug!(%error, "could not release mouse capture");
                }
            }
            _ => {}
        }
    }
    match effects.command {
        Some(Command::ToggleFullscreen) => toggle_fullscreen(hwnd),
        Some(Command::ToggleMicrophone) => {
            match with_app(|app| app.common.render.audio.microphone.clone()).flatten() {
                Some(microphone) => {
                    let muted = microphone.toggle_mute();
                    controls.shared.wake.notify_one();
                    debug!(muted, "microphone toggled");
                }
                None => debug!("no microphone to mute"),
            }
        }
        Some(Command::Show(show)) => {
            with_app(|app| app.show(hwnd, show));
        }
        Some(Command::MakeDisplay) => match with_app(|app| app.common.made).flatten() {
            Some(mode) => controls.input.show(Target::Virtual(mode)),
            None => debug!("the host cannot make a display for the session"),
        },
        Some(Command::OpenWindow(display)) => {
            open_window(hwnd, display, Place::Beside(handle(hwnd)))
        }
        Some(Command::RemoveDisplay(display)) => {
            with_app(|app| {
                app.removing = Some(hwnd);
                app.common.session.input.remove(display);
            });
        }
        Some(Command::Video(mode)) => {
            // Each stream follows the session's choice on its own monitor.
            with_app(|app| {
                for state in &app.windows {
                    state.controls.video(mode);
                }
            });
        }
        Some(Command::Disconnect) => {
            if let Some(main) = with_app(|app| app.common.main) {
                post(handle(main), WM_CLOSE);
            }
        }
        None => {}
    }
    true
}

fn position(hwnd: HWND, controls: &Window, lparam: LPARAM) -> Position {
    let pixel = client(lparam);
    Position {
        point: controls.shared.units(pixel),
        pixel,
        elsewhere: elsewhere(hwnd, pixel),
    }
}

/// Where `pixel` of window `hwnd` is on the picture of the other session window a drag from
/// `hwnd` is over. Off every session window the drag stays with the last one, at its edge, so
/// passing a gap or another app never takes it back to where it began.
fn elsewhere(hwnd: HWND, (x, y): (i32, i32)) -> Option<Spot> {
    // SAFETY: plain query.
    if unsafe { GetCapture() } != hwnd {
        with_app(|app| app.dragged_over = None);
        return None;
    }
    let mut at = POINT { x, y };
    // SAFETY: plain calls on our own window. WindowFromPoint can ask this thread's windows what
    // is there, so it stays outside the state's borrow.
    let under = unsafe {
        ClientToScreen(hwnd, &mut at)
            .as_bool()
            .then(|| WindowFromPoint(at))
    }?;
    with_app(|app| {
        if app.window(under).is_some() {
            app.dragged_over = Some(under);
        }
        let over = app.dragged_over.filter(|&over| over != hwnd)?;
        // None once that window closed, which leaves the drag with its own.
        let state = app.window(over)?;
        // SAFETY: plain conversion on our own window; it sends no messages.
        if !unsafe { ScreenToClient(over, &mut at) }.as_bool() {
            return None;
        }
        let (x, y) = normalize(state.controls.video_rect(), at.x, at.y);
        Some(Spot {
            slot: state.slot(),
            x,
            y,
        })
    })
    .flatten()
}

impl App {
    fn window(&mut self, hwnd: HWND) -> Option<&mut State> {
        self.windows.iter_mut().find(|state| state.hwnd == hwnd)
    }

    /// Asks the host to show in window `hwnd` the display `show` picks from the host's
    /// displays, the one the window shows now and those other windows show. One another window
    /// shows is refused with a notice, so no two windows show the same display. The window
    /// follows when the host's stream changes. Even the display shown now is asked for, since it
    /// replaces an earlier ask the host may not have carried out yet.
    fn show(&mut self, hwnd: HWND, show: Show) {
        let Some((slot, current)) = self
            .window(hwnd)
            .map(|state| (state.slot(), state.stream.borrow().display))
        else {
            return;
        };
        let elsewhere = self.shown.shown_by_others(slot);
        let chosen = show.choose(&self.common.session.displays.borrow(), current, &elsewhere);
        match chosen {
            Some(display) if elsewhere.contains(&display) => {
                let text = format!("{} already has a window", self.name(display));
                self.tell(hwnd, text);
            }
            Some(display) => {
                if let Some(state) = self.window(hwnd) {
                    state.controls.input.show(Target::Display(display));
                }
            }
            None => debug!("the host has no such display, or another window shows it"),
        }
    }
}

impl State {
    fn slot(&self) -> Slot {
        self.own.as_ref().map_or(0, |own| own.stream.slot)
    }

    /// Where the pointer is now, in the window's pixels.
    fn cursor_in_window(&self) -> Option<(i32, i32)> {
        let mut point = POINT::default();
        // SAFETY: plain queries with a valid out pointer; neither sends messages.
        unsafe {
            (GetCursorPos(&mut point).is_ok() && ScreenToClient(self.hwnd, &mut point).as_bool())
                .then_some((point.x, point.y))
        }
    }

    /// Whether the pointer shown now belongs to the host: over the video, or dragging from it,
    /// and not on the session menu.
    fn hosts_pointer(&self) -> bool {
        let at = self.cursor_in_window();
        let on_menu = at.is_some_and(|at| {
            let point = self.controls.shared.units(at);
            self.controls.shared.with_menu(|menu| menu.arrow(point))
        });
        // SAFETY: plain query.
        let dragging = unsafe { GetCapture() } == self.hwnd && !self.held_menu_press();
        !on_menu && (dragging || at.is_some_and(|(x, y)| self.controls.video_rect().contains(x, y)))
    }

    fn held_menu_press(&self) -> bool {
        self.controls.shared.with_menu(|menu| menu.pressed())
    }

    fn track_leave(&mut self) {
        if !self.leave_tracked {
            let mut track = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            // SAFETY: a valid structure for our own window; WM_MOUSELEAVE is posted, not sent.
            self.leave_tracked = unsafe { TrackMouseEvent(&mut track) }.is_ok();
        }
    }

    /// The pointer to show: the host's, or this PC's arrow off the video and on the menu.
    fn cursor(&self) -> Option<HCURSOR> {
        if self.hosts_pointer() {
            self.shown_pointer.handle()
        } else {
            // SAFETY: loads a shared system cursor.
            unsafe { LoadCursorW(None, IDC_ARROW) }.ok()
        }
    }

    /// Remakes the host's pointer when its shape or the video's scale changed, so it stays the
    /// size it has in the video. A shape that arrives while the window is minimized waits in the
    /// receiver until the window is restored.
    fn update_pointer(&mut self) {
        let video = self.controls.video_rect();
        if video.width <= 0 {
            return;
        }
        let scale = f64::from(video.width) / f64::from(self.controls.shared.video_size().0);
        // An error means the session ended; the last shape stays until the window closes.
        let shape_changed = self.host_pointer.has_changed().unwrap_or(false);
        if !shape_changed && scale == self.pointer_scale {
            return;
        }
        self.pointer_scale = scale;
        let next = match &*self.host_pointer.borrow_and_update() {
            None => HostPointer::Hidden,
            Some(image) => match OwnedCursor::new(&pointer::scale(image, scale)) {
                Ok(cursor) => HostPointer::Shown(cursor),
                Err(error) => {
                    eprintln!(
                        "showing an arrow for the host's {}x{} pointer: {error:#}",
                        image.width, image.height
                    );
                    HostPointer::Failed
                }
            },
        };
        // Show the new cursor before the old one is destroyed.
        if self.hosts_pointer() {
            // SAFETY: plain call with a live cursor or none.
            unsafe { SetCursor(next.handle()) };
        }
        self.shown_pointer = next;
    }
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points at the event for the duration of the call.
        let event = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        // SAFETY: plain query.
        let front = unsafe { GetForegroundWindow() };
        let extended = event.flags.0 & LLKHF_EXTENDED.0 != 0;
        let down = event.flags.0 & LLKHF_UP.0 == 0;
        // SAFETY: plain conversion call.
        let fallback = || unsafe { MapVirtualKeyW(event.vkCode, MAPVK_VK_TO_VSC_EX) };
        // Unmapped keys such as media keys keep working locally.
        if let Some(usage) = crate::keymap::from_windows(event.scanCode, extended, fallback)
            && dispatch(front, |_| WindowEvent::Key { usage, down })
        {
            return LRESULT(1);
        }
    }
    // SAFETY: passes the event on unchanged.
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn button(message: u32, wparam: WPARAM) -> Option<(MouseButton, bool)> {
    Some(match message {
        WM_LBUTTONDOWN => (MouseButton::Left, true),
        WM_LBUTTONUP => (MouseButton::Left, false),
        WM_RBUTTONDOWN => (MouseButton::Right, true),
        WM_RBUTTONUP => (MouseButton::Right, false),
        WM_MBUTTONDOWN => (MouseButton::Middle, true),
        WM_MBUTTONUP => (MouseButton::Middle, false),
        WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let which = if (wparam.0 >> 16) as u16 == XBUTTON1 {
                MouseButton::Back
            } else {
                MouseButton::Forward
            };
            (which, message == WM_XBUTTONDOWN)
        }
        _ => return None,
    })
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if let Some((which, down)) = button(message, wparam) {
        dispatch(hwnd, |controls| WindowEvent::Button {
            button: which,
            down,
            at: position(hwnd, controls, lparam),
        });
        // X buttons report having handled the message by returning TRUE.
        return LRESULT(i32::from(matches!(message, WM_XBUTTONDOWN | WM_XBUTTONUP)) as isize);
    }
    match message {
        WM_DROPFILES => {
            let drop = HDROP(wparam.0 as *mut _);
            let paths = dropped(drop);
            // SAFETY: the drop Windows gave this message, freed once read.
            unsafe { DragFinish(drop) };
            with_state(hwnd, |state| state.controls.sharing.send_files(paths));
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            with_state(hwnd, State::track_leave);
            dispatch(hwnd, |controls| {
                WindowEvent::Move(position(hwnd, controls, lparam))
            });
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with_state(hwnd, |state| state.leave_tracked = false);
            dispatch(hwnd, |_| WindowEvent::Leave);
            LRESULT(0)
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = i32::from((wparam.0 >> 16) as u16 as i16);
            let (dx, dy) = if message == WM_MOUSEWHEEL {
                (0, delta)
            } else {
                (delta, 0)
            };
            dispatch(hwnd, |controls| {
                // The wheel's place is on the screen.
                let mut at = POINT {
                    x: client(lparam).0,
                    y: client(lparam).1,
                };
                // SAFETY: plain conversion on our own window; it sends no messages.
                let mapped = unsafe { ScreenToClient(hwnd, &mut at) }.as_bool();
                WindowEvent::Scroll {
                    at: mapped.then(|| controls.shared.units((at.x, at.y))),
                    delta: Delta::Wheel(dx, dy),
                }
            });
            LRESULT(0)
        }
        WM_SETCURSOR if (lparam.0 & 0xffff) as u32 == HTCLIENT => {
            let cursor = with_state(hwnd, |state| state.cursor());
            // SAFETY: plain call with a live cursor or none.
            unsafe { SetCursor(cursor.flatten()) };
            LRESULT(1)
        }
        WM_POINTER_CHANGED => {
            // One pointer for the whole session, drawn at each window's scale.
            with_app(|app| app.windows.iter_mut().for_each(State::update_pointer));
            LRESULT(0)
        }
        WM_EVENTS => {
            handle_events();
            LRESULT(0)
        }
        WM_SIZE => {
            let (width, height) = (lparam.0 as u16 as u32, (lparam.0 >> 16) as u16 as u32);
            with_state(hwnd, |state| {
                let shared = &state.controls.shared;
                // Windows says dependably only when a window is minimized, not when others
                // cover it: DXGI_STATUS_OCCLUDED often stays away from a window it composes.
                shared.set_hidden(wparam.0 as u32 == SIZE_MINIMIZED);
                shared.set_window((width, height), scale(state.hwnd));
                state.update_pointer();
            });
            LRESULT(0)
        }
        WM_DPICHANGED => {
            // A window keeps its size in pixels on a display of another scale unless it takes
            // the size Windows suggests; a fullscreen one already fills its display.
            if with_state(hwnd, |state| state.windowed.is_none()) == Some(true) {
                // SAFETY: lparam points to the suggested window rectangle for the new scale.
                let suggested = unsafe { *(lparam.0 as *const RECT) };
                // SAFETY: plain call on our own window; resizing sends WM_SIZE, outside the
                // state's borrow.
                let _ = unsafe {
                    SetWindowPos(
                        hwnd,
                        None,
                        suggested.left,
                        suggested.top,
                        suggested.right - suggested.left,
                        suggested.bottom - suggested.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                };
            }
            // The size may not have changed, so the scale is set here too.
            with_state(hwnd, |state| {
                let size = state.controls.shared.window_size();
                state.controls.shared.set_window(size, scale(state.hwnd));
            });
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if wparam.0 as u16 as u32 == WA_INACTIVE {
                dispatch(hwnd, |_| WindowEvent::LostFocus);
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_CLOSE => {
            close_window(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            if with_app(|app| app.common.main) == Some(hwnd) {
                dispatch(hwnd, |_| WindowEvent::LostFocus);
                // SAFETY: plain call ending the message loop.
                unsafe { PostQuitMessage(0) };
            }
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}
