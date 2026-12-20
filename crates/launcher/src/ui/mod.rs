//! Window-local layout, input and software drawing. Coordinates are logical pixels.
mod edit;
mod icons;
mod model;
mod pages;
mod settings;
mod sharing;
mod text;
mod theme;
mod view;
mod widgets;

pub use model::*;
pub use theme::Palette;
pub use view::{CursorKind, InputEvent, Key, LauncherView};

use edit::{Field, TextEditState};
use text::{Face, TextEngine};
use theme::Color;
use view::{FocusId, HitBox};
use widgets::{Frame, Rect, Style};
