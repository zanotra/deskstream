//! How far a client's scrolling moves a Mac, in points. macOS speeds a mouse's wheel up before
//! any app sees it, but not events that are posted, so the host does it for a client that sends
//! its wheel as it turned.

use std::time::{Duration, Instant};

use deskstream_proto::input::{POINTS_PER_NOTCH, SCROLL_NOTCH};

/// macOS's own mouse scroll speed until someone moves its slider.
pub const DEFAULT_SPEED: f64 = 0.3125;

/// How long ago a notch stops counting towards the pace, by a factor of e.
const PACE_MEMORY: Duration = Duration::from_millis(150);
/// Up to this pace, about 10 notches a second, each notch goes its plain distance.
const SLOW_PACE: f64 = 2.0;
/// From this pace on, about 40 notches a second, each goes [`TOP_GAIN`] times as far.
const FAST_PACE: f64 = 6.5;
const TOP_GAIN: f64 = 4.0;

/// Both axes of one session's scrolling.
#[derive(Debug, Default)]
pub struct Scroll {
    /// The Mac's mouse scroll speed, to apply to a wheel sent as it turned. None for a client
    /// whose own system sped its scrolling up.
    speed: Option<f64>,
    x: Axis,
    y: Axis,
}

impl Scroll {
    /// Scrolling for a client that sends its wheel as it turned, at the Mac's mouse scroll
    /// `speed`: from 0 to 1 as its slider goes, or negative where acceleration is turned off.
    pub fn raw_wheel(speed: f64) -> Self {
        Self {
            speed: Some(if speed.is_finite() {
                speed
            } else {
                DEFAULT_SPEED
            }),
            ..Self::default()
        }
    }

    /// The whole points to scroll for `dx` and `dy` in [`SCROLL_NOTCH`] units. Fractions stay for
    /// the next event.
    pub fn points(&mut self, dx: i32, dy: i32, now: Instant) -> (i32, i32) {
        (
            self.x.points(dx, self.speed, now),
            self.y.points(dy, self.speed, now),
        )
    }
}

#[derive(Debug, Default)]
struct Axis {
    /// What is left of a point not scrolled yet, in parts of [`SCROLL_NOTCH`] so that thirds of a
    /// point add up exactly.
    left: f64,
    /// The last event that turned a wheel by whole notches.
    last: Option<Turn>,
}

#[derive(Clone, Copy, Debug)]
struct Turn {
    at: Instant,
    /// Notches turned lately, each counting less as it ages, with the sign of their direction.
    pace: f64,
}

impl Axis {
    fn points(&mut self, units: i32, speed: Option<f64>, now: Instant) -> i32 {
        if units == 0 {
            return 0;
        }
        let notch = f64::from(SCROLL_NOTCH);
        let mut distance = f64::from(units) * f64::from(POINTS_PER_NOTCH);
        if let Some(speed) = speed {
            distance *= 1.0 + 2.0 * speed.clamp(0.0, 1.0);
            // Touchpads mostly send parts of a notch, already sped up by their driver. One that
            // sends whole notches cannot be told from a wheel.
            if speed >= 0.0 && units % SCROLL_NOTCH == 0 {
                distance *= self.gain(f64::from(units) / notch, now);
            }
        }
        let total = self.left + distance;
        self.left = total % notch;
        (total / notch).trunc() as i32
    }

    /// How many times its plain distance a turn of `notches` goes. It follows the pace over
    /// several events, so a few the network delivered together do not count as a fast spin.
    fn gain(&mut self, notches: f64, now: Instant) -> f64 {
        let before = match self.last {
            Some(last) if last.pace.signum() == notches.signum() => {
                let age = now.saturating_duration_since(last.at);
                last.pace * (-age.as_secs_f64() / PACE_MEMORY.as_secs_f64()).exp()
            }
            _ => 0.0,
        };
        // Bounded, so that a long spin does not keep speeding up the turns after it.
        let pace = (before + notches).clamp(-FAST_PACE, FAST_PACE);
        self.last = Some(Turn { at: now, pace });
        let fast = (pace.abs() - SLOW_PACE) / (FAST_PACE - SLOW_PACE);
        1.0 + fast.clamp(0.0, 1.0) * (TOP_GAIN - 1.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The points each of `count` notches scrolls down, `apart` from one another.
    fn spin(scroll: &mut Scroll, start: Instant, count: u32, apart: Duration) -> Vec<i32> {
        (0..count)
            .map(|turn| -scroll.points(0, -SCROLL_NOTCH, start + apart * turn).1)
            .collect()
    }

    #[test]
    fn scrolling_sped_up_by_the_client_keeps_its_distance_at_any_pace() {
        let mut scroll = Scroll::default();
        let moved = spin(&mut scroll, Instant::now(), 50, Duration::from_millis(5));
        assert!(moved.iter().all(|points| *points == POINTS_PER_NOTCH));
    }

    #[test]
    fn fractions_of_a_point_wait_for_the_next_event() {
        let mut scroll = Scroll::default();
        let now = Instant::now();
        assert_eq!(scroll.points(0, 2, now), (0, 0));
        assert_eq!(scroll.points(0, 1, now), (0, 1));
        assert_eq!(scroll.points(-SCROLL_NOTCH, 0, now), (-40, 0));
        let thirds: i32 = (0..3).map(|_| scroll.points(0, 40, now).1).sum();
        assert_eq!(thirds, 40);
    }

    #[test]
    fn slow_notches_follow_the_macs_scroll_speed() {
        for (speed, points) in [(0.0, 40), (DEFAULT_SPEED, 65), (1.0, 120), (9.0, 120)] {
            let mut scroll = Scroll::raw_wheel(speed);
            let moved = spin(&mut scroll, Instant::now(), 10, Duration::from_millis(150));
            assert_eq!(moved, [points; 10], "at speed {speed}");
        }
        let (_, unset) = Scroll::raw_wheel(f64::NAN).points(0, SCROLL_NOTCH, Instant::now());
        assert_eq!(unset, 65);
    }

    #[test]
    fn a_fast_spin_speeds_up_to_a_limit_and_a_pause_ends_it() {
        let mut scroll = Scroll::raw_wheel(DEFAULT_SPEED);
        let start = Instant::now();
        let apart = Duration::from_millis(20);
        let moved = spin(&mut scroll, start, 40, apart);
        assert_eq!(moved[0], 65);
        assert!(moved.is_sorted(), "{moved:?}");
        assert_eq!(moved[39], 260);
        let later = start + apart * 40 + Duration::from_millis(500);
        assert_eq!(scroll.points(0, -SCROLL_NOTCH, later), (0, -65));
    }

    #[test]
    fn turning_back_starts_slow_again() {
        let mut scroll = Scroll::raw_wheel(DEFAULT_SPEED);
        let start = Instant::now();
        spin(&mut scroll, start, 40, Duration::from_millis(10));
        let back = start + Duration::from_millis(400);
        // Less the fraction of a point the spin left the other way.
        let (_, moved) = scroll.points(0, SCROLL_NOTCH, back);
        assert!((64..=65).contains(&moved), "{moved}");
    }

    #[test]
    fn touchpads_and_acceleration_turned_off_never_speed_up() {
        let start = Instant::now();
        let mut touchpad = Scroll::raw_wheel(DEFAULT_SPEED);
        let mut moved = 0;
        for step in 0..100 {
            let now = start + Duration::from_millis(8) * step;
            moved += touchpad.points(0, SCROLL_NOTCH / 2, now).1;
        }
        assert_eq!(moved, 50 * 65);

        let mut off = Scroll::raw_wheel(-1.0);
        let moved = spin(&mut off, start, 40, Duration::from_millis(10));
        assert_eq!(moved, [40; 40]);
    }

    #[test]
    fn the_axes_do_not_speed_each_other_up() {
        let mut scroll = Scroll::raw_wheel(DEFAULT_SPEED);
        let start = Instant::now();
        spin(&mut scroll, start, 40, Duration::from_millis(10));
        let now = start + Duration::from_millis(400);
        assert_eq!(scroll.points(SCROLL_NOTCH, 0, now), (65, 0));
    }

    #[test]
    fn the_largest_scroll_a_client_can_send_does_not_overflow() {
        let mut scroll = Scroll::raw_wheel(1.0);
        let now = Instant::now();
        assert_eq!(scroll.points(i32::MIN, i32::MAX, now), (i32::MIN, i32::MAX));
    }
}
