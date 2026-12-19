//! The window without the OS title bar, behaving as if it had one.
//!
//! On Windows, winit's undecorated window keeps Aero snap, the system menu and the shadow, and
//! makes the whole window client area; a window subclass answers `WM_NCHITTEST` from the
//! launcher's own bar so edges resize and the bar moves the window.
//!
//! On macOS, the same custom title bar draws in a borderless resizable window, and pressing its
//! drag span starts a native window drag.

use deskstream_launcher::ui::{Chrome, Launcher};
use slint::ComponentHandle;
use slint::winit_030::winit;

/// Brings the bar in line with what winit just reported about the window.
pub fn window_event(ui: &Launcher, event: &winit::event::WindowEvent) {
    if let winit::event::WindowEvent::Focused(focused) = event {
        ui.global::<Chrome>().set_active(*focused);
    }
}

#[cfg(windows)]
pub use win::{hide_app, install, remember_bar, show_app, start_drag};

#[cfg(target_os = "macos")]
pub use mac::{hide_app, install, remember_bar, show_app, start_drag};

#[cfg(windows)]
mod win {
    use std::cell::Cell;

    use deskstream_launcher::chrome::{self, Bar, Edge, Region};
    use deskstream_launcher::ui::Launcher;
    use slint::winit_030::winit;
    use slint::winit_030::winit::window::WindowButtons;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetClientRect, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT, HTRIGHT,
        HTTOP, HTTOPLEFT, HTTOPRIGHT, SM_CXPADDEDBORDER, SM_CXSIZEFRAME, WM_NCHITTEST,
    };

    const SUBCLASS_ID: usize = 1;

    thread_local! {
        // The bar's regions, kept here because Windows asks from inside its own message dispatch,
        // where the launcher's state is not to be touched.
        static BAR: Cell<Bar> = Cell::new(Bar::default());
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
        // Slint offers maximise on any resizable window as it makes it, so this comes after.
        // Without it neither a double-click on the bar, Win+Up nor the system menu maximises.
        window.set_enabled_buttons(WindowButtons::MINIMIZE | WindowButtons::CLOSE);
        remember_bar(ui);
        // SAFETY: the window belongs to this thread and outlives the subclass, which Windows
        // removes with it.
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
        });
    }

    /// Windows drags through `HTCAPTION` in `WM_NCHITTEST`, keeping Aero snap and the system menu.
    pub fn start_drag(_window: &winit::window::Window) {}

    pub fn show_app() {}

    pub fn hide_app() {}

    unsafe extern "system" fn subclass(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _id: usize,
        _data: usize,
    ) -> LRESULT {
        if message == WM_NCHITTEST {
            return LRESULT(hit_test(hwnd, lparam) as isize);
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
        let dpi = unsafe {
            let _ = ScreenToClient(hwnd, &mut point);
            if GetClientRect(hwnd, &mut client).is_err() {
                return HTCLIENT;
            }
            GetDpiForWindow(hwnd)
        };
        // SAFETY: plain calls.
        let border = unsafe {
            GetSystemMetricsForDpi(SM_CXSIZEFRAME, dpi)
                + GetSystemMetricsForDpi(SM_CXPADDEDBORDER, dpi)
        };
        let region = chrome::region(
            BAR.get(),
            (point.x as f32, point.y as f32),
            (client.right as f32, client.bottom as f32),
            dpi as f32 / 96.0,
            border as f32,
        );
        match region {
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
}

#[cfg(target_os = "macos")]
mod mac {
    use deskstream_launcher::ui::Launcher;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
    use slint::winit_030::winit;
    use slint::winit_030::winit::window::WindowButtons;

    pub fn install(window: &winit::window::Window, _ui: &Launcher) {
        window.set_enabled_buttons(WindowButtons::MINIMIZE | WindowButtons::CLOSE);
    }

    pub fn remember_bar(_ui: &Launcher) {}

    /// Starts a native AppKit window drag from the current mouse-down event.
    pub fn start_drag(window: &winit::window::Window) {
        if let Err(error) = window.drag_window() {
            tracing::debug!("could not start window drag: {error}");
        }
    }

    /// Shows the app in the Dock and brings it forward while the window is open.
    pub fn show_app() {
        if let Some(mtm) = MainThreadMarker::new() {
            let app = NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
            // Needed to take foreground focus when opened from the menu bar as an accessory app.
            #[allow(deprecated)]
            app.activateIgnoringOtherApps(true);
        }
    }

    /// Returns to menu-bar-only mode while the window is hidden.
    pub fn hide_app() {
        if let Some(mtm) = MainThreadMarker::new() {
            let app = NSApplication::sharedApplication(mtm);
            app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
        }
    }
}
