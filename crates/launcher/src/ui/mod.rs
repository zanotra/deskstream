//! Window-local layout, input and software drawing. Coordinates are logical pixels.
mod edit;
mod icons;
mod model;
mod pages;
mod settings;
mod sharing;
mod theme;
mod update;
mod view;
mod widgets;

pub use model::*;
pub use theme::Palette;
pub use view::{CursorKind, InputEvent, Key, LauncherView};

use deskstream_client::text::{Face, TextEngine};
use edit::{Field, TextEditState};
use theme::Color;
use view::{FocusId, HitBox};
use widgets::{Frame, Rect, Style};
