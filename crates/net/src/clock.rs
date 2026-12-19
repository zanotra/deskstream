//! Relating the host's session clock to the client's, so times measured on both machines can be
//! compared. Each ping gives the host's time at about the midpoint of its round trip; the sample
//! with the shortest round trip bounds that guess most tightly.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Instant;

/// Samples kept. Pings go every half second, so the estimate follows clock drift within seconds.
const KEPT: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sample {
    host_minus_client_us: i64,
    round_trip_us: u64,
}

/// The client's clock for a session, and its relation to the host's.
#[derive(Debug)]
pub struct SessionClock {
    epoch: Instant,
    samples: Mutex<VecDeque<Sample>>,
}

impl Default for SessionClock {
    fn default() -> Self {
        Self::new()
    }
}

impl SessionClock {
    pub fn new() -> Self {
        Self {
            epoch: Instant::now(),
            samples: Mutex::new(VecDeque::with_capacity(KEPT)),
        }
    }

    /// Microseconds since the session's client clock started.
    pub fn now_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    /// `at` on this clock; 0 for a time before the session started.
    pub fn us_at(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.epoch).as_micros() as u64
    }

    /// Records a ping sent at `sent_us` and answered at `received_us`, both on this clock, that
    /// the host stamped with `host_us`.
    pub(crate) fn record(&self, sent_us: u64, host_us: u64, received_us: u64) {
        let Some(round_trip_us) = received_us.checked_sub(sent_us) else {
            return;
        };
        let midpoint = sent_us + round_trip_us / 2;
        let mut samples = self.samples();
        if samples.len() == KEPT {
            samples.pop_front();
        }
        samples.push_back(Sample {
            host_minus_client_us: host_us as i64 - midpoint as i64,
            round_trip_us,
        });
    }

    /// Converts a time on the host's session clock to this one, once a ping has been answered.
    pub fn from_host(&self, host_us: u64) -> Option<i64> {
        Some(host_us as i64 - self.best()?.host_minus_client_us)
    }

    /// The sample with the shortest round trip, which bounds the offset most tightly.
    fn best(&self) -> Option<Sample> {
        self.samples()
            .iter()
            .min_by_key(|sample| sample.round_trip_us)
            .copied()
    }

    /// Converts a time on this clock to the host's, once a ping has been answered; None too
    /// for a time before the host's clock started.
    pub fn to_host(&self, client_us: u64) -> Option<u64> {
        u64::try_from(client_us as i64 + self.best()?.host_minus_client_us).ok()
    }

    /// The latest ping's round trip.
    pub fn round_trip_us(&self) -> Option<u64> {
        self.samples().back().map(|sample| sample.round_trip_us)
    }

    fn samples(&self) -> std::sync::MutexGuard<'_, VecDeque<Sample>> {
        // Plain numbers stay usable after a panic elsewhere.
        self.samples
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shortest_round_trip_sets_the_offset() {
        let clock = SessionClock::new();
        assert_eq!(
            clock.from_host(5_000),
            None,
            "nothing before the first pong"
        );
        // The host runs 1000 µs ahead. A slow reply that was stamped late misleads the midpoint
        // guess; the quick one does not, even though it came first.
        clock.record(2_000, 3_000 + 50, 2_100);
        clock.record(5_000, 6_000 + 900, 6_000);
        assert_eq!(clock.from_host(6_000), Some(5_000));
        assert_eq!(clock.to_host(5_000), Some(6_000));
        assert_eq!(clock.round_trip_us(), Some(1_000), "the latest round trip");
    }

    #[test]
    fn a_time_before_the_hosts_clock_started_has_no_place_on_it() {
        let clock = SessionClock::new();
        assert_eq!(clock.to_host(5_000), None, "nothing before the first pong");
        // The host's clock started 3000 µs after this one.
        clock.record(4_000, 1_050, 4_100);
        assert_eq!(clock.to_host(3_000), Some(0));
        assert_eq!(clock.to_host(2_999), None);
    }

    #[test]
    fn old_samples_age_out() {
        let clock = SessionClock::new();
        clock.record(0, 1_000, 10);
        for i in 1..=KEPT as u64 {
            let sent = i * 1_000_000;
            clock.record(sent, sent + 500 + 50, sent + 100);
        }
        assert_eq!(clock.from_host(10_500), Some(10_000));
    }
}
