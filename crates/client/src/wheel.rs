//! Turning a Mac's scroll events into the protocol's wheel notches. A trackpad or Magic Mouse
//! scrolls in points and a wheel in lines, both in fractions; what is left of a notch carries to
//! the next event, so slow scrolling still arrives.

use deskstream_proto::input::{POINTS_PER_NOTCH, SCROLL_NOTCH};

/// The fractions of a notch not sent yet, on each axis.
#[derive(Debug, Default)]
pub struct Wheel {
    left: (f64, f64),
}

impl Wheel {
    /// Takes one event's `scrollingDeltaX` and `scrollingDeltaY` and returns what to send, in
    /// [`SCROLL_NOTCH`] units, when it comes to at least one unit. `precise` events count points,
    /// which a Mac host turns back into the same distance; others count lines, one a notch.
    pub fn scroll(&mut self, dx: f64, dy: f64, precise: bool) -> Option<(i32, i32)> {
        let per_unit = if precise {
            f64::from(SCROLL_NOTCH) / f64::from(POINTS_PER_NOTCH)
        } else {
            f64::from(SCROLL_NOTCH)
        };
        // macOS counts positive x as content moving right, which scrolls left: the protocol's
        // negative. Positive y scrolls up in both.
        let x = self.left.0 - dx * per_unit;
        let y = self.left.1 + dy * per_unit;
        let sent = (x.trunc(), y.trunc());
        self.left = (x - sent.0, y - sent.1);
        (sent != (0.0, 0.0)).then_some((sent.0 as i32, sent.1 as i32))
    }

    /// Drops fractions left from an earlier gesture.
    pub fn reset(&mut self) {
        self.left = (0.0, 0.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wheel_line_is_a_notch_and_a_notch_of_points_is_a_notch() {
        let mut wheel = Wheel::default();
        assert_eq!(wheel.scroll(0.0, 1.0, false), Some((0, SCROLL_NOTCH)));
        assert_eq!(wheel.scroll(0.0, -2.0, false), Some((0, -2 * SCROLL_NOTCH)));
        assert_eq!(
            wheel.scroll(0.0, f64::from(POINTS_PER_NOTCH), true),
            Some((0, SCROLL_NOTCH))
        );
    }

    #[test]
    fn horizontal_scrolling_flips_to_the_protocols_direction() {
        let mut wheel = Wheel::default();
        assert_eq!(wheel.scroll(1.0, 0.0, false), Some((-SCROLL_NOTCH, 0)));
    }

    #[test]
    fn fractions_carry_to_the_next_event() {
        let mut wheel = Wheel::default();
        // A third of a unit each time: nothing, nothing, then one unit.
        let third = f64::from(POINTS_PER_NOTCH) / f64::from(SCROLL_NOTCH) / 3.0;
        assert_eq!(wheel.scroll(0.0, third, true), None);
        assert_eq!(wheel.scroll(0.0, third, true), None);
        assert_eq!(wheel.scroll(0.0, third * 1.01, true), Some((0, 1)));
        wheel.scroll(0.0, third, true);
        wheel.reset();
        assert_eq!(wheel.scroll(0.0, third, true), None);
    }
}
