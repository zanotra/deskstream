//! The session window: a Win32 window on the main thread showing the host's screen, with the
//! keyboard captured through a low-level hook while it has focus so system shortcuts reach the
//! host, and the mouse taken from the window's own messages. The host's pointer is drawn as a local
//! cursor rather than in the video, so it moves without waiting for the network.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result};
use macstream_net::client::{ClientSession, InputSender, SharingControl};
use macstream_proto::control::{
    CursorImage, Display, DisplayId, Os, StreamInfo, Target, VirtualMode,
};
use macstream_proto::input::{InputEvent, MouseButton};
use macstream_proto::share::Sharing;
use tokio::sync::watch;
use tracing::{debug, warn};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow, ScreenToClient,
};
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
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWL_STYLE,
    GetClientRect, GetCursorPos, GetForegroundWindow, GetMessageW, GetWindowLongW,
    GetWindowPlacement, HC_ACTION, HCURSOR, HTCLIENT, HWND_TOP, IDC_ARROW, KBDLLHOOKSTRUCT,
    LLKHF_EXTENDED, LLKHF_UP, LoadCursorW, LoadIconW, MSG, PostMessageW, PostQuitMessage,
    RegisterClassExW, SPI_GETCLIENTAREAANIMATION, SW_SHOW, SWP_FRAMECHANGED, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    SetCursor, SetWindowLongW, SetWindowPlacement, SetWindowPos, SetWindowsHookExW, ShowWindow,
    SystemParametersInfoW, TranslateMessage, UnhookWindowsHookEx, WA_INACTIVE, WH_KEYBOARD_LL,
    WINDOWPLACEMENT, WM_ACTIVATE, WM_APP, WM_CLOSE, WM_DESTROY, WM_DPICHANGED, WM_DROPFILES,
    WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEHWHEEL,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SIZE,
    WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW, WS_EX_ACCEPTFILES, WS_OVERLAPPEDWINDOW, XBUTTON1,
};
use windows_core::{HSTRING, PCWSTR, w};

use super::cursor::OwnedCursor;
use super::d3d::Device;
use super::microphone::Microphone;
use super::render::{WinPipeline, WindowHandle};
use super::sound::Sound;
use crate::data::Data;
use crate::displays;
use crate::geometry::{Rect, letterbox, normalize};
use crate::held::{Held, KeyUse, Shortcut};
use crate::menu::{self, Item, Menu, Outcome};
use crate::pointer;
use crate::render::{self, Feed, Shared};
use crate::session::Videos;
use crate::{Ended, View};

/// Posted by other threads when the session ends without the user closing the window.
const WM_SESSION_ENDED: u32 = WM_APP + 1;
/// Posted when the host's pointer changes shape or hides, or the video changes size.
const WM_POINTER_CHANGED: u32 = WM_APP + 2;
/// The pointer left the window. The windows crate has it only with the large common controls
/// feature.
const WM_MOUSELEAVE: u32 = 0x02a3;

/// Tells the window to remake the host's pointer, from any thread.
fn pointer_changed(window: WindowHandle) {
    // SAFETY: posting to a window that may already be gone fails harmlessly.
    let _ = unsafe {
        PostMessageW(
            Some(HWND(window.0 as *mut _)),
            WM_POINTER_CHANGED,
            WPARAM(0),
            LPARAM(0),
        )
    };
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

struct State {
    hwnd: HWND,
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
    /// The host's displays and the stream, for switching between them.
    displays: watch::Receiver<Vec<Display>>,
    stream: watch::Receiver<StreamInfo>,
    /// The display Ctrl+Alt+Shift+0 asks the host to make, when it can make one.
    made: Option<VirtualMode>,
    /// Where the session menu's button is kept when it is dragged.
    data: Data,
    /// Whether Windows will say when the pointer leaves the window, which the menu's button
    /// fades on.
    leave_tracked: bool,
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

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Runs `f` on the window state. Win32 calls that send messages re-enter the window procedure,
/// so `f` must not make them; a re-entrant call finds the state busy and does nothing.
fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|state| state.try_borrow_mut().ok()?.as_mut().map(f))
}

/// Shows the session until the user closes the window or the session ends.
#[allow(clippy::too_many_arguments)]
pub fn run(
    runtime: &tokio::runtime::Runtime,
    session: &ClientSession,
    device: Device,
    feed: Feed,
    view: View,
    work_area: Rect,
    sound: Option<Sound>,
    microphone: Option<Microphone>,
    made: Option<VirtualMode>,
    videos: Option<Videos>,
    data: &Data,
) -> Result<Ended> {
    let stream = *feed.stream.borrow();
    let window_settings = view.settings.window;
    let menu = Menu::new(
        window_settings.menu_button_at,
        window_settings.menu_button,
        reduced_motion(),
    );
    let shared = Arc::new(Shared::new((stream.width, stream.height), menu, videos));
    if view.settings.overlay.at_start {
        shared.toggle_stats();
    }
    let hwnd = create(&format!("{} (macstream)", session.host_name), work_area)?;
    let mut client = RECT::default();
    // SAFETY: valid window and out pointer.
    unsafe { GetClientRect(hwnd, &mut client) }.context("could not size the window")?;
    shared.set_window((client.right as u32, client.bottom as u32), scale(hwnd));
    let window = WindowHandle(hwnd.0 as isize);
    STATE.with(|state| {
        *state.borrow_mut() = Some(State {
            hwnd,
            input: session.input.clone(),
            swap: crate::keymap::swaps(
                view.settings.swap_command_control,
                Os::Windows,
                session.host_os,
            ),
            shared: Arc::clone(&shared),
            held: Held::default(),
            last_pointer: None,
            windowed: None,
            host_pointer: session.cursor.clone(),
            shown_pointer: HostPointer::Hidden,
            pointer_scale: 0.0,
            sound: sound.clone(),
            microphone,
            sharing: session.sharing.clone(),
            displays: session.displays.clone(),
            stream: session.stream.clone(),
            made,
            data: data.clone(),
            leave_tracked: false,
        })
    });
    let pointer_changes = {
        let mut changes = session.cursor.clone();
        runtime.spawn(async move {
            while changes.changed().await.is_ok() {
                pointer_changed(window);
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
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get_or_insert(why);
            // SAFETY: posting to a window that may already be gone fails harmlessly.
            let _ = unsafe {
                PostMessageW(
                    Some(HWND(window.0 as *mut _)),
                    WM_SESSION_ENDED,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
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
        move || pointer_changed(window),
        end.clone(),
    )
    .context("could not start the render thread")?;
    // As the Disconnect shortcut closes it.
    let close = move || {
        // SAFETY: posting to a window that may already be gone fails harmlessly.
        let _ = unsafe {
            PostMessageW(
                Some(HWND(window.0 as *mut _)),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            )
        };
    };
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
        toggle_fullscreen(hwnd);
        // SAFETY: standard message loop on the thread that owns the window.
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let mut message = MSG::default();
            while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        if reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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
    stop.abort();
    if let Some(timer) = timer {
        timer.abort();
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
    STATE.with(|state| state.borrow_mut().take());
    Ok(Ended {
        reason: reason
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take(),
        summary,
        timed_out: timed_out.load(Ordering::Acquire),
        stream: *session.stream.borrow(),
    })
}

/// The session window, centered in `work_area`, on the monitor it belongs to.
fn create(title: &str, work_area: Rect) -> Result<HWND> {
    let placed = work_area.centered(1280, 720);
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
            lpszClassName: w!("macstream.session"),
            ..Default::default()
        };
        // Registering twice in one process fails harmlessly; the first registration stays.
        RegisterClassExW(&class);
        CreateWindowExW(
            // Files dropped on the window go to the host.
            WS_EX_ACCEPTFILES,
            PCWSTR(w!("macstream.session").as_ptr()),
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

/// Switches between a normal window and borderless fullscreen on its monitor.
fn toggle_fullscreen(hwnd: HWND) {
    let saved = with_state(|state| state.windowed.take()).flatten();
    // SAFETY: Win32 calls on our own window with valid structures.
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE);
        match saved {
            Some(placement) => {
                SetWindowLongW(hwnd, GWL_STYLE, style | WS_OVERLAPPEDWINDOW.0 as i32);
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
            None => {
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
                    return;
                }
                SetWindowLongW(hwnd, GWL_STYLE, style & !(WS_OVERLAPPEDWINDOW.0 as i32));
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
                with_state(|state| state.windowed = Some(placement));
            }
        }
    }
    with_state(|state| state.shared.set_fullscreen(state.windowed.is_some()));
}

fn perform(shortcut: Shortcut, hwnd: HWND) {
    match shortcut {
        Shortcut::ToggleFullscreen => toggle_fullscreen(hwnd),
        Shortcut::ToggleStats => {
            with_state(|state| state.shared.toggle_stats());
        }
        Shortcut::ToggleMute => {
            with_state(|state| match &state.sound {
                Some(sound) => {
                    let muted = sound.toggle_mute();
                    debug!(muted, "sound toggled");
                }
                None => debug!("no sound to mute"),
            });
        }
        Shortcut::ToggleMicrophone => {
            with_state(|state| match &state.microphone {
                Some(microphone) => {
                    let muted = microphone.toggle_mute();
                    debug!(muted, "microphone toggled");
                }
                None => debug!("no microphone to mute"),
            });
        }
        Shortcut::ToggleClipboard => {
            // The render thread hears the change and says what it did.
            with_state(|state| {
                let shared = state.sharing.status().mine.clipboard;
                state.sharing.set(Sharing { clipboard: !shared });
            });
        }
        Shortcut::SendFiles => {
            with_state(|state| {
                let sharing = state.sharing.clone();
                // Reading the clipboard may wait for another app; the window does not.
                std::thread::spawn(move || sharing.send_files(macstream_clipboard::copied_files()));
            });
        }
        Shortcut::CancelFiles => {
            with_state(|state| state.sharing.cancel_files());
        }
        Shortcut::NextDisplay => {
            with_state(|state| state.show(displays::next));
        }
        Shortcut::ShowDisplay(number) => {
            with_state(|state| {
                state.show(|displays, _| displays::numbered_at(displays, number.into()));
            });
        }
        Shortcut::MadeDisplay => {
            with_state(|state| match state.made {
                Some(mode) => state.input.show(Target::Virtual(mode)),
                None => debug!("the host cannot make a display for the session"),
            });
        }
        // SAFETY: posting to our own window.
        Shortcut::Disconnect => {
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
        Shortcut::Menu => {
            with_state(|state| state.menu(|menu, _| menu.toggle()));
        }
    }
}

/// Does what the session menu's `item` stands for. Like [`perform`], it runs outside the
/// window state, since some of it sends messages.
fn act(item: Item, hwnd: HWND) {
    match item {
        Item::Display(display) => {
            with_state(|state| state.show(|_, _| Some(display)));
        }
        Item::NewDisplay => perform(Shortcut::MadeDisplay, hwnd),
        // The menu opens and closes its own list.
        Item::Displays => {}
        Item::Video(video) => {
            with_state(|state| match state.shared.video_formats(video) {
                Some(formats) => state.input.formats(formats),
                None => debug!("this session has no choice of video"),
            });
        }
        Item::Toggle(toggle) => {
            perform(toggle.shortcut(), hwnd);
            // The open panel shows the new state; sound and the microphone wake nothing else.
            with_state(|state| state.shared.wake.notify_one());
        }
        Item::Disconnect => perform(Shortcut::Disconnect, hwnd),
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

    /// Asks the host to show the display `choose` picks from its displays and the one shown
    /// now. The window follows when the host's stream changes. Even the display shown now is
    /// asked for, since it replaces an earlier ask the host may not have carried out yet.
    fn show(&mut self, choose: impl FnOnce(&[Display], DisplayId) -> Option<DisplayId>) {
        let current = self.stream.borrow().display;
        match choose(&self.displays.borrow(), current) {
            Some(display) => self.input.show(Target::Display(display)),
            None => debug!("the host has no such display"),
        }
    }

    fn release_all(&mut self) {
        self.input.send(InputEvent::ReleaseAll);
        self.held.clear();
    }

    fn key(&mut self, event: &KBDLLHOOKSTRUCT) -> KeyAction {
        // SAFETY: plain query.
        if unsafe { GetForegroundWindow() } != self.hwnd {
            return KeyAction::Pass;
        }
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
        match with_state(|state| (state.key(event), state.hwnd)) {
            Some((KeyAction::Consume, _)) => return LRESULT(1),
            Some((KeyAction::Shortcut(shortcut), hwnd)) => {
                perform(shortcut, hwnd);
                return LRESULT(1);
            }
            Some((KeyAction::Menu(item), hwnd)) => {
                act(item, hwnd);
                return LRESULT(1);
            }
            _ => {}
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
        let pressed = with_state(|state| state.button(which, down, client(lparam)));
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
            with_state(|state| state.sharing.send_files(paths));
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            with_state(|state| state.moved(client(lparam)));
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            with_state(|state| {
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
            with_state(|state| {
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
            let cursor = with_state(|state| state.cursor());
            // SAFETY: plain call with a live cursor or none.
            unsafe { SetCursor(cursor.flatten()) };
            LRESULT(1)
        }
        WM_POINTER_CHANGED => {
            with_state(|state| state.update_pointer());
            LRESULT(0)
        }
        WM_SIZE => {
            let (width, height) = (lparam.0 as u16 as u32, (lparam.0 >> 16) as u16 as u32);
            with_state(|state| {
                state.shared.set_window((width, height), scale(state.hwnd));
                state.update_pointer();
            });
            LRESULT(0)
        }
        WM_DPICHANGED => {
            // A window keeps its size in pixels on a display of another scale unless it takes
            // the size Windows suggests; a fullscreen one already fills its display.
            if with_state(|state| state.windowed.is_none()) == Some(true) {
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
            with_state(|state| {
                let size = state.shared.window_size();
                state.shared.set_window(size, scale(state.hwnd));
            });
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if wparam.0 as u16 as u32 == WA_INACTIVE {
                with_state(|state| {
                    state.menu(|menu, _| menu.close());
                    state.release_all();
                });
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_SESSION_ENDED | WM_CLOSE => {
            // SAFETY: destroying our own window.
            let _ = unsafe { DestroyWindow(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            with_state(State::release_all);
            // SAFETY: plain call ending the message loop.
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        // SAFETY: default handling for everything else.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}
