//! Where the session's windows are: opening each where it was left, full screen on its monitor and
//! back, a stream that fits the monitor it comes to rest on, and remembering where it was left.

use anyhow::{Context, Result};
use deskstream_proto::control::Slot;
use tracing::warn;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_STYLE, GetWindowLongW, GetWindowPlacement, GetWindowRect, HWND_TOP, IsIconic,
    SHOW_WINDOW_CMD, SW_HIDE, SW_SHOW, SW_SHOWMAXIMIZED, SW_SHOWMINIMIZED, SW_SHOWNORMAL,
    SWP_FRAMECHANGED, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SetWindowLongW,
    SetWindowPlacement, SetWindowPos, WINDOWPLACEMENT, WPF_RESTORETOMAXIMIZED, WS_OVERLAPPEDWINDOW,
    WS_POPUP,
};

use super::{create, with_app, with_state};
use crate::geometry::Rect;
use crate::places::{Fill, Place, Places};
use crate::win::monitor::{self, Monitor};
use crate::win::render::WindowHandle;

/// How far a new window sits from the one that asked for it, in pixels.
const CASCADE: i32 = 32;

/// Where a new window opens.
pub(super) enum Opening {
    /// Where it was left, on a monitor that is there.
    Left { place: Place, monitor: Monitor },
    /// Full screen.
    Filling(Monitor),
    /// Beside the window that asked for it.
    Beside(WindowHandle),
}

/// A window made where it opens, but not shown yet.
pub(super) struct Placed {
    pub hwnd: HWND,
    pub placement: Placement,
    /// How to show it.
    pub show: SHOW_WINDOW_CMD,
}

/// How a window sits on its monitor.
pub(super) struct Placement {
    /// Its place for when it leaves full screen, while it is in it.
    pub windowed: Option<WINDOWPLACEMENT>,
    /// What a full screen window fills, once it came to rest.
    filled: Option<Rect>,
    /// The person is dragging the window or its edge.
    pub dragged: bool,
    /// The monitor the person left the window on, by name. On another, Windows put it there.
    left_on: String,
}

impl Opening {
    /// Where the window of stream `slot` was left, if that is on one of `monitors`.
    pub fn left(places: &Places, slot: Slot, monitors: &[Monitor]) -> Option<Self> {
        let place = places.get(slot)?;
        let monitor = monitors.iter().find(|other| other.name == place.monitor)?;
        Some(Self::Left {
            place: place.clone(),
            monitor: monitor.clone(),
        })
    }

    /// Makes the window. It counts as left on the monitor of `remembered`, its place in the last
    /// session, even while that is not connected: opening elsewhere meanwhile does not replace it.
    pub fn create(&self, title: &str, remembered: Option<&Place>) -> Result<Placed> {
        let (rect, fill) = match self {
            Self::Left { place, monitor } => (place.on(monitor.work_area), place.fill),
            Self::Filling(monitor) => (monitor.work_area.centered(1280, 720), Fill::FullScreen),
            Self::Beside(beside) => {
                let beside = window_rect(HWND(beside.0 as *mut _))
                    .context("could not find the window that asked")?;
                let rect = Rect {
                    left: beside.left + CASCADE,
                    top: beside.top + CASCADE,
                    width: 1280,
                    height: 720,
                };
                (rect, Fill::Window)
            }
        };
        let hwnd = create(title, rect)?;
        // Before the swap chain is made, so DXGI allocates at the full monitor size on a WS_POPUP
        // window without an initial ResizeBuffers.
        let windowed = (fill == Fill::FullScreen)
            .then(|| enter_fullscreen(hwnd))
            .flatten();
        let show = if fill == Fill::Maximized {
            SW_SHOWMAXIMIZED
        } else {
            SW_SHOW
        };
        let left_on = match remembered {
            Some(place) => place.monitor.clone(),
            None => monitor::of_window(hwnd).map_or_else(
                |error| {
                    warn!("a window is remembered only once it is moved: {error:#}");
                    String::new()
                },
                |monitor| monitor.name,
            ),
        };
        Ok(Placed {
            hwnd,
            placement: Placement {
                windowed,
                filled: None,
                dragged: false,
                left_on,
            },
            show,
        })
    }
}

/// Window `hwnd` came to rest, perhaps on another monitor or on one whose mode changed: asks for
/// a stream that fits it there. `by_user` says that the person put it there, rather than Windows
/// as when a monitor goes away, and so that it is to open there from now on.
pub(super) fn settled(hwnd: HWND, by_user: bool) {
    if with_state(hwnd, |state| state.placement.dragged) != Some(false) {
        return;
    }
    let monitor = match monitor::of_window(hwnd) {
        Ok(monitor) => monitor,
        Err(error) => return warn!("a window keeps its stream: {error:#}"),
    };
    // SAFETY: plain query.
    let minimized = unsafe { IsIconic(hwnd) }.as_bool();
    let refill = with_state(hwnd, |state| {
        state.controls.follow(monitor.screen);
        let placement = &mut state.placement;
        if by_user {
            placement.left_on.clone_from(&monitor.name);
        }
        if placement.windowed.is_none() {
            placement.filled = None;
            return false;
        }
        // A minimized one fills its monitor once it is back.
        !minimized
            && placement
                .filled
                .replace(monitor.bounds)
                .is_some_and(|filled| filled != monitor.bounds)
    });
    if refill == Some(true) {
        fill(hwnd, monitor.bounds);
    }
    if by_user {
        remember();
    }
}

/// Keeps where the windows are for the next session with the host, but for those Windows moved
/// off the monitor they were left on.
pub(super) fn remember() {
    let windows = with_app(|app| {
        app.windows
            .iter()
            .map(|state| {
                let Placement {
                    windowed, left_on, ..
                } = &state.placement;
                (state.hwnd, state.slot(), *windowed, left_on.clone())
            })
            .collect::<Vec<_>>()
    })
    .unwrap_or_default();
    let mut left = Vec::new();
    for (hwnd, slot, windowed, left_on) in windows {
        match place(hwnd, windowed) {
            Ok(place) if place.monitor == left_on => left.push((slot, place)),
            Ok(_) => {}
            Err(error) => warn!(slot, "could not remember where a window is: {error:#}"),
        }
    }
    with_app(|app| app.places.leave(left));
}

/// Where window `hwnd` is, `windowed` being its place outside full screen while it is in it.
fn place(hwnd: HWND, windowed: Option<WINDOWPLACEMENT>) -> Result<Place> {
    let monitor = monitor::of_window(hwnd)?;
    let mut placement = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: a window handle and an out pointer.
    unsafe { GetWindowPlacement(hwnd, &mut placement) }.context("could not read its placement")?;
    let shown = SHOW_WINDOW_CMD(placement.showCmd as i32);
    let minimized = shown == SW_SHOWMINIMIZED;
    let fill = if windowed.is_some() {
        Fill::FullScreen
    } else if shown == SW_SHOWMAXIMIZED
        || minimized && placement.flags.contains(WPF_RESTORETOMAXIMIZED)
    {
        Fill::Maximized
    } else {
        Fill::Window
    };
    let window = if fill == Fill::Window && !minimized {
        // Not the placement's, which for a snapped window is where it was before.
        let rect = window_rect(hwnd)?;
        Rect {
            left: rect.left - monitor.work_area.left,
            top: rect.top - monitor.work_area.top,
            ..rect
        }
    } else {
        // In workspace coordinates, which are the screen's less what the taskbar takes at the
        // monitor's left and top. So this is from the work area's corner.
        let normal = rect(windowed.unwrap_or(placement).rcNormalPosition);
        Rect {
            left: normal.left - monitor.bounds.left,
            top: normal.top - monitor.bounds.top,
            ..normal
        }
    };
    Ok(Place {
        monitor: monitor.name,
        fill,
        window,
    })
}

fn window_rect(hwnd: HWND) -> Result<Rect> {
    let mut found = RECT::default();
    // SAFETY: a window handle, perhaps of a window gone, and an out pointer.
    unsafe { GetWindowRect(hwnd, &mut found) }.context("could not find the window")?;
    Ok(rect(found))
}

fn rect(rect: RECT) -> Rect {
    Rect {
        left: rect.left,
        top: rect.top,
        width: rect.right - rect.left,
        height: rect.bottom - rect.top,
    }
}

/// Makes the borderless window `hwnd` cover `area`, all of its monitor.
fn fill(hwnd: HWND, area: Rect) {
    // SAFETY: plain call on our own window.
    let moved = unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            area.left,
            area.top,
            area.width,
            area.height,
            SWP_NOOWNERZORDER | SWP_FRAMECHANGED,
        )
    };
    if let Err(error) = moved {
        warn!(%error, "could not make a window fill its monitor");
    }
}

/// Switches `hwnd` into borderless fullscreen on its monitor and returns its saved windowed
/// placement so exiting fullscreen restores it.
fn enter_fullscreen(hwnd: HWND) -> Option<WINDOWPLACEMENT> {
    let area = match monitor::of_window(hwnd) {
        Ok(monitor) => monitor.bounds,
        Err(error) => {
            warn!("a window stays as it is: {error:#}");
            return None;
        }
    };
    // SAFETY: Win32 calls on our own window with valid structures.
    unsafe {
        let mut placement = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if let Err(error) = GetWindowPlacement(hwnd, &mut placement) {
            warn!(%error, "could not read a window's place, so it stays as it is");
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
        fill(hwnd, area);
        Some(placement)
    }
}

/// Switches between a normal window and borderless fullscreen on its monitor.
pub(super) fn toggle_fullscreen(hwnd: HWND) {
    let saved = with_state(hwnd, |state| state.placement.windowed.take()).flatten();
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
                with_state(hwnd, |state| state.placement.windowed = Some(placement));
            }
        }
    }
    with_state(hwnd, |state| {
        state
            .controls
            .shared
            .set_fullscreen(state.placement.windowed.is_some());
    });
    settled(hwnd, true);
}
