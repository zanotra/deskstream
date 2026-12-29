//! When a capture may send its next picture: about as often as the session's frame rate, without
//! holding back pictures that come at about that rate.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How long an idle Desktop Duplication wait lasts when no frame is pending and no keyframe was
/// requested. Short enough that a keyframe request or stop arriving mid-wait on a still screen
/// wakes within 50 ms.
pub const STILL_SCREEN_POLL: Duration = Duration::from_millis(50);

/// How long to wait in `AcquireNextFrame` before checking the pacer or sending a frame.
/// When a pending frame or a keyframe re-encode of the last frame is ready, waits only until the
/// pacer allows sending it (`due`, which is zero on a still screen).
pub fn capture_wait_ms(due: Duration, has_pending: bool, keyframe_with_last: bool) -> u32 {
    let wait = if has_pending || keyframe_with_last {
        due
    } else {
        STILL_SCREEN_POLL
    };
    // A zero DXGI timeout polls immediately, so round every positive wait up.
    wait.as_nanos().div_ceil(1_000_000) as u32
}

/// Keeps sent pictures at least 0.85 of an interval apart. A screen up to 18% faster than the
/// session then waits for nothing, and a much faster one sends at most 18% more often, at up to
/// 18% over the bitrate. Keeping to the session's rate itself means holding pictures back: a
/// 64 Hz animation on a 540 Hz display waited 7.4 ms at the median against a 60 fps session,
/// with a full interval and with a schedule that advances an interval at a time alike.
pub struct Pacer {
    gap: Duration,
    last: Option<Instant>,
}

impl Pacer {
    pub fn new(fps: u32) -> Self {
        Self {
            gap: Duration::from_secs_f64(0.85 / f64::from(fps.max(1))),
            last: None,
        }
    }

    /// How long until a picture may go; zero when it may go now.
    pub fn wait(&self, now: Instant) -> Duration {
        self.last.map_or(Duration::ZERO, |last| {
            (last + self.gap).saturating_duration_since(now)
        })
    }

    /// Records a picture sent at `now`.
    pub fn sent(&mut self, now: Instant) {
        self.last = Some(now);
    }
}

/// Which pictures a stream slower than its display takes, for a capture that stamps each with the
/// refresh it belongs to. A slot comes once a frame, and a picture goes in the first one it can.
/// Times are in seconds on the stamps' clock.
pub struct Slots {
    /// The stream's time between frames, and the display's between refreshes.
    frame: f64,
    refresh: f64,
    /// Whether a frame lasts a whole number of refreshes, so that slots can follow them.
    whole: bool,
    /// The slot last used.
    last: Option<f64>,
    /// Pictures in a row that waited for their slot.
    waited: u32,
    /// How long before their stamps recent pictures came, negative after them.
    leads: VecDeque<f64>,
}

impl Slots {
    /// About half a second of a 120 Hz display.
    const LEADS_KEPT: usize = 60;
    /// More pictures in a row than this that waited mean that the slots fall between them, as for
    /// a 60 fps video that began on the other refresh. Each move brings a frame forward, so fewer
    /// would let pictures that come a little too fast go well above the stream's rate.
    const WAITED: u32 = 30;

    /// None for a stream that takes every refresh. A display that reports no rate counts as 60 Hz.
    pub fn new(fps: u32, display_hz: f64) -> Option<Self> {
        let display_fps = crate::sizing::display_rate(display_hz);
        if fps >= display_fps {
            return None;
        }
        // 119.88 Hz is a whole number of refreshes from 60 fps too.
        let ratio = f64::from(display_fps) / f64::from(fps.max(1));
        let whole = ratio.fract() == 0.0;
        let refresh = 1.0 / if display_hz >= 1.0 { display_hz } else { 60.0 };
        Some(Self {
            frame: ratio * refresh,
            refresh,
            whole,
            last: None,
            waited: 0,
            leads: VecDeque::with_capacity(Self::LEADS_KEPT),
        })
    }

    /// Notes that the picture stamped `stamp` came at `now`.
    pub fn came(&mut self, stamp: f64, now: f64) {
        if self.leads.len() == Self::LEADS_KEPT {
            self.leads.pop_front();
        }
        self.leads.push_back(stamp - now);
    }

    /// How long the picture stamped `stamp` must wait at `now`; zero when it may go now.
    pub fn wait(&self, stamp: f64, now: f64) -> Duration {
        let Some(last) = self.last else {
            return Duration::ZERO;
        };
        let next = last + self.frame;
        // The refresh nearest the slot is the one for it.
        if stamp >= next - self.refresh / 2.0 {
            return Duration::ZERO;
        }
        // When a picture of the slot's own refresh would have come, even a little late: it is
        // newer and should go instead. On a 120 Hz Mac one in twenty came 2 ms after the median.
        let due = next - self.lead() + self.refresh / 4.0;
        Duration::try_from_secs_f64(due - now).unwrap_or(Duration::ZERO)
    }

    /// Notes that the picture stamped `stamp` went.
    pub fn sent(&mut self, stamp: f64) {
        let next = self.last.map(|last| last + self.frame);
        let waited = next.is_some_and(|next| stamp < next - self.refresh / 2.0);
        self.waited = if waited { self.waited + 1 } else { 0 };
        self.last = Some(match next {
            // Moving the slots onto the pictures lets the next one go at once.
            _ if self.whole && self.waited > Self::WAITED => {
                self.waited = 0;
                stamp
            }
            Some(next) if waited => next,
            // No refresh falls right on the slot. Counting from the one taken would lose frames.
            Some(next) if !self.whole && stamp <= next + self.refresh / 2.0 => next,
            _ => stamp,
        });
    }

    fn lead(&self) -> f64 {
        let mut leads: Vec<f64> = self.leads.iter().copied().collect();
        leads.sort_by(f64::total_cmp);
        leads.get(leads.len() / 2).map_or(0.0, |lead| lead.max(0.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends pictures arriving at `arrivals` as the capture does: each waits until the pacer lets
    /// it go, unless a newer one arrives first and takes its place. Gives how long each sent
    /// picture waited, and when it went.
    fn send(fps: u32, arrivals: &[Instant]) -> Vec<(Duration, Instant)> {
        let mut pacer = Pacer::new(fps);
        let mut sent = Vec::new();
        for (index, &arrived) in arrivals.iter().enumerate() {
            let go = arrived + pacer.wait(arrived);
            if arrivals.get(index + 1).is_some_and(|&next| next < go) {
                continue;
            }
            pacer.sent(go);
            sent.push((go - arrived, go));
        }
        sent
    }

    fn ms(ms: f64) -> Duration {
        Duration::from_secs_f64(ms / 1000.0)
    }

    #[test]
    fn a_64_hz_animation_on_a_540_hz_display_waits_for_nothing() {
        let start = Instant::now();
        let refresh = 1000.0 / 540.0;
        let arrivals: Vec<Instant> = (0..640)
            .map(|n| start + ms((n as f64 * 15.625 / refresh).ceil() * refresh))
            .collect();
        let sent = send(60, &arrivals);
        assert_eq!(sent.len(), arrivals.len());
        assert!(sent.iter().all(|(waited, _)| waited.is_zero()));
    }

    #[test]
    fn a_540_hz_source_sends_at_most_18_percent_more_often() {
        let start = Instant::now();
        let arrivals: Vec<Instant> = (0..1080)
            .map(|n| start + ms(n as f64 * 1000.0 / 540.0))
            .collect();
        let sent = send(60, &arrivals);
        // 0.85 of a 60 fps interval apart: at most 70.6 a second.
        for pair in sent.windows(2) {
            assert!(
                pair[1].1 - pair[0].1 >= ms(14.16),
                "{:?}",
                pair[1].1 - pair[0].1
            );
        }
        let seconds = (sent[sent.len() - 1].1 - sent[0].1).as_secs_f64();
        assert!((sent.len() - 1) as f64 / seconds >= 60.0);
    }

    const LEAD: f64 = 0.007;

    /// Runs pictures stamped `stamps` through `slots` as the capture does, each coming about
    /// [`LEAD`] before its stamp, up to 1.5 ms off. Gives each one sent: its stamp, when it came
    /// and when it went.
    fn through_slots(slots: &mut Slots, stamps: &[f64]) -> Vec<(f64, f64, f64)> {
        let arrival = |index: usize| {
            let late = [0.0, 0.0015, -0.0015, 0.0005, -0.0005][index % 5];
            stamps.get(index).map(|stamp| stamp - LEAD + late)
        };
        let mut sent = Vec::new();
        for (index, &stamp) in stamps.iter().enumerate() {
            let came = arrival(index).unwrap();
            slots.came(stamp, came);
            let go = came + slots.wait(stamp, came).as_secs_f64();
            if arrival(index + 1).is_some_and(|next| next < go) {
                continue;
            }
            slots.sent(stamp);
            sent.push((stamp, came, go));
        }
        sent
    }

    /// The refreshes of a `hz` display on which a picture that changes `rate` times a second does.
    fn changes(rate: f64, hz: f64, seconds: f64) -> Vec<f64> {
        let mut stamps: Vec<f64> = (0..(rate * seconds) as u32)
            .map(|n| 100.0 + (f64::from(n) * hz / rate).ceil() / hz)
            .collect();
        stamps.dedup();
        stamps
    }

    fn per_second(sent: &[(f64, f64, f64)]) -> f64 {
        (sent.len() - 1) as f64 / (sent[sent.len() - 1].0 - sent[0].0)
    }

    #[test]
    fn a_stream_takes_every_refresh_of_a_display_no_faster_than_it() {
        assert!(Slots::new(60, 60.0).is_none());
        assert!(Slots::new(120, 119.88).is_none());
        assert!(Slots::new(60, 0.0).is_none(), "an unknown rate is 60 Hz");
        assert!(Slots::new(60, 120.0).is_some());
        assert!(Slots::new(30, 0.0).is_some());
    }

    #[test]
    fn half_the_display_rate_takes_every_second_refresh_at_once() {
        for rate in [60.0, 120.0] {
            let sent = through_slots(
                &mut Slots::new(60, 120.0).unwrap(),
                &changes(rate, 120.0, 4.0),
            );
            assert!((per_second(&sent) - 60.0).abs() < 0.5, "{rate}");
            // The last one of all may wait: no newer one comes.
            for &(_, came, went) in &sent[..sent.len() - 1] {
                assert_eq!(went, came, "{rate}");
            }
        }
    }

    #[test]
    fn pictures_go_no_faster_than_the_stream() {
        for (fps, hz) in [
            (60, 120.0),
            (60, 144.0),
            (100, 120.0),
            (30, 120.0),
            (30, 60.0),
            (60, 119.88),
        ] {
            for rate in [f64::from(fps) * 1.05, f64::from(fps) * 1.5, hz] {
                let sent = through_slots(
                    &mut Slots::new(fps, hz).unwrap(),
                    &changes(f64::min(rate, hz), hz, 10.0),
                );
                let got = per_second(&sent);
                assert!(got <= f64::from(fps) * 1.03, "{fps} of {hz}: {got}");
                // At the display's rate every slot has a picture.
                assert!(
                    rate < hz || got > f64::from(fps) - 0.5,
                    "{fps} of {hz}: {got}"
                );
            }
        }
    }

    #[test]
    fn slots_move_onto_pictures_that_come_between_them() {
        let refresh = 1.0 / 120.0;
        let mut slots = Slots::new(60, 120.0).unwrap();
        slots.sent(100.0);
        // Every second refresh, but the other ones.
        let stamps: Vec<f64> = (0..120)
            .map(|n| 100.0 + f64::from(2 * n + 1) * refresh)
            .collect();
        let sent = through_slots(&mut slots, &stamps);
        assert_eq!(sent.len(), stamps.len());
        assert!(sent[0].2 > sent[0].1);
        assert!(
            sent[Slots::WAITED as usize + 1..]
                .iter()
                .all(|(_, came, went)| went == came)
        );
    }

    #[test]
    fn the_last_picture_before_the_screen_goes_still_is_sent() {
        let mut slots = Slots::new(60, 120.0).unwrap();
        let refresh = 1.0 / 120.0;
        let sent = through_slots(&mut slots, &[100.0, 100.0 + refresh]);
        assert_eq!(sent.len(), 2);
        // In the next slot, when a picture of that refresh would have come.
        let slot = 100.0 + 2.0 * refresh - LEAD;
        assert!(sent[1].2 >= slot && sent[1].2 < slot + refresh / 2.0);
    }

    #[test]
    fn a_picture_after_a_still_screen_goes_at_once() {
        let mut slots = Slots::new(60, 120.0).unwrap();
        slots.sent(100.0);
        assert!(slots.wait(160.0, 159.993).is_zero());
        slots.sent(160.0);
        assert!(!slots.wait(160.0 + 1.0 / 120.0, 160.001).is_zero());
    }

    #[test]
    fn capture_wait_wakes_immediately_for_pending_frame_or_still_screen_keyframe() {
        assert_eq!(capture_wait_ms(Duration::ZERO, false, true), 0);
        assert_eq!(capture_wait_ms(Duration::from_nanos(1), true, false), 1);
        assert_eq!(capture_wait_ms(ms(0.9), false, true), 1);
        assert_eq!(capture_wait_ms(ms(4.0), true, false), 4);
        assert_eq!(capture_wait_ms(Duration::ZERO, false, false), 50);
    }
}
