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

/// Default logical window size, shared across Windows and macOS so the tallest settings pages
/// fit without vertical scrollbars.
pub const DEFAULT_WIDTH: f32 = 540.0;
pub const DEFAULT_HEIGHT: f32 = 860.0;

pub mod ui;
