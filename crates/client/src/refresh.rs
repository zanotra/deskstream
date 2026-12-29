//! A display's refreshes: when it shows a picture, for a Mac whose display never says when a
//! drawable reached it, and when to hand a picture over so that it just makes the next one.

use std::collections::VecDeque;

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

    /// Whether a refresh at `time` is a whole number of periods from this one.
    fn agrees_with(&self, time: f64) -> bool {
        let refreshes = (time - self.at) / self.period;
        (refreshes - refreshes.round()).abs() <= 0.1
    }
}

/// Decides when a picture goes to a display that shows it on its next refresh: as late as is safe,
/// so that a newer one can still take its place. Times are in seconds on one clock.
#[derive(Debug, Default)]
pub struct Pacer {
    refreshes: Option<Refreshes>,
    /// Refreshes in a row that came when the ones before said they would.
    steady: u32,
    /// How long recent pictures took from going out to the GPU finishing them.
    work: VecDeque<f64>,
    /// Added to the margin after pictures came too late for their refresh.
    extra: f64,
}

impl Pacer {
    /// Fewer say too little of a display that refreshes when a picture comes, instead of on time.
    const STEADY: u32 = 8;
    /// About a second of pictures.
    const WORK_KEPT: usize = 60;
    /// For the timer, which can be a millisecond late, and for the system to take the picture.
    const SLACK_S: f64 = 0.003;
    /// How late the timer may be before a picture counts as too late to judge the margin by.
    const TIMER_S: f64 = 0.0015;
    const LATE_STEP_S: f64 = 0.001;
    /// Slow, or the margin would be tried too short again every few seconds.
    const EARLY_STEP_S: f64 = 0.000_005;

    /// Notes a refresh. The same one may be noted again.
    pub fn refreshed(&mut self, refreshes: Refreshes) {
        if !(refreshes.period > 0.0 && refreshes.period.is_finite()) {
            return;
        }
        match self.refreshes {
            Some(last) if last.at == refreshes.at => return,
            // Too far apart to compare, as after a still screen.
            Some(last) if (refreshes.at - last.at).abs() > Refreshes::REACH_S => {}
            Some(last) if last.agrees_with(refreshes.at) => {
                self.steady = self.steady.saturating_add(1);
            }
            _ => self.steady = 0,
        }
        self.refreshes = Some(refreshes);
    }

    /// Forgets the refreshes, as when the window moves to another display.
    pub fn forget_refreshes(&mut self) {
        self.refreshes = None;
        self.steady = 0;
    }

    /// Notes how long a picture took from going out to the GPU finishing it.
    pub fn worked(&mut self, seconds: f64) {
        if self.work.len() == Self::WORK_KEPT {
            self.work.pop_front();
        }
        self.work.push_back(seconds);
    }

    /// When a picture ready at `now` should go out, or None for at once: the refreshes or the
    /// GPU's time are unknown, or there is no time to spare.
    pub fn hold_until(&self, now: f64) -> Option<f64> {
        let at = self.next(now)? - self.margin()?;
        (at > now).then_some(at)
    }

    /// The refresh a picture going out at `now` should make, or None when it may well be too late.
    pub fn target(&self, now: f64) -> Option<f64> {
        let next = self.next(now)?;
        (next - now >= self.margin()? - Self::TIMER_S).then_some(next)
    }

    /// Notes that a picture meant for the refresh at `target` was shown at `at`.
    pub fn shown(&mut self, target: f64, at: f64) {
        let Some(Refreshes { period, .. }) = self.refreshes else {
            return;
        };
        self.extra = if at > target + period / 2.0 {
            (self.extra + Self::LATE_STEP_S).min(period)
        } else {
            (self.extra - Self::EARLY_STEP_S).max(0.0)
        };
    }

    fn next(&self, now: f64) -> Option<f64> {
        let refreshes = self.refreshes.filter(|_| self.steady >= Self::STEADY)?;
        refreshes.first_after(now)
    }

    fn margin(&self) -> Option<f64> {
        let longest = self.work.iter().copied().reduce(f64::max)?;
        Some(longest + Self::SLACK_S + self.extra)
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

    const PERIOD: f64 = 1.0 / 60.0;

    /// A pacer that saw `gaps` between refreshes, the last at 100, and pictures that took 2 ms.
    fn pacer(gaps: &[f64]) -> Pacer {
        let mut pacer = Pacer::default();
        let mut at = 100.0 - gaps.iter().sum::<f64>();
        for gap in std::iter::once(&0.0).chain(gaps) {
            at += gap;
            pacer.refreshed(Refreshes { at, period: PERIOD });
        }
        pacer.worked(0.002);
        pacer
    }

    fn steady() -> Pacer {
        pacer(&[PERIOD; 10])
    }

    #[test]
    fn a_picture_waits_until_just_before_the_next_refresh() {
        let at = steady().hold_until(100.001).unwrap();
        // 2 ms for the GPU and 3 ms to be safe.
        assert!((at - (100.0 + PERIOD - 0.005)).abs() < 1e-6, "{at}");
    }

    #[test]
    fn a_picture_with_no_time_to_spare_goes_out_at_once() {
        assert_eq!(steady().hold_until(100.0 + PERIOD - 0.004), None);
        let mut slow = steady();
        slow.worked(0.020);
        assert_eq!(slow.hold_until(100.001), None);
    }

    #[test]
    fn nothing_waits_before_the_display_and_the_gpu_are_known() {
        assert_eq!(Pacer::default().hold_until(100.001), None);
        assert_eq!(pacer(&[PERIOD; 3]).hold_until(100.001), None);
        let mut unmeasured = steady();
        unmeasured.work.clear();
        assert_eq!(unmeasured.hold_until(100.001), None);
        let mut moved = steady();
        moved.forget_refreshes();
        assert_eq!(moved.hold_until(100.001), None);
        // A still screen: the last refresh known is too long ago.
        assert_eq!(steady().hold_until(101.0), None);
    }

    #[test]
    fn nothing_waits_for_a_display_that_refreshes_when_a_picture_comes() {
        let gaps = [
            0.017, 0.021, 0.014, 0.023, 0.018, 0.013, 0.022, 0.019, 0.0145, 0.0215,
        ];
        assert_eq!(pacer(&gaps).hold_until(100.001), None);
    }

    #[test]
    fn skipped_refreshes_and_repeated_reports_keep_it_steady() {
        let mut pacer = pacer(&[PERIOD, 2.0 * PERIOD, PERIOD, 3.0 * PERIOD].repeat(3));
        let last = pacer.refreshes.unwrap();
        pacer.refreshed(last);
        assert!(pacer.hold_until(100.001).is_some());
    }

    #[test]
    fn missed_refreshes_lengthen_the_margin() {
        let mut pacer = steady();
        let before = pacer.hold_until(100.001).unwrap();
        let target = pacer.target(before + 0.001).unwrap();
        assert!((target - (100.0 + PERIOD)).abs() < 1e-6);
        pacer.shown(target, target + PERIOD);
        let after = pacer.hold_until(100.001).unwrap();
        assert!((before - after - 0.001).abs() < 1e-6, "{before} {after}");
        // One on time hardly shortens it again.
        pacer.shown(target, target);
        let later = pacer.hold_until(100.001).unwrap();
        assert!(later > after && later - after < 0.000_1);
    }

    #[test]
    fn a_picture_sent_too_late_says_nothing_of_the_margin() {
        assert_eq!(steady().target(100.0 + PERIOD - 0.002), None);
    }
}
