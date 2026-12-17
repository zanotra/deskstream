//! The window without Windows' title bar, behaving as if it had one. winit's undecorated window
//! keeps the styles that give Aero snap, the system menu and the shadow, and makes the whole
//! window client area; this answers Windows' hit-test from the launcher's own bar, so edges
//! resize, the bar moves the window, and the maximise button is Windows' own for Snap Layouts.

use std::cell::Cell;
use std::time::Duration;

use macstream_launcher::chrome::{self, Bar, Edge, Region};
use macstream_launcher::ui::{Chrome, Launcher};
use slint::ComponentHandle;
use slint::winit_030::{WinitWindowAccessor, winit};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TME_NONCLIENT, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows::Win32::UI::WindowsAndMessaging::{
    GetClientRect, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT, HTMAXBUTTON,
    HTRIGHT, HTTOP, HTTOPLEFT, HTTOPRIGHT, IsZoomed, SM_CXPADDEDBORDER, SM_CXSIZEFRAME,
    SW_MAXIMIZE, SW_RESTORE, ShowWindow, WM_MOUSEMOVE, WM_NCHITTEST, WM_NCLBUTTONDBLCLK,
    WM_NCLBUTTONDOWN, WM_NCLBUTTONUP, WM_NCMOUSELEAVE, WM_NCMOUSEMOVE,
};

const SUBCLASS_ID: usize = 1;

thread_local! {
    // The bar's regions and the window, kept here because Windows asks from inside its own
    // message dispatch, where the launcher's state is not to be touched.
    static BAR: Cell<Bar> = Cell::new(Bar::default());
    static UI: Cell<Option<slint::Weak<Launcher>>> = const { Cell::new(None) };
    static HOVER: Cell<bool> = const { Cell::new(false) };
    static PRESSED: Cell<bool> = const { Cell::new(false) };
}

/// Answers Windows' hit-test for `window` from here on, from the bar `ui` draws.
pub fn install(window: &winit::window::Window, ui: &Launcher) {
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    let hwnd = match window.window_handle().map(|handle| handle.as_raw()) {
        Ok(RawWindowHandle::Win32(handle)) => HWND(handle.hwnd.get() as _),
        other => {
            tracing::warn!("no window handle for the title bar: {other:?}");
            return;
        }
    };
    UI.set(Some(ui.as_weak()));
    remember_bar(ui);
    // SAFETY: the window belongs to this thread and outlives the subclass, which Windows removes
    // with it.
    if !unsafe { SetWindowSubclass(hwnd, Some(subclass), SUBCLASS_ID, 0) }.as_bool() {
        tracing::warn!("could not take over the window's hit-test");
    }
}

/// Keeps the bar's regions current; the bar calls this whenever they move.
pub fn remember_bar(ui: &Launcher) {
    BAR.set(Bar {
        height: ui.get_bar_height(),
        drag_from: ui.get_drag_from(),
        drag_to: ui.get_drag_to(),
        maximize_x: ui.get_maximize_x(),
        maximize_width: ui.get_maximize_width(),
    });
}

/// Brings the bar in line with what winit just reported about the window.
pub fn window_event(ui: &Launcher, event: &winit::event::WindowEvent) {
    let chrome = ui.global::<Chrome>();
    match event {
        winit::event::WindowEvent::Focused(focused) => chrome.set_active(*focused),
        // winit's own state, which is current before Slint has seen the resize.
        winit::event::WindowEvent::Resized(_) => {
            let maximized = ui
                .window()
                .with_winit_window(|window| window.is_maximized());
            chrome.set_maximized(maximized.unwrap_or(false));
        }
        _ => {}
    }
}

unsafe extern "system" fn subclass(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    _data: usize,
) -> LRESULT {
    let on_maximize = wparam.0 == HTMAXBUTTON as usize;
    match message {
        WM_NCHITTEST => return LRESULT(hit_test(hwnd, lparam) as isize),
        WM_NCMOUSEMOVE => {
            set_hover(on_maximize);
            if on_maximize {
                let mut track = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE | TME_NONCLIENT,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                // SAFETY: `track` is a valid structure for the call's duration.
                if let Err(error) = unsafe { TrackMouseEvent(&mut track) } {
                    tracing::debug!("could not watch the pointer leave maximise: {error}");
                }
            }
        }
        WM_NCMOUSELEAVE | WM_MOUSEMOVE => {
            set_hover(false);
            set_pressed(false);
        }
        // Windows' own handling would draw and track a classic button, so the press is ours.
        WM_NCLBUTTONDOWN | WM_NCLBUTTONDBLCLK if on_maximize => {
            set_pressed(true);
            return LRESULT(0);
        }
        WM_NCLBUTTONUP if on_maximize => {
            if PRESSED.get() {
                // SAFETY: plain calls on this thread's window.
                unsafe {
                    let command = if IsZoomed(hwnd).as_bool() {
                        SW_RESTORE
                    } else {
                        SW_MAXIMIZE
                    };
                    let _ = ShowWindow(hwnd, command);
                }
            }
            set_pressed(false);
            return LRESULT(0);
        }
        // Released elsewhere, after a press on maximise: no click, and nothing left pressed.
        WM_NCLBUTTONUP => set_pressed(false),
        _ => {}
    }
    // SAFETY: passes the message on unchanged, as a subclass must.
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

fn hit_test(hwnd: HWND, lparam: LPARAM) -> u32 {
    // Screen coordinates, signed, since monitors left of or above the main one are negative.
    let mut point = POINT {
        x: i32::from(lparam.0 as u16 as i16),
        y: i32::from((lparam.0 >> 16) as u16 as i16),
    };
    let mut client = RECT::default();
    // SAFETY: plain calls on this thread's window, with valid out pointers.
    let (dpi, maximized) = unsafe {
        let _ = ScreenToClient(hwnd, &mut point);
        if GetClientRect(hwnd, &mut client).is_err() {
            return HTCLIENT;
        }
        (GetDpiForWindow(hwnd), IsZoomed(hwnd).as_bool())
    };
    // SAFETY: plain calls.
    let border = unsafe {
        GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi) + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
    };
    let region = chrome::region(
        BAR.get(),
        (point.x as f32, point.y as f32),
        (client.right as f32, client.bottom as f32),
        dpi as f32 / 96.0,
        (!maximized).then_some(border as f32),
    );
    match region {
        Region::Client => HTCLIENT,
        Region::Caption => HTCAPTION,
        Region::Maximize => HTMAXBUTTON,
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

fn set_hover(hover: bool) {
    if HOVER.replace(hover) != hover {
        update_chrome(move |ui| ui.global::<Chrome>().set_maximize_hover(hover));
    }
}

fn set_pressed(pressed: bool) {
    if PRESSED.replace(pressed) != pressed {
        update_chrome(move |ui| ui.global::<Chrome>().set_maximize_pressed(pressed));
    }
}

/// Changes the bar's state once Windows' dispatch is over, from the event loop.
fn update_chrome(change: impl FnOnce(&Launcher) + 'static) {
    slint::Timer::single_shot(Duration::ZERO, move || {
        let ui = UI.take();
        if let Some(launcher) = ui.as_ref().and_then(slint::Weak::upgrade) {
            change(&launcher);
        }
        UI.set(ui);
    });
}
