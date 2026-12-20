//! The session's windows: Win32 windows on the main thread, each showing one of the session's
//! streams, with the keyboard captured through a low-level hook while one has focus so system
//! shortcuts reach the host, and the mouse taken from each window's own messages. The host's
//! pointer is drawn as a local cursor rather than in the video, so it moves without waiting for
//! the network.
//!
//! The first window shows stream 0 and is the session's: closing it ends the session. Each other
//! window shows a stream of its own, which closing it closes.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use anyhow::{Context, Result};
use deskstream_net::client::{ClientSession, ClientStream, InputSender, SharingControl};
use deskstream_proto::control::{
    CursorImage, Display, DisplayId, Os, Slot, StreamInfo, Target, VirtualMode,
};
use deskstream_proto::input::{InputEvent, MouseButton};
use deskstream_proto::share::Sharing;
use tokio::sync::watch;
use tracing::{debug, warn};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow, ScreenToClient,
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
    LoadIconW, MSG, PostMessageW, PostQuitMessage, RegisterClassExW, SPI_GETCLIENTAREAANIMATION,
    SW_HIDE, SW_SHOW, SW_SHOWNORMAL, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, SetCursor,
    SetForegroundWindow, SetWindowLongW, SetWindowPlacement, SetWindowPos, SetWindowsHookExW,
    ShowWindow, SystemParametersInfoW, TranslateMessage, UnhookWindowsHookEx, WA_INACTIVE,
    WH_KEYBOARD_LL, WINDOWPLACEMENT, WM_ACTIVATE, WM_APP, WM_CLOSE, WM_DESTROY, WM_DPICHANGED,
    WM_DROPFILES, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR,
    WM_SIZE, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW, WS_EX_ACCEPTFILES, WS_OVERLAPPEDWINDOW,
    WS_POPUP, XBUTTON1,
};
use windows_core::{HSTRING, PCWSTR, w};

mod others;

use others::{Event, Place, close_window, handle_events, open_window, tell_main};

use super::cursor::OwnedCursor;
use super::d3d::Device;
use super::microphone::Microphone;
use super::monitor::Monitor;
use super::render::{WinPipeline, WindowHandle};
use crate::data::Data;
use crate::displays;
use crate::geometry::{Rect, letterbox, normalize};
use crate::held::{Held, KeyUse, Shortcut};
use crate::menu::{self, Item, Menu, Outcome};
use crate::pointer;
use crate::render::{self, Feed, Shared};
use crate::session::Videos;
use crate::settings::{SessionSettings, Window as WindowSettings};
use crate::sound::Sound;
use crate::stats::Summary;
use crate::windows::Windows;
use crate::{Ended, View};

/// Posted by other threads when the session ends without the user closing the window.
const WM_SESSION_ENDED: u32 = WM_APP + 1;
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
    slot: Slot,
    input: InputSender,
    /// Whether Ctrl and the Windows key trade places on their way to the host, fixed for the
    /// session so each key's release goes out as its press did.
    swap: bool,
    shared: Arc<Shared>,
    held: Held,
    last_pointer: Option<(u16, u16)>,
    windowed: Option<WINDOWPLACEMENT>,
    host_pointer: watch::Receiver<Option<CursorImage>>,
    /// The host's pointer at `pointer_scale` window pixels per video pixel.
    shown_pointer: HostPointer,
    pointer_scale: f64,
    sound: Option<Sound>,
    microphone: Option<Microphone>,
    sharing: SharingControl,
    /// The stream, for switching from the display it shows.
    stream: watch::Receiver<StreamInfo>,
    /// The display Ctrl+Alt+Shift+0 asks the host to make, when it can make one.
    made: Option<VirtualMode>,
    /// Where the session menu's button is kept when it is dragged.
    data: Data,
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

/// The session's windows, and what a new one needs.
struct App {
    session: Arc<ClientSession>,
    runtime: tokio::runtime::Handle,
    /// The session's window, showing stream 0.
    main: HWND,
    windows: Vec<State>,
    shown: Arc<Windows>,
    events: Arc<Mutex<Vec<Event>>>,
    settings: SessionSettings,
    /// What each video mode asks for on the session's screen.
    videos: Videos,
    offers: menu::Offers,
    /// The window that asked to remove a display last, which hears if the host would not.
    removing: Option<HWND>,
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
    pub sound: Option<Sound>,
    pub microphone: Option<Microphone>,
    pub made: Option<VirtualMode>,
    pub videos: Videos,
    /// The monitors other than the one the session's window opens on, which displays made at
    /// connect fill.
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
        sound,
        microphone,
        made,
        videos,
        free_monitors,
    } = start;
    let offers = feed.offers;
    let shown = Arc::clone(&feed.windows);
    let stream = *feed.stream.borrow();
    let shared = Arc::new(new_shared(
        &view.settings,
        (stream.width, stream.height),
        videos.clone(),
    ));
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
    APP.with(|app| {
        *app.borrow_mut() = Some(App {
            session: Arc::clone(&session),
            runtime: runtime.handle().clone(),
            main: hwnd,
            windows: vec![State {
                hwnd,
                slot: 0,
                input: session.input.clone(),
                swap: crate::keymap::swaps(
                    view.settings.swap_command_control,
                    Os::Windows,
                    session.host_os,
                ),
                shared: Arc::clone(&shared),
                held: Held::default(),
                last_pointer: None,
                windowed,
                host_pointer: session.cursor.clone(),
                shown_pointer: HostPointer::Hidden,
                pointer_scale: 0.0,
                sound: sound.clone(),
                microphone,
                sharing: session.sharing.clone(),
                stream: session.stream.clone(),
                made,
                data: data.clone(),
                leave_tracked: false,
                own: None,
            }],
            shown,
            events: Arc::clone(&events),
            settings: view.settings.clone(),
            videos,
            offers,
            removing: None,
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

    let reason = Arc::new(Mutex::new(None::<String>));
    let user_quit = Arc::new(AtomicBool::new(false));
    let end = {
        let reason = Arc::clone(&reason);
        move |why: String| {
            reason
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get_or_insert(why);
            post(window, WM_SESSION_ENDED);
        }
    };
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
    // As the Disconnect shortcut closes it.
    let close = move || post(window, WM_CLOSE);
    let timed_out = Arc::new(AtomicBool::new(false));
    let timer = view.close_after.map(|after| {
        let timed_out = Arc::clone(&timed_out);
        runtime.spawn(async move {
            tokio::time::sleep(after).await;
            timed_out.store(true, Ordering::Release);
            close();
        })
    });

    if view.end_with_stdin {
        crate::stop::on_stdin_closed(close)
            .context("could not listen for the launcher's Disconnect")?;
    }
    let stop = crate::stop::on_request(runtime.handle(), end.clone());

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

    std::thread::scope(|scope| {
        scope.spawn(|| {
            let error = runtime.block_on(session.closed());
            if !user_quit.load(Ordering::Acquire) {
                end(error.to_string());
            }
        });
        // SAFETY: plain calls on our own window.
        let _ = unsafe { ShowWindow(hwnd, SW_SHOW) };
        let _ = unsafe { SetForegroundWindow(hwnd) };
        // The session's window shows the first; each other made display opens in its own.
        if view.settings.made_windows == crate::settings::MadeWindows::Each {
            let made = displays::placed(&session.made, stream.display, &free_monitors);
            for (display, monitor) in made {
                let place =
                    monitor.map_or(Place::Beside(window), |monitor| Place::filling(&monitor));
                open_window(hwnd, Some(display), place);
            }
        }
        // SAFETY: standard message loop on the thread that owns the windows.
        unsafe {
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        if reason
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_none()
        {
            user_quit.store(true, Ordering::Release);
        }
        session.close();
        shared.quit();
    });
    // SAFETY: the hook was installed above. Failing to remove it only matters to a process that
    // goes on running, and this one is about to exit.
    let _ = unsafe { UnhookWindowsHookEx(hook) };
    pointer_changes.abort();
    remove_refusals.abort();
    stop.abort();
    if let Some(timer) = timer {
        timer.abort();
    }
    let others = with_app(|app| std::mem::take(&mut app.closed)).unwrap_or_default();
    // Their frames ended with the session.
    for other in others {
        let _ = other.join();
    }
    // A panicked render thread already lost its frame; the session is over either way.
    let summary = renderer.join().ok().map(|mut summary| {
        summary.sound = sound.as_ref().and_then(Sound::summary);
        summary.startup.first_sound_ms = sound
            .as_ref()
            .and_then(Sound::first_heard)
            .and_then(|heard| summary.startup.at(heard));
        summary
    });
    APP.with(|app| app.borrow_mut().take());
    Ok(Ended {
        reason: reason.lock().unwrap_or_else(PoisonError::into_inner).take(),
        summary,
        timed_out: timed_out.load(Ordering::Acquire),
        stream: *session.stream.borrow(),
    })
}

fn title(host: &str) -> String {
    format!("{host} (deskstream)")
}

/// A window's render state, with the menu and stats as the settings start them.
fn new_shared(settings: &SessionSettings, video: (u32, u32), videos: Videos) -> Shared {
    let WindowSettings {
        menu_button,
        menu_button_at,
    } = settings.window;
    let shared = Shared::new(
        video,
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
        state.shared.set_fullscreen(state.windowed.is_some());
    });
}

fn perform(shortcut: Shortcut, hwnd: HWND) {
    match shortcut {
        Shortcut::ToggleFullscreen => toggle_fullscreen(hwnd),
        Shortcut::ToggleStats => {
            with_state(hwnd, |state| state.shared.toggle_stats());
        }
        Shortcut::ToggleMute => {
            with_state(hwnd, |state| match &state.sound {
                Some(sound) => {
                    let muted = sound.toggle_mute(|on| state.input.set_sound(on));
                    debug!(muted, "sound toggled");
                }
                None => debug!("no sound to mute"),
            });
        }
        Shortcut::ToggleMicrophone => {
            with_state(hwnd, |state| match &state.microphone {
                Some(microphone) => {
                    let muted = microphone.toggle_mute();
                    debug!(muted, "microphone toggled");
                }
                None => debug!("no microphone to mute"),
            });
        }
        Shortcut::ToggleClipboard => {
            // The render thread hears the change and says what it did.
            with_state(hwnd, |state| {
                let shared = state.sharing.status().mine.clipboard;
                state.sharing.set(Sharing { clipboard: !shared });
            });
        }
        Shortcut::SendFiles => {
            with_state(hwnd, |state| {
                let sharing = state.sharing.clone();
                // Reading the clipboard may wait for another app; the window does not.
                std::thread::spawn(move || {
                    sharing.send_files(deskstream_clipboard::copied_files())
                });
            });
        }
        Shortcut::CancelFiles => {
            with_state(hwnd, |state| state.sharing.cancel_files());
        }
        Shortcut::NextDisplay => {
            with_app(|app| app.show(hwnd, displays::next_free));
        }
        Shortcut::ShowDisplay(number) => {
            with_app(|app| {
                app.show(hwnd, |displays, _, _| {
                    displays::numbered_at(displays, number.into())
                });
            });
        }
        Shortcut::MadeDisplay => {
            with_state(hwnd, |state| match state.made {
                Some(mode) => state.input.show(Target::Virtual(mode)),
                None => debug!("the host cannot make a display for the session"),
            });
        }
        Shortcut::NewWindow => open_window(hwnd, None, Place::Beside(handle(hwnd))),
        Shortcut::Disconnect => {
            if let Some(main) = with_app(|app| app.main) {
                post(handle(main), WM_CLOSE);
            }
        }
        Shortcut::Menu => {
            with_state(hwnd, |state| state.menu(|menu, _| menu.toggle()));
        }
    }
}

/// Does what the session menu's `item` stands for. Like [`perform`], it runs outside the
/// window state, since some of it sends messages.
fn act(item: Item, hwnd: HWND) {
    match item {
        Item::Display(display) => {
            with_app(|app| app.show(hwnd, |_, _, _| Some(display)));
        }
        Item::OpenWindow(display) => {
            open_window(hwnd, Some(display), Place::Beside(handle(hwnd)));
        }
        Item::Remove(display) => {
            with_app(|app| {
                app.removing = Some(hwnd);
                app.session.input.remove(display);
            });
        }
        Item::NewDisplay => perform(Shortcut::MadeDisplay, hwnd),
        // The menu opens and closes its own list.
        Item::Displays => {}
        Item::Video(video) => {
            // The choice is the session's: each window's stream follows it on its own monitor.
            with_app(|app| {
                for state in &app.windows {
                    match state.shared.ask_video(video) {
                        Some(choice) => state.input.video(choice.formats, choice.fit),
                        None => debug!(slot = state.slot, "this window has no choice of video"),
                    }
                }
            });
        }
        Item::Toggle(toggle) => {
            perform(toggle.shortcut(), hwnd);
            // The open panel shows the new state; sound and the microphone wake nothing else.
            with_state(hwnd, |state| state.shared.wake.notify_one());
        }
        Item::Disconnect => perform(Shortcut::Disconnect, hwnd),
    }
}

impl App {
    fn window(&mut self, hwnd: HWND) -> Option<&mut State> {
        self.windows.iter_mut().find(|state| state.hwnd == hwnd)
    }

    /// Asks the host to show in window `hwnd` the display `choose` picks from the host's
    /// displays, the one the window shows now and those other windows show. One another window
    /// shows is refused with a notice, so no two windows show the same display. The window
    /// follows when the host's stream changes. Even the display shown now is asked for, since it
    /// replaces an earlier ask the host may not have carried out yet.
    fn show(
        &mut self,
        hwnd: HWND,
        choose: impl FnOnce(&[Display], DisplayId, &[DisplayId]) -> Option<DisplayId>,
    ) {
        let Some((slot, current)) = self
            .window(hwnd)
            .map(|state| (state.slot, state.stream.borrow().display))
        else {
            return;
        };
        let elsewhere = self.shown.shown_by_others(slot);
        let chosen = choose(&self.session.displays.borrow(), current, &elsewhere);
        match chosen {
            Some(display) if elsewhere.contains(&display) => {
                let text = format!("{} already has a window", self.name(display));
                self.tell(hwnd, text);
            }
            Some(display) => {
                if let Some(state) = self.window(hwnd) {
                    state.input.show(Target::Display(display));
                }
            }
            None => debug!("the host has no such display, or another window shows it"),
        }
    }
}

impl State {
    fn video_rect(&self) -> Rect {
        let (window, video) = (self.shared.window_size(), self.shared.video_size());
        letterbox(window.0, window.1, video.0, video.1)
    }

    /// Runs `change` on the session menu. Opening the menu releases what the host holds, since
    /// keys and clicks go to the menu while it is open; closing it keeps what was pressed
    /// meanwhile from the host, which never saw it pressed.
    fn menu<R>(&mut self, change: impl FnOnce(&mut Menu, (f32, f32)) -> R) -> R {
        let (was_open, result, open) = self.shared.with_menu(|menu, window| {
            let was_open = menu.is_open();
            let result = change(menu, window);
            (was_open, result, menu.is_open())
        });
        match (was_open, open) {
            (false, true) => {
                self.input.send(InputEvent::ReleaseAll);
                self.held.keep_from_host();
            }
            (true, false) => self.held.keep_from_host(),
            _ => {}
        }
        result
    }

    fn menu_open(&self) -> bool {
        self.shared.with_menu(|menu, _| menu.is_open())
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
            let point = self.shared.units(at);
            self.shared
                .with_menu(|menu, window| menu.arrow(point, window))
        });
        // SAFETY: plain query.
        let dragging = unsafe { GetCapture() } == self.hwnd && !self.held_menu_press();
        !on_menu && (dragging || at.is_some_and(|(x, y)| self.video_rect().contains(x, y)))
    }

    fn held_menu_press(&self) -> bool {
        self.shared.with_menu(|menu, _| menu.pressed())
    }

    /// A button went down or up at `at`, in the window's pixels: the menu's, or the host's.
    /// Returns whether to keep the mouse captured, and what the menu chose, if anything.
    fn button(&mut self, which: MouseButton, down: bool, at: (i32, i32)) -> (bool, Option<Item>) {
        let point = self.shared.units(at);
        let now = Instant::now();
        // A release of a button the host holds is the host's, wherever it happens.
        let outcome = if !down && self.held.holds(which) {
            Outcome::Host
        } else {
            self.menu(|menu, window| match which {
                MouseButton::Left => menu.click(point, down, window, now),
                _ => menu.other(point, window),
            })
        };
        let chosen = match outcome {
            // A release the host never saw pressed, since the menu took the press, stays here.
            Outcome::Host if down || self.held.holds(which) => {
                let (x, y) = normalize(self.video_rect(), at.0, at.1);
                self.input.send(InputEvent::Button {
                    button: which,
                    down,
                    x,
                    y,
                });
                self.held.button(which, down);
                None
            }
            Outcome::Host | Outcome::Taken => None,
            Outcome::Act(item) => Some(item),
            Outcome::Placed(at) => {
                if let Err(error) = self.data.set_menu_button_at(at) {
                    warn!("could not keep the menu button's place: {error:#}");
                }
                None
            }
        };
        (self.held.any_button() || self.held_menu_press(), chosen)
    }

    /// The pointer moved to `at`, in the window's pixels.
    fn moved(&mut self, at: (i32, i32)) {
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
        let point = self.shared.units(at);
        let now = Instant::now();
        if self.menu(|menu, window| menu.moved(point, window, now)) != Outcome::Host {
            return;
        }
        let position = normalize(self.video_rect(), at.0, at.1);
        if self.last_pointer != Some(position) {
            self.last_pointer = Some(position);
            self.input.send(InputEvent::PointerMove {
                x: position.0,
                y: position.1,
            });
        }
    }

    /// Whether the wheel turning with the pointer at `at`, in the window's pixels, is the menu's.
    fn wheel_taken(&self, at: (i32, i32)) -> bool {
        let point = self.shared.units(at);
        self.shared
            .with_menu(|menu, window| menu.other(point, window))
            != Outcome::Host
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
        let video = self.video_rect();
        if video.width <= 0 {
            return;
        }
        let scale = f64::from(video.width) / f64::from(self.shared.video_size().0);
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

    fn release_all(&mut self) {
        self.input.send(InputEvent::ReleaseAll);
        self.held.clear();
    }

    fn key(&mut self, event: &KBDLLHOOKSTRUCT) -> KeyAction {
        let extended = event.flags.0 & LLKHF_EXTENDED.0 != 0;
        let down = event.flags.0 & LLKHF_UP.0 == 0;
        // SAFETY: plain conversion call.
        let fallback = || unsafe { MapVirtualKeyW(event.vkCode, MAPVK_VK_TO_VSC_EX) };
        // Keys the host has no use for, such as media keys, keep working on the PC.
        let Some(usage) = crate::keymap::from_windows(event.scanCode, extended, fallback) else {
            return KeyAction::Pass;
        };
        // Shortcuts go by the keys pressed, before any swap.
        match self.held.key(usage, down) {
            KeyUse::Host => {}
            KeyUse::Shortcut(shortcut) => return KeyAction::Shortcut(shortcut),
            KeyUse::Ignore => return KeyAction::Consume,
        }
        // An open menu takes every key, using the ones it moves with.
        if self.menu_open() {
            let key = menu::Key::from_usage(usage).filter(|_| down);
            if let Some(Outcome::Act(item)) = key.map(|key| self.menu(|menu, _| menu.key(key))) {
                return KeyAction::Menu(item);
            }
            return KeyAction::Consume;
        }
        let usage = crate::keymap::for_host(usage, self.swap);
        self.input.send(InputEvent::Key { usage, down });
        KeyAction::Consume
    }
}

enum KeyAction {
    Pass,
    Consume,
    Shortcut(Shortcut),
    Menu(Item),
}

unsafe extern "system" fn keyboard_hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: for HC_ACTION, lparam points at the event for the duration of the call.
        let event = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        // SAFETY: plain query.
        let front = unsafe { GetForegroundWindow() };
        // Keys go to the session's window in front, if one is.
        match with_state(front, |state| state.key(event)) {
            Some(KeyAction::Consume) => return LRESULT(1),
            Some(KeyAction::Shortcut(shortcut)) => {
                perform(shortcut, front);
                return LRESULT(1);
            }
            Some(KeyAction::Menu(item)) => {
                act(item, front);
                return LRESULT(1);
            }
            Some(KeyAction::Pass) | None => {}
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
        let pressed = with_state(hwnd, |state| state.button(which, down, client(lparam)));
        // SAFETY: capture keeps a drag going outside the window; both calls are on our window.
        unsafe {
            match pressed {
                Some((true, _)) => {
                    SetCapture(hwnd);
                }
                Some((false, _)) => {
                    let _ = ReleaseCapture();
                }
                None => {}
            }
        }
        if let Some((_, Some(item))) = pressed {
            act(item, hwnd);
        }
        // X buttons report having handled the message by returning TRUE.
        return LRESULT(i32::from(matches!(message, WM_XBUTTONDOWN | WM_XBUTTONUP)) as isize);
    }
    match message {
        WM_DROPFILES => {
            let drop = HDROP(wparam.0 as *mut _);
            let paths = dropped(drop);
            // SAFETY: the drop Windows gave this message, freed once read.
            unsafe { DragFinish(drop) };
            with_state(hwnd, |state| state.sharing.send_files(paths));
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            with_state(hwnd, |state| state.moved(client(lparam)));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with_state(hwnd, |state| {
                state.leave_tracked = false;
                state.menu(|menu, window| menu.left(window, Instant::now()));
            });
            LRESULT(0)
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = i32::from((wparam.0 >> 16) as u16 as i16);
            let (dx, dy) = if message == WM_MOUSEWHEEL {
                (0, delta)
            } else {
                (delta, 0)
            };
            with_state(hwnd, |state| {
                // The wheel's place is on the screen.
                let mut at = POINT {
                    x: client(lparam).0,
                    y: client(lparam).1,
                };
                // SAFETY: plain conversion on our own window; it sends no messages.
                let mapped = unsafe { ScreenToClient(state.hwnd, &mut at) }.as_bool();
                if !(mapped && state.wheel_taken((at.x, at.y))) {
                    state.input.send(InputEvent::Scroll { dx, dy });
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
                state.shared.set_window((width, height), scale(state.hwnd));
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
                let size = state.shared.window_size();
                state.shared.set_window(size, scale(state.hwnd));
            });
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if wparam.0 as u16 as u32 == WA_INACTIVE {
                with_state(hwnd, |state| {
                    state.menu(|menu, _| menu.close());
                    state.release_all();
                });
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_SESSION_ENDED | WM_CLOSE => {
            close_window(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            if with_app(|app| app.main) == Some(hwnd) {
                with_state(hwnd, State::release_all);
                // SAFETY: plain call ending the message loop.
                unsafe { PostQuitMessage(0) };
            }
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}
