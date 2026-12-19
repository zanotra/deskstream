//! When a capture may send its next picture: about as often as the session's frame rate, without
//! holding back pictures that come at about that rate.

use std::time::{Duration, Instant};

/// How long an idle Desktop Duplication wait lasts when no frame is pending and no keyframe was
/// requested. Short enough that a keyframe request or stop arriving mid-wait on a still screen
/// wakes within 10 ms rather than stalling for 100 ms.
pub const STILL_SCREEN_POLL: Duration = Duration::from_millis(10);

/// How long to wait in `AcquireNextFrame` before checking the pacer or sending a frame.
/// When a pending frame or a keyframe re-encode of the last frame is ready, waits only until the
/// pacer allows sending it (`due`, which is zero on a still screen).
pub fn capture_wait(due: Duration, has_pending: bool, keyframe_with_last: bool) -> Duration {
    if has_pending || keyframe_with_last {
        due
    } else {
        STILL_SCREEN_POLL
    }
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

    #[test]
    fn capture_wait_wakes_immediately_for_pending_frame_or_still_screen_keyframe() {
        assert_eq!(capture_wait(Duration::ZERO, false, true), Duration::ZERO);
        assert_eq!(capture_wait(ms(4.0), true, false), ms(4.0));
        assert_eq!(capture_wait(ms(4.0), false, true), ms(4.0));
        assert_eq!(
            capture_wait(Duration::ZERO, false, false),
            STILL_SCREEN_POLL
        );
        assert!(
            STILL_SCREEN_POLL <= Duration::from_millis(16),
            "still-screen keyframe wake should stay within one 60 Hz frame"
        );
    }
}
