//! The DeskStream desktop app: a tray or menu bar icon and a small window listing paired
//! devices, whether each answers, its round trip, and the settings sessions follow. Each session
//! runs as a child `deskstream connect` process.

pub mod chrome;
pub mod core;
pub mod host_ui;
pub mod pages;
pub mod rows;
pub mod state;
pub mod watch;

/// Default logical window size on Windows and macOS: only as tall as the tallest everyday page.
/// A long device list, an open menu or confirmation, or many settings overridden for one device
/// can still make a page scroll.
pub const DEFAULT_WIDTH: f32 = 540.0;
pub const DEFAULT_HEIGHT: f32 = 760.0;

pub mod ui;
