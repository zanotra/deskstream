//! Whether each of this PC's sound devices keeps its rate at its shortest period, kept between
//! sessions: finding out takes 200 ms of silence, which would otherwise delay every session's
//! first sound.

use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

/// How long a verdict holds before the device is probed again, so a driver update that changes
/// how it keeps time is noticed.
const VALID: Duration = Duration::from_secs(30 * 24 * 60 * 60);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Periods {
    devices: Vec<Probed>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Probed {
    /// The device's id, as Windows gives it.
    device: String,
    kept: bool,
    /// When it was probed, in seconds since the Unix epoch.
    probed_s: u64,
}

impl Periods {
    /// The verdicts that still hold at `now`, by device id. One from the future, as after the
    /// clock was set back, does not.
    pub fn fresh(&self, now: SystemTime) -> impl Iterator<Item = (&str, bool)> {
        self.devices
            .iter()
            .filter(move |probed| holds(probed.probed_s, now))
            .map(|probed| (probed.device.as_str(), probed.kept))
    }

    /// Keeps `device`'s verdict, probed at `now`, in place of any before it, and forgets those
    /// that no longer hold.
    pub fn record(&mut self, device: &str, kept: bool, now: SystemTime) {
        self.devices
            .retain(|probed| probed.device != device && holds(probed.probed_s, now));
        self.devices.push(Probed {
            device: device.to_owned(),
            kept,
            probed_s: seconds(now),
        });
    }
}

fn holds(probed_s: u64, now: SystemTime) -> bool {
    seconds(now)
        .checked_sub(probed_s)
        .is_some_and(|age| age < VALID.as_secs())
}

fn seconds(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    #[test]
    fn a_verdict_holds_for_thirty_days_and_replaces_the_one_before() {
        let probed = SystemTime::UNIX_EPOCH + 1000 * DAY;
        let mut periods = Periods::default();
        periods.record("sonar", true, probed);
        periods.record("sonar", false, probed);
        periods.record("hdmi", true, probed + DAY);
        let fresh = |at| periods.fresh(at).collect::<Vec<_>>();
        assert_eq!(fresh(probed + 29 * DAY), [("sonar", false), ("hdmi", true)]);
        assert_eq!(fresh(probed + 30 * DAY), [("hdmi", true)]);
        assert_eq!(fresh(probed - DAY), [], "a clock set back probes again");
        periods.record("usb", true, probed + 31 * DAY);
        assert_eq!(
            periods.devices.len(),
            1,
            "recording forgets verdicts that expired"
        );
    }
}
