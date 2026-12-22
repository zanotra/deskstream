//! Keeping an eye on one paired device for as long as the launcher runs.

use std::convert::Infallible;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use deskstream_net::identity::Identity;
use deskstream_net::presence::{PresenceEndpoint, PresenceWatch};
use deskstream_net::store::KnownHost;
use tokio::sync::watch;
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::rows::Observation;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WatchMode {
    /// Every device's round trips are read on whole [`SAMPLE`]s from `since`.
    Visible {
        since: Instant,
    },
    Hidden,
}

impl WatchMode {
    pub fn visible_from_now() -> Self {
        Self::Visible {
            since: Instant::now(),
        }
    }

    pub fn is_visible(&self) -> bool {
        matches!(self, Self::Visible { .. })
    }
}

const SAMPLE: Duration = Duration::from_secs(1);
/// How long the first check may go unanswered before the card says so.
const ANSWER_WAIT: Duration = Duration::from_secs(2);
/// Pause after an attempt nothing answered, or after losing the device: it may be waking.
const VISIBLE_RETRY: Duration = Duration::from_secs(1);
/// Pause after an attempt that failed for another reason. Such failures come at once, so a shorter
/// pause would flood the device or the name server.
const REFUSED_RETRY: Duration = Duration::from_secs(5);
const HIDDEN_RETRIES: [Duration; 4] = [
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(20),
    Duration::from_secs(60),
];

/// Waits before the next attempt: `visible` long while the window shows, longer each time while it
/// does not. False once the launcher is gone.
async fn retry(
    mode: &mut watch::Receiver<WatchMode>,
    failures: &mut usize,
    visible: Duration,
) -> bool {
    let mut delay = visible;
    loop {
        if !mode.borrow_and_update().is_visible() {
            delay = HIDDEN_RETRIES[*failures];
            *failures = (*failures + 1).min(HIDDEN_RETRIES.len() - 1);
        } else {
            *failures = 0;
        }
        tokio::select! {
            () = tokio::time::sleep(delay) => return true,
            change = mode.changed() => {
                if change.is_err() { return false; }
                if mode.borrow().is_visible() {
                    *failures = 0;
                    return true;
                }
            }
        }
    }
}

/// Samples at once when the window shows, then on the tick every device shares, so the readings of
/// all of them arrive together and cost one repaint.
async fn sample_while_visible(mode: &mut watch::Receiver<WatchMode>, sample: impl Fn()) {
    loop {
        let WatchMode::Visible { since } = *mode.borrow_and_update() else {
            if mode.changed().await.is_err() {
                return;
            }
            continue;
        };
        let mut ticks = interval_at(since, SAMPLE);
        // Skipping keeps a watch that opened late, or a late wake, on the shared tick.
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticks.tick() => sample(),
                change = mode.changed() => {
                    if change.is_err() { return; }
                    break;
                }
            }
        }
    }
}

pub async fn watch(
    endpoint: Arc<PresenceEndpoint>,
    identity: Arc<Identity>,
    host: KnownHost,
    mut mode: watch::Receiver<WatchMode>,
    report: impl Fn(Observation),
) {
    let mut failures = 0;
    // Runs beside the attempts, so speaking up neither ends one nor starts over with the next.
    let mut unanswered = pin!(async {
        tokio::time::sleep(ANSWER_WAIT).await;
        report(Observation::Unanswered);
        std::future::pending::<Infallible>().await
    });
    loop {
        // A silent address can still be in the handshake when the user reopens the window.
        let hidden = !mode.borrow_and_update().is_visible();
        let opened = tokio::select! {
            opened = PresenceWatch::open_on(&endpoint, &identity, &host) => opened,
            visible = mode.wait_for(WatchMode::is_visible), if hidden => {
                if visible.is_err() { return; }
                failures = 0;
                continue;
            }
            never = &mut unanswered => match never {},
        };
        let pause = match opened {
            Ok((mut watch, presence)) => {
                failures = 0;
                report(Observation::Presence(presence));
                let round_trip = watch.round_trip();
                let sampling = sample_while_visible(&mut mode, || {
                    report(Observation::RoundTrip(round_trip.get()));
                });
                // Keep a single read alive across ticks and visibility changes. Cancelling a
                // partial read would lose the stream's framing.
                let lost = async {
                    loop {
                        match watch.changed().await {
                            Ok(presence) => report(Observation::Presence(presence)),
                            Err(error) => return error,
                        }
                    }
                };
                tokio::select! {
                    error = lost => report(Observation::Failed(error)),
                    () = sampling => return,
                }
                VISIBLE_RETRY
            }
            Err(error) => {
                let pause = if error.is_unanswered() {
                    VISIBLE_RETRY
                } else {
                    REFUSED_RETRY
                };
                report(Observation::Failed(error));
                pause
            }
        };
        if !retry(&mut mode, &mut failures, pause).await {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::net::{SocketAddr, UdpSocket};

    use deskstream_net::transport::host_endpoint;
    use deskstream_proto::control::{ExtensiblePresence, Os, Streaming, encode_json_frame};
    use deskstream_proto::{MIN_PROTOCOL_VERSION, PROTOCOL_VERSION};
    use tokio::sync::mpsc;

    use super::*;

    /// A device whose address is taken but silent until it wakes, and what a watch says of it.
    struct Sleeper {
        identity: Identity,
        silent: UdpSocket,
        mode: watch::Sender<WatchMode>,
        reports: mpsc::UnboundedReceiver<(Duration, Observation)>,
    }

    impl Sleeper {
        fn watched() -> Self {
            let identity = Identity::generate().unwrap();
            let silent = UdpSocket::bind("127.0.0.1:0").unwrap();
            let host = KnownHost {
                name: "Device".into(),
                address: silent.local_addr().unwrap().to_string(),
                fingerprint: identity.fingerprint(),
            };
            let (mode, seen) = watch::channel(WatchMode::visible_from_now());
            let (report, reports) = mpsc::unbounded_channel();
            let started = Instant::now();
            let client = Arc::new(Identity::generate().unwrap());
            tokio::spawn(super::watch(
                Arc::default(),
                client,
                host,
                seen,
                move |observation| {
                    // Round trips come once a second and say nothing about the pace of attempts.
                    if !matches!(observation, Observation::RoundTrip(_)) {
                        let _ = report.send((started.elapsed(), observation));
                    }
                },
            ));
            Self {
                identity,
                silent,
                mode,
                reports,
            }
        }

        /// The next report, and the whole seconds the watch had run by then.
        async fn next(&mut self) -> (u64, Observation) {
            let (at, observation) = self.reports.recv().await.unwrap();
            ((at + Duration::from_millis(100)).as_secs(), observation)
        }

        async fn failure(&mut self) -> u64 {
            let (at, observation) = self.next().await;
            assert!(
                matches!(&observation, Observation::Failed(error) if error.is_unanswered()),
                "{observation:?}"
            );
            at
        }

        /// The device starts answering at the same address. Time runs normally from here on:
        /// paused time would jump ahead of packets on their way.
        fn wake(self) -> mpsc::UnboundedReceiver<(Duration, Observation)> {
            let address = self.silent.local_addr().unwrap();
            drop(self.silent);
            tokio::time::resume();
            tokio::spawn(answer(self.identity, address, self.mode));
            self.reports
        }
    }

    async fn answer(
        identity: Identity,
        address: SocketAddr,
        // The watch ends once the mode's sender is gone.
        _mode: watch::Sender<WatchMode>,
    ) {
        let endpoint = host_endpoint(&identity, address).unwrap();
        let connection = endpoint.accept().await.unwrap().await.unwrap();
        let (mut send, _recv) = connection.accept_bi().await.unwrap();
        let presence = ExtensiblePresence {
            protocol: PROTOCOL_VERSION,
            min_protocol: MIN_PROTOCOL_VERSION,
            max_protocol: PROTOCOL_VERSION,
            host_name: "Device".into(),
            streaming: Streaming::Nobody,
            os: Os::MacOs,
            machine: None,
            displays: Vec::new(),
            makes_displays: false,
            capabilities: Vec::new(),
        };
        send.write_all(&encode_json_frame(&presence).unwrap())
            .await
            .unwrap();
        connection.closed().await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_device_is_reported_at_once_and_tried_often_while_visible() {
        let mut device = Sleeper::watched();
        assert!(matches!(device.next().await, (2, Observation::Unanswered)));
        // Said once: later attempts only repeat that the device is away.
        for at in [4, 9, 14] {
            assert_eq!(device.failure().await, at);
        }
        device.mode.send(WatchMode::Hidden).unwrap();
        for at in [23, 37, 61, 125, 189] {
            assert_eq!(device.failure().await, at);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_answer_still_counts_after_the_device_was_reported_silent() {
        let mut device = Sleeper::watched();
        assert!(matches!(device.next().await, (2, Observation::Unanswered)));
        let mut reports = device.wake();
        // The same attempt goes on, so no failure comes between.
        let (at, observation) = reports.recv().await.unwrap();
        assert!(
            matches!(observation, Observation::Presence(_)),
            "{observation:?} after {at:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_device_that_wakes_is_noticed_by_the_next_attempt() {
        let mut device = Sleeper::watched();
        device.next().await;
        device.failure().await;
        let mut reports = device.wake();
        let (at, observation) = reports.recv().await.unwrap();
        assert!(
            matches!(observation, Observation::Presence(_)),
            "{observation:?} after {at:?}"
        );
    }

    #[tokio::test]
    async fn hidden_sampling_sleeps_until_visible_and_stops_on_close() {
        let (sender, mut mode) = watch::channel(WatchMode::Hidden);
        let (samples, mut received) = tokio::sync::mpsc::unbounded_channel();
        let sampling = sample_while_visible(&mut mode, || samples.send(()).unwrap());
        let exercise = async {
            tokio::task::yield_now().await;
            assert!(received.try_recv().is_err());
            sender.send(WatchMode::visible_from_now()).unwrap();
            assert_eq!(received.recv().await, Some(()));
            sender.send(WatchMode::Hidden).unwrap();
            assert!(
                tokio::time::timeout(SAMPLE + Duration::from_millis(50), received.recv())
                    .await
                    .is_err()
            );
            sender.send(WatchMode::visible_from_now()).unwrap();
            assert_eq!(received.recv().await, Some(()));
            drop(sender);
        };
        tokio::time::timeout(SAMPLE * 4, async { tokio::join!(sampling, exercise) })
            .await
            .unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn devices_found_at_different_times_are_sampled_together() {
        let (sender, mode) = watch::channel(WatchMode::visible_from_now());
        let shown = Instant::now();
        let (samples, mut received) = mpsc::unbounded_channel();
        for (device, found) in [0, 300, 1700].into_iter().enumerate() {
            let (mut mode, samples) = (mode.clone(), samples.clone());
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(found)).await;
                sample_while_visible(&mut mode, || {
                    let _ = samples.send((shown.elapsed().as_millis(), device));
                })
                .await;
            });
        }
        tokio::time::sleep(Duration::from_millis(3500)).await;
        drop(sender);
        let mut seen: Vec<_> = std::iter::from_fn(|| received.try_recv().ok()).collect();
        seen.sort_unstable();
        // Each device's first reading comes at once.
        assert_eq!(
            seen,
            [
                (0, 0),
                (300, 1),
                (1000, 0),
                (1000, 1),
                (1700, 2),
                (2000, 0),
                (2000, 1),
                (2000, 2),
                (3000, 0),
                (3000, 1),
                (3000, 2),
            ]
        );
    }

    #[tokio::test]
    async fn becoming_visible_interrupts_even_the_longest_retry() {
        let (sender, mut mode) = watch::channel(WatchMode::Hidden);
        let mut failures = 3;
        let reopen = async {
            tokio::task::yield_now().await;
            sender.send(WatchMode::visible_from_now()).unwrap();
        };
        let (retry, ()) = tokio::time::timeout(SAMPLE, async {
            tokio::join!(retry(&mut mode, &mut failures, REFUSED_RETRY), reopen)
        })
        .await
        .unwrap();
        assert!(retry);
        assert_eq!(failures, 0);
    }
}
