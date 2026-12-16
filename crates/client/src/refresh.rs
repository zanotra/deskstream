//! When a display shows a picture, worked out from its refreshes, for a Mac whose display never
//! says when a drawable reached it.

/// A display's refreshes: one it began, and the time between them, in seconds on one clock.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Refreshes {
    pub at: f64,
    pub period: f64,
}

impl Refreshes {
    /// Further than this from the known refresh, a small error in the period adds up past a
    /// refresh, as after the display stopped refreshing for a hidden window.
    const REACH_S: f64 = 0.25;

    /// The first refresh after `time`, when the picture ready then could start showing.
    pub fn first_after(&self, time: f64) -> Option<f64> {
        let holds = self.period > 0.0 && (time - self.at).abs() <= Self::REACH_S;
        if !holds {
            return None;
        }
        let refreshes = ((time - self.at) / self.period).floor() + 1.0;
        Some(self.at + refreshes * self.period)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT_60_HZ: Refreshes = Refreshes {
        at: 100.0,
        period: 1.0 / 60.0,
    };

    fn first_after(time: f64) -> Option<f64> {
        AT_60_HZ.first_after(time)
    }

    #[test]
    fn a_picture_ready_between_refreshes_shows_at_the_next() {
        let next = first_after(100.005).unwrap();
        assert!((next - (100.0 + 1.0 / 60.0)).abs() < 1e-9, "{next}");
        let later = first_after(100.040).unwrap();
        assert!((later - 100.05).abs() < 1e-9, "{later}");
    }

    #[test]
    fn a_picture_ready_before_the_known_refresh_shows_at_the_one_after_it() {
        let next = first_after(99.990).unwrap();
        assert!((next - 100.0).abs() < 1e-9, "{next}");
    }

    #[test]
    fn a_picture_ready_on_a_refresh_misses_it() {
        let next = first_after(100.0).unwrap();
        assert!((next - (100.0 + 1.0 / 60.0)).abs() < 1e-9, "{next}");
    }

    #[test]
    fn no_time_far_from_the_known_refresh_or_without_a_period() {
        assert_eq!(first_after(101.0), None);
        assert_eq!(first_after(99.0), None);
        let stopped = Refreshes {
            at: 100.0,
            period: 0.0,
        };
        assert_eq!(stopped.first_after(100.005), None);
    }
}
