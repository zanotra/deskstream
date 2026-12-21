//! The native shell owns the event loop. Dispatch serially on the main thread,
//! queuing events raised synchronously by a command until the handler returns.
//! Send the current SystemThemeChanged then Wake at startup, even when hidden.
//! WindowResized supplies physical dimensions before the first Redraw.
pub use deskstream_launcher::ui::CursorKind;
use deskstream_launcher::{
    chrome::Bar,
    ui::{InputEvent, TrayHost},
};
use std::{sync::Arc, time::Duration};

#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
pub use mac::{proxy, run};
#[cfg(windows)]
mod win;
#[cfg(windows)]
pub use win::{proxy, run};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TrayState {
    pub hosts: Vec<TrayHost>,
    pub busy: bool,
    pub host_status: String,
    pub host_running: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TimerKind {
    Retell,
    Pin,
    Permissions,
    HostCopied,
    Animation,
    Updates,
}

/// Obtain before run. The initial Wake drains work posted before loop startup.
#[derive(Clone)]
pub struct PlatformProxy(Arc<dyn Fn() + Send + Sync>);
impl PlatformProxy {
    pub fn wake(&self) {
        (self.0)();
    }
}

pub trait PlatformControl {
    /// Sizes are logical pixels. Reopening starts with a fresh native window.
    fn open_window(&mut self, size: (f32, f32), min_size: (f32, f32), light_theme: bool);
    fn close_window(&mut self);
    fn minimize_window(&mut self);
    fn focus_window(&mut self);
    fn start_window_drag(&mut self);
    fn set_window_theme(&mut self, light: bool);
    fn set_cursor(&mut self, cursor: CursorKind);
    fn set_bar(&mut self, bar: Bar);
    fn request_redraw(&mut self);
    /// Borrowed premultiplied RGBA8. Retain a native copy for expose events
    /// where Redraw leaves an unchanged frame alone.
    fn present(&mut self, pixels: &[u8], width_px: u32, height_px: u32);
    fn set_tray(&mut self, state: TrayState);
    /// Replace the interval, or cancel on None. HostCopied is one-shot.
    fn set_timer(&mut self, kind: TimerKind, interval: Option<Duration>);
    /// Deliver Input(Paste(text)) after returning from this callback.
    fn request_paste(&mut self);
    fn quit(&mut self);
}

// The native event producers are supplied by each platform shell.
#[allow(dead_code)]
#[derive(Debug)]
pub enum PlatformEvent {
    Wake,
    Timer(TimerKind),
    TrayOpen,
    TrayOpenHost,
    TrayPairHost,
    TrayAct(usize),
    TrayQuit,
    WindowCloseRequested,
    WindowResized {
        width_px: u32,
        height_px: u32,
        scale: f32,
    },
    WindowMinimized(bool),
    WindowOccluded(bool),
    WindowFocused(bool),
    SystemThemeChanged(bool),
    Input(InputEvent),
    Redraw,
}
