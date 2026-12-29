//! Where the windows of sessions with a host were left, so the next session opens them there. The
//! first session with a host opens its window on the main monitor, and any other window beside the
//! one that asked for it.

use std::collections::BTreeMap;

use deskstream_net::identity::Fingerprint;
use deskstream_proto::control::Slot;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::data::Data;
use crate::geometry::Rect;

/// How far a window's borders may reach past the monitor, in its pixels: the ones Windows draws
/// around a window to drag it by are mostly invisible, and one against an edge has them outside.
const BORDERS: i32 = 16;

/// Where one window was left.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    /// The monitor, by a name that stays its own from one session to the next.
    pub monitor: String,
    pub fill: Fill,
    /// The window when it fills nothing, from the corner of the monitor's work area, or on a Mac
    /// of the whole display.
    pub window: Rect,
}

/// How much of its monitor a window takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Fill {
    Window,
    /// The work area, with the window's title bar. Only Windows has it.
    Maximized,
    FullScreen,
}

impl Place {
    /// The window's rectangle on its monitor, which gives it `area` now. That may have shrunk
    /// since, so the window is moved, and made smaller if it must be, until all of it is there.
    pub fn on(&self, area: Rect) -> Rect {
        let axis = |start: i32, length: i32, from: i32, room: i32| {
            let (from, room) = (from - BORDERS, room + 2 * BORDERS);
            let length = length.clamp(1, room.max(1));
            let start = from.saturating_add(BORDERS).saturating_add(start);
            (start.clamp(from, from + room - length), length)
        };
        let (left, width) = axis(self.window.left, self.window.width, area.left, area.width);
        let (top, height) = axis(self.window.top, self.window.height, area.top, area.height);
        Rect {
            left,
            top,
            width,
            height,
        }
    }
}

/// Each window's place by the stream it showed: the session's window is 0.
pub type Left = BTreeMap<Slot, Place>;

/// Where a host's windows were left. The default knows of none and keeps nothing for later.
#[derive(Default)]
pub struct Places {
    left: Left,
    kept: Option<(Data, Fingerprint)>,
}

impl Places {
    /// What earlier sessions with `host` left, for this one to use and to add to.
    pub fn of(data: &Data, host: Fingerprint) -> Self {
        let left = data.places(host).unwrap_or_else(|error| {
            warn!("opening the windows as for a first session: {error:#}");
            Left::default()
        });
        Self {
            left,
            kept: Some((data.clone(), host)),
        }
    }

    pub fn get(&self, slot: Slot) -> Option<&Place> {
        self.left.get(&slot)
    }

    /// Keeps `place` for the window of stream `slot`, for this session and the next.
    pub fn leave(&mut self, slot: Slot, place: Place) {
        if self.left.get(&slot) == Some(&place) {
            return;
        }
        let before = self.left.insert(slot, place);
        if let Some((data, host)) = &self.kept
            && let Err(error) = data.set_places(*host, &self.left)
        {
            warn!("could not remember where a window is: {error:#}");
            // So the next time the window comes to rest it is tried again.
            match before {
                Some(before) => self.left.insert(slot, before),
                None => self.left.remove(&slot),
            };
        }
    }

    /// Which of `monitors`, the main one first, each of the first `windows` windows opens on,
    /// then the rest in their order, for the host to make a display for each. The session's
    /// window opens on the main one unless it was left on another.
    pub fn order(&self, windows: usize, monitors: &[&str]) -> Vec<usize> {
        let at = |slot: Slot| {
            let left = self.get(slot)?;
            monitors.iter().position(|&name| name == left.monitor)
        };
        let first = at(0).unwrap_or(0);
        let others = (1..windows).filter_map(|slot| at(Slot::try_from(slot).ok()?));
        let mut order = Vec::new();
        for monitor in std::iter::once(first)
            .chain(others)
            .chain(0..monitors.len())
        {
            if monitor < monitors.len() && !order.contains(&monitor) {
                order.push(monitor);
            }
        }
        order
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn left(monitor: &str) -> Place {
        Place {
            monitor: monitor.into(),
            fill: Fill::FullScreen,
            window: Rect {
                left: 100,
                top: 50,
                width: 1280,
                height: 720,
            },
        }
    }

    #[test]
    fn a_window_keeps_its_place_when_its_monitor_moves() {
        let area = Rect {
            left: -2560,
            top: 200,
            width: 2560,
            height: 1400,
        };
        assert_eq!(
            left("a").on(area),
            Rect {
                left: -2460,
                top: 250,
                width: 1280,
                height: 720
            }
        );
        let snapped = Place {
            window: Rect {
                left: -8,
                top: 0,
                width: 1296,
                height: 1408,
            },
            ..left("a")
        };
        assert_eq!(
            snapped.on(area),
            Rect {
                left: -2568,
                top: 200,
                width: 1296,
                height: 1408
            },
            "against an edge, with its invisible borders past it"
        );
    }

    #[test]
    fn a_window_is_brought_back_onto_a_monitor_that_shrank() {
        let area = Rect {
            left: 0,
            top: 0,
            width: 1024,
            height: 600,
        };
        let far = Place {
            window: Rect {
                left: 2000,
                top: -900,
                width: 800,
                height: 700,
            },
            ..left("a")
        };
        assert_eq!(
            far.on(area),
            Rect {
                left: 1024 + BORDERS - 800,
                top: -BORDERS,
                width: 800,
                height: 600 + 2 * BORDERS
            }
        );
    }

    #[test]
    fn the_next_session_opens_the_windows_where_they_were_left() {
        let dir = tempfile::tempdir().unwrap();
        let data = Data::open(Some(dir.path().to_owned())).unwrap();
        let host = Fingerprint([7; 32]);
        let mut places = Places::of(&data, host);
        places.leave(0, left("main"));
        places.leave(1, left("b"));
        let mut next = Places::of(&data, host);
        assert_eq!(next.get(1), Some(&left("b")));
        next.leave(0, left("c"));
        let last = Places::of(&data, host);
        assert_eq!(last.get(0), Some(&left("c")));
        assert_eq!(
            last.get(1),
            Some(&left("b")),
            "a window that did not open keeps its place"
        );
        let other = Fingerprint([8; 32]);
        assert_eq!(Places::of(&data, other).get(0), None);
        data.forget_places(host).unwrap();
        assert_eq!(Places::of(&data, host).get(0), None);
        data.forget_places(host).unwrap();
    }

    #[test]
    fn the_first_session_opens_on_the_main_monitor() {
        assert_eq!(Places::default().order(2, &["main", "b"]), [0, 1]);
        assert!(Places::default().order(1, &[]).is_empty());
    }

    #[test]
    fn monitors_follow_the_windows_left_on_them() {
        let monitors = ["main", "b", "c"];
        let mut places = Places::default();
        places.leave(1, left("c"));
        assert_eq!(places.order(2, &monitors), [0, 2, 1]);
        assert_eq!(
            places.order(1, &monitors),
            [0, 1, 2],
            "a window that will not open counts for nothing"
        );
        places.leave(0, left("b"));
        assert_eq!(places.order(2, &monitors), [1, 2, 0]);
        places.leave(1, left("b"));
        assert_eq!(places.order(2, &monitors), [1, 0, 2], "two on one monitor");
        places.leave(0, left("gone"));
        assert_eq!(places.order(2, &monitors), [0, 1, 2]);
    }
}
