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

/// The refresh a picture was sent for.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Aim {
    refresh: f64,
    /// Whether it went early enough to judge the margin by.
    in_time: bool,
    /// The display it went to, as in [`Pacer::since`].
    since: f64,
}

/// Decides when a picture goes to a display that shows it on its next refresh: as late as is safe,
/// so that a newer one can still take its place, and one for each refresh. Times are in seconds on
/// one clock.
#[derive(Debug)]
pub struct Pacer {
    refreshes: Option<Refreshes>,
    /// Refreshes in a row that came when the ones before said they would.
    steady: u32,
    /// How long recent pictures took from going out to the GPU finishing them.
    work: VecDeque<f64>,
    /// Added to the margin until pictures come too late for their refresh.
    extra: f64,
    /// The refresh the last picture went for. The next one goes for a later one.
    aimed: Option<f64>,
    /// The least time from the refresh a picture went for until it showed: a system that composes
    /// the window first shows it a refresh later, however early it came.
    delay: Option<f64>,
    /// Pictures sent to learn that delay.
    trials: u32,
    /// The first refresh known, which tells this display from the one before.
    since: f64,
    /// Pictures that went for a refresh up to this one say nothing new of being late.
    judged: f64,
}

impl Default for Pacer {
    fn default() -> Self {
        Self {
            refreshes: None,
            steady: 0,
            work: VecDeque::new(),
            extra: Self::FIRST_EXTRA_S,
            aimed: None,
            delay: None,
            trials: 0,
            since: f64::NEG_INFINITY,
            judged: f64::NEG_INFINITY,
        }
    }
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
    /// Plenty at first, so that few pictures come too late while the margin is found.
    const FIRST_EXTRA_S: f64 = 0.004;
    const LATE_STEP_S: f64 = 0.001;
    /// Slow, or the margin would be tried too short again every few seconds.
    const EARLY_STEP_S: f64 = 0.000_005;
    /// A display that has not said when it showed any of these never will.
    const TRIALS: u32 = 8;
    /// Refreshes until pictures sent after a late one have shown.
    const SETTLES: f64 = 4.0;

    /// Notes a refresh. The same one may be noted again.
    pub fn refreshed(&mut self, refreshes: Refreshes) {
        if !(refreshes.period > 0.0 && refreshes.period.is_finite()) {
            return;
        }
        match self.refreshes {
            Some(last) if last.at == refreshes.at => return,
            // Another display, or a new mode.
            Some(last) if (refreshes.period / last.period - 1.0).abs() > 0.1 => {
                self.forget_refreshes();
            }
            // Too far apart to compare, as after a still screen.
            Some(last) if (refreshes.at - last.at).abs() > Refreshes::REACH_S => {}
            Some(last) if last.agrees_with(refreshes.at) => {
                self.steady = self.steady.saturating_add(1);
            }
            // Another display at the same rate.
            Some(_) => self.forget_refreshes(),
            None => {}
        }
        if self.refreshes.is_none() {
            self.since = refreshes.at;
        }
        self.refreshes = Some(refreshes);
    }

    /// Forgets the display and what was learned of it.
    pub fn forget_refreshes(&mut self) {
        *self = Self {
            work: std::mem::take(&mut self.work),
            ..Self::default()
        };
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
        let (next, margin) = (self.next(now)?, self.margin()?);
        if self.learning() {
            // A whole refresh to spare shows how long the display takes at best.
            return self.refreshes?.first_after(now);
        }
        let at = next - margin;
        (at > now).then_some(at)
    }

    /// Notes that a picture goes out at `now`, and gives the refresh it goes for. None when the
    /// refreshes or the GPU's time are unknown; the next picture then has to wait until this one
    /// shows.
    pub fn aim(&mut self, now: f64) -> Option<Aim> {
        let (refresh, margin) = (self.next(now)?, self.margin()?);
        self.aimed = Some(refresh);
        Some(Aim {
            refresh,
            in_time: refresh - now >= margin - Self::TIMER_S,
            since: self.since,
        })
    }

    /// Notes that [`Self::shown`] will tell of the picture just sent, if the display ever does.
    pub fn awaits_report(&mut self) {
        self.trials = self.trials.saturating_add(1);
    }

    /// Notes that a picture sent for `aim` was shown at `at`.
    pub fn shown(&mut self, aim: Aim, at: f64) {
        let Some(Refreshes { period, .. }) = self.refreshes else {
            return;
        };
        if aim.since != self.since {
            return;
        }
        let took = at - aim.refresh;
        let delay = self.delay.map_or(took, |delay| delay.min(took));
        self.delay = Some(delay);
        if took <= delay + period / 2.0 {
            self.extra = (self.extra - Self::EARLY_STEP_S).max(0.0);
        } else if aim.refresh > self.judged {
            if aim.in_time {
                self.extra = (self.extra + Self::LATE_STEP_S).min(period);
            }
            // The pictures after it queue behind it, each a refresh late, until one is left out.
            self.aimed = self.aimed.map(|aimed| aimed + period);
            self.judged = aim.refresh + Self::SETTLES * period;
        }
    }

    fn learning(&self) -> bool {
        self.delay.is_none() && self.trials < Self::TRIALS
    }

    /// The next refresh no picture has gone for.
    fn next(&self, now: f64) -> Option<f64> {
        let refreshes = self.refreshes.filter(|_| self.steady >= Self::STEADY)?;
        let next = refreshes.first_after(now)?;
        match self.aimed {
            Some(aimed) if next < aimed + refreshes.period / 2.0 => {
                refreshes.first_after(aimed + refreshes.period / 2.0)
            }
            _ => Some(next),
        }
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
        // A picture shown on the refresh it went for.
        pacer.delay = Some(0.0);
        pacer
    }

    fn steady() -> Pacer {
        pacer(&[PERIOD; 10])
    }

    #[test]
    fn the_first_pictures_have_a_whole_refresh_to_spare() {
        let mut pacer = Pacer {
            delay: None,
            ..steady()
        };
        let at = pacer.hold_until(100.012).unwrap();
        assert!((at - (100.0 + PERIOD)).abs() < 1e-6, "{at}");
        // Until the display says when it showed one, or never does.
        for _ in 0..Pacer::TRIALS {
            // A redraw, which nothing is told of, does not count.
            pacer.aim(100.001).unwrap();
            assert!(pacer.learning());
            pacer.awaits_report();
        }
        pacer.aimed = None;
        let at = pacer.hold_until(100.001).unwrap();
        assert!((at - (100.0 + PERIOD - 0.009)).abs() < 1e-6, "{at}");
    }

    #[test]
    fn another_display_starts_over() {
        let faster = 1.0 / 144.0;
        // At once, and after a while without refreshes.
        for start in [100.010, 100.5] {
            let mut pacer = steady();
            let aim = pacer.aim(100.001).unwrap();
            for refresh in 0..=Pacer::STEADY {
                let at = start + f64::from(refresh) * faster;
                pacer.refreshed(Refreshes { at, period: faster });
                // The last one from the old display says nothing of this one.
                pacer.shown(aim, at);
            }
            assert_eq!(pacer.delay, None);
            assert!(pacer.aim(start + 9.0 * faster).is_some());
        }
    }

    #[test]
    fn a_picture_waits_until_just_before_the_next_refresh() {
        let at = steady().hold_until(100.001).unwrap();
        // 2 ms for the GPU, 3 ms to be safe and 4 ms until the display has shown some.
        assert!((at - (100.0 + PERIOD - 0.009)).abs() < 1e-6, "{at}");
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
    fn each_picture_goes_for_a_refresh_of_its_own() {
        let mut pacer = steady();
        let first = pacer.aim(100.001).unwrap();
        assert!((first.refresh - (100.0 + PERIOD)).abs() < 1e-6);
        let at = pacer.hold_until(100.002).unwrap();
        assert!((at - (100.0 + 2.0 * PERIOD - 0.009)).abs() < 1e-6, "{at}");
        let second = pacer.aim(at).unwrap();
        assert!((second.refresh - first.refresh - PERIOD).abs() < 1e-6);
    }

    #[test]
    fn missed_refreshes_lengthen_the_margin_and_leave_one_out() {
        // As when shown on the refresh itself, and when composed first and shown on the next.
        for delay in [0.0, PERIOD] {
            let mut pacer = steady();
            let since = pacer.since;
            let aim = |refresh| Aim {
                refresh,
                in_time: true,
                since,
            };
            pacer.delay = Some(delay);
            let before = pacer.margin().unwrap();
            pacer.aimed = Some(100.0 + PERIOD);
            pacer.shown(aim(100.0 + PERIOD), 100.0 + 2.0 * PERIOD + delay);
            let after = pacer.margin().unwrap();
            assert!((after - before - 0.001).abs() < 1e-6, "{before} {after}");
            assert!((pacer.aimed.unwrap() - (100.0 + 2.0 * PERIOD)).abs() < 1e-6);
            // The one queued behind it is late for the same reason.
            pacer.shown(aim(100.0 + 2.0 * PERIOD), 100.0 + 3.0 * PERIOD + delay);
            assert_eq!(pacer.margin().unwrap(), after);
            // One on time hardly shortens it again.
            pacer.shown(aim(100.0 + 9.0 * PERIOD), 100.0 + 9.0 * PERIOD + delay);
            let later = pacer.margin().unwrap();
            assert!(later < after && after - later < 0.000_1);
        }
    }

    #[test]
    fn a_picture_sent_too_late_says_nothing_of_the_margin() {
        let mut pacer = steady();
        let aim = pacer.aim(100.0 + PERIOD - 0.002).unwrap();
        assert!(!aim.in_time);
        let before = pacer.margin();
        pacer.shown(
            Aim {
                refresh: 100.0,
                in_time: true,
                since: aim.since,
            },
            100.0,
        );
        pacer.shown(aim, aim.refresh + PERIOD);
        assert!(pacer.margin() < before);
    }

    /// Plays pictures arriving `fps` times a second for `seconds` on a display that takes what came
    /// `deadline` before a refresh, one a refresh and in order, and shows it `delay` later. Gives
    /// how long each took from arriving to showing.
    fn play(fps: f64, seconds: f64, deadline: f64, delay: f64) -> Vec<f64> {
        let mut pacer = Pacer {
            delay: None,
            ..steady()
        };
        let mut reports: VecDeque<(Aim, f64)> = VecDeque::new();
        let (mut waiting, mut arrived, mut took) = (None, 0u32, Vec::new());
        let (mut taken, mut hold) = (100.0, None);
        for step in 0..(seconds * 10_000.0) as u32 {
            let now = 100.0 + f64::from(step) / 10_000.0;
            let refresh = 100.0 + ((now - 100.0) / PERIOD).floor() * PERIOD;
            pacer.refreshed(Refreshes {
                at: refresh,
                period: PERIOD,
            });
            while reports.front().is_some_and(|(_, at)| *at <= now) {
                let (aim, at) = reports.pop_front().unwrap();
                pacer.shown(aim, at);
            }
            if now >= 100.0 + f64::from(arrived) / fps {
                waiting = Some(now);
                arrived += 1;
            }
            let Some(came) = waiting else { continue };
            if hold.is_none() {
                hold = Some(pacer.hold_until(now).unwrap_or(now));
            }
            if hold.is_some_and(|at| now < at) {
                continue;
            }
            (hold, waiting) = (None, None);
            let aim = pacer.aim(now).unwrap();
            pacer.awaits_report();
            let catches = 100.0 + ((now + deadline - 100.0) / PERIOD).ceil() * PERIOD;
            taken = f64::max(catches, taken + PERIOD);
            reports.push_back((aim, taken + delay));
            took.push(taken + delay - came);
        }
        took
    }

    #[test]
    fn a_steady_stream_shows_on_every_refresh_whatever_the_display_needs() {
        for delay in [0.0, PERIOD] {
            for deadline in [0.001, 0.006, 0.011] {
                for fps in [60.0, 64.0] {
                    let took = play(fps, 10.0, deadline, delay);
                    let case = format!("{fps} fps, {deadline} s before, {delay} s after");
                    assert!(took.len() > 580, "{case}: {} shown", took.len());
                    // At most a refresh until its turn, then no more than the display needs.
                    let mut settled = took[300..].to_vec();
                    settled.sort_by(f64::total_cmp);
                    let p90 = settled[settled.len() * 9 / 10] - delay;
                    let needed = f64::max(deadline, 0.005) + 0.004;
                    assert!(p90 < PERIOD + needed, "{case}: {p90}");
                }
            }
        }
    }
}
