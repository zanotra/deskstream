//! Keeping an eye on one paired device for as long as the launcher runs.

use std::convert::Infallible;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use deskstream_net::NetError;
use deskstream_net::identity::Identity;
use deskstream_net::presence::{PresenceEndpoint, PresenceWatch};
use deskstream_net::store::KnownHost;
use deskstream_proto::control::Presence;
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

/// How long a device has to answer at its own address before it is tried where it was last seen
/// too. Far longer than a round trip, so an address that works is kept.
const HEAD_START: Duration = Duration::from_secs(1);

/// What a watch follows while it runs.
pub struct Signals {
    pub mode: watch::Receiver<WatchMode>,
    /// Changes when this computer's addresses do.
    pub network: watch::Receiver<()>,
    /// Where else the device was last seen.
    pub elsewhere: watch::Receiver<Option<String>>,
}

/// Waits until the device may be reached another way than it was: this computer's network changed,
/// or the device was seen at another address. False once the launcher is gone.
async fn rerouted(
    network: &mut watch::Receiver<()>,
    elsewhere: &mut watch::Receiver<Option<String>>,
) -> bool {
    loop {
        tokio::select! {
            change = network.changed() => return change.is_ok(),
            change = elsewhere.changed() => {
                if change.is_err() { return false; }
                if elsewhere.borrow_and_update().is_some() { return true; }
            }
        }
    }
}

/// A watch that opened, and the address it opened at when that is not the device's own.
struct Opened {
    watch: PresenceWatch,
    presence: Presence,
    moved_to: Option<String>,
}

/// Opens a watch at the device's own address or, once that has had its chance, where it was last
/// seen. Only a device that presents the pinned certificate opens either.
async fn open(
    endpoint: &PresenceEndpoint,
    identity: &Identity,
    host: &KnownHost,
    elsewhere: Option<String>,
) -> Result<Opened, NetError> {
    let mut here = pin!(async {
        let (watch, presence) = PresenceWatch::open_on(endpoint, identity, host).await?;
        Ok(Opened {
            watch,
            presence,
            moved_to: None,
        })
    });
    let Some(address) = elsewhere.filter(|address| *address != host.address) else {
        return here.await;
    };
    let mut there = pin!(async {
        tokio::time::sleep(HEAD_START).await;
        let host = KnownHost {
            address: address.clone(),
            ..host.clone()
        };
        let (watch, presence) = PresenceWatch::open_on(endpoint, identity, &host).await?;
        Ok::<_, NetError>(Opened {
            watch,
            presence,
            moved_to: Some(address),
        })
    });
    // When neither opens, what became of the device's own address is the news.
    tokio::select! {
        biased;
        opened = &mut here => match opened {
            Err(error) if !error.is_from_device() => there.await.map_err(|_| error),
            opened => opened,
        },
        opened = &mut there => match opened {
            Ok(opened) => Ok(opened),
            Err(_) => here.await,
        },
    }
}

/// Waits before the next attempt: `visible` long while the window shows, longer each time while it
/// does not, and no longer once the device may be reached another way. False once the launcher is
/// gone.
async fn retry(signals: &mut Signals, failures: &mut usize, visible: Duration) -> bool {
    let Signals {
        mode,
        network,
        elsewhere,
    } = signals;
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
            alive = rerouted(network, elsewhere) => return alive,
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
/// all of them arrive together and can share a repaint.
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
    mut host: KnownHost,
    mut signals: Signals,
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
        let Signals {
            mode,
            network,
            elsewhere,
        } = &mut signals;
        network.mark_unchanged();
        let seen_at = elsewhere.borrow_and_update().clone();
        // A silent address can still be in the handshake when the user reopens the window.
        let hidden = !mode.borrow_and_update().is_visible();
        let opened = tokio::select! {
            opened = open(&endpoint, &identity, &host, seen_at) => opened,
            visible = mode.wait_for(WatchMode::is_visible), if hidden => {
                if visible.is_err() { return; }
                failures = 0;
                continue;
            }
            alive = rerouted(network, elsewhere) => {
                if !alive { return; }
                continue;
            }
            never = &mut unanswered => match never {},
        };
        let pause = match opened {
            Ok(Opened {
                mut watch,
                presence,
                moved_to,
            }) => {
                failures = 0;
                if let Some(address) = moved_to {
                    host.address.clone_from(&address);
                    report(Observation::Moved(address));
                }
                report(Observation::Presence(presence));
                let round_trip = watch.round_trip();
                let sampling = sample_while_visible(mode, || {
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
                    // Said nothing of yet: the next attempt tells whether it still answers, long
                    // before this connection would notice.
                    alive = rerouted(network, elsewhere) => {
                        if !alive { return; }
                        continue;
                    }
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
        if !retry(&mut signals, &mut failures, pause).await {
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
        steer: Steer,
        reports: mpsc::UnboundedReceiver<(Duration, Observation)>,
    }

    /// The other ends of a watch's signals. The watch ends once these are gone.
    struct Steer {
        mode: watch::Sender<WatchMode>,
        network: watch::Sender<()>,
        elsewhere: watch::Sender<Option<String>>,
    }

    fn steered(mode: WatchMode) -> (Steer, Signals) {
        let (mode, seen) = watch::channel(mode);
        let (network, changed) = watch::channel(());
        let (elsewhere, seen_at) = watch::channel(None);
        (
            Steer {
                mode,
                network,
                elsewhere,
            },
            Signals {
                mode: seen,
                network: changed,
                elsewhere: seen_at,
            },
        )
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
            let (steer, signals) = steered(WatchMode::visible_from_now());
            let (report, reports) = mpsc::unbounded_channel();
            let started = Instant::now();
            let client = Arc::new(Identity::generate().unwrap());
            tokio::spawn(super::watch(
                Arc::default(),
                client,
                host,
                signals,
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
                steer,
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
            tokio::spawn(async move {
                let _steer = self.steer;
                answer(&self.identity, address).await;
            });
            self.reports
        }
    }

    async fn answer(identity: &Identity, address: SocketAddr) {
        let endpoint = host_endpoint(identity, address).unwrap();
        greet(&endpoint).await.0.closed().await;
    }

    /// Answers one watch, which lasts as long as what this returns.
    async fn greet(endpoint: &quinn::Endpoint) -> (quinn::Connection, quinn::SendStream) {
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
        (connection, send)
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_device_is_reported_at_once_and_tried_often_while_visible() {
        let mut device = Sleeper::watched();
        assert!(matches!(device.next().await, (2, Observation::Unanswered)));
        // Said once: later attempts only repeat that the device is away.
        for at in [4, 9, 14] {
            assert_eq!(device.failure().await, at);
        }
        device.steer.mode.send(WatchMode::Hidden).unwrap();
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

    /// The next report, which on paused time would come before packets on their way.
    async fn soon(reports: &mut mpsc::UnboundedReceiver<(Duration, Observation)>) -> Observation {
        tokio::time::timeout(Duration::from_secs(10), reports.recv())
            .await
            .expect("a report in time")
            .unwrap()
            .1
    }

    async fn answered(reports: &mut mpsc::UnboundedReceiver<(Duration, Observation)>) {
        let observation = soon(reports).await;
        assert!(
            matches!(observation, Observation::Presence(_)),
            "{observation:?}"
        );
    }

    #[tokio::test]
    async fn a_device_that_moved_is_followed_to_where_it_was_seen() {
        let mut device = Sleeper::watched();
        // Once at its new address, the watch stays there when the network changes again.
        let endpoint =
            host_endpoint(&device.identity, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let address = endpoint.local_addr().unwrap().to_string();
        device.steer.elsewhere.send(Some(address.clone())).unwrap();
        let _first = greet(&endpoint).await;
        assert!(matches!(soon(&mut device.reports).await, Observation::Moved(to) if to == address));
        answered(&mut device.reports).await;
        device.steer.network.send(()).unwrap();
        let _second = greet(&endpoint).await;
        answered(&mut device.reports).await;
    }

    #[tokio::test]
    async fn another_device_at_the_new_address_is_not_followed() {
        let mut device = Sleeper::watched();
        let stranger = Identity::generate().unwrap();
        let endpoint = host_endpoint(&stranger, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let address = endpoint.local_addr().unwrap().to_string();
        device.steer.elsewhere.send(Some(address)).unwrap();
        let refused = endpoint.accept().await.unwrap().await;
        assert!(refused.is_err(), "the pinned certificate is not its own");
        assert!(matches!(
            soon(&mut device.reports).await,
            Observation::Unanswered
        ));
        assert!(matches!(
            soon(&mut device.reports).await,
            Observation::Failed(error) if error.is_unanswered()
        ));
    }

    #[tokio::test]
    async fn a_device_answering_at_its_own_address_is_not_looked_for_elsewhere() {
        let Sleeper {
            identity,
            silent,
            steer,
            mut reports,
        } = Sleeper::watched();
        let address = silent.local_addr().unwrap();
        drop(silent);
        let home = host_endpoint(&identity, address).unwrap();
        let away = host_endpoint(&identity, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let first = greet(&home).await;
        answered(&mut reports).await;
        steer
            .elsewhere
            .send(Some(away.local_addr().unwrap().to_string()))
            .unwrap();
        // It looks again, at home.
        let _second = greet(&home).await;
        answered(&mut reports).await;
        first.0.closed().await;
        assert!(
            tokio::time::timeout(HEAD_START * 2, away.accept())
                .await
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_changed_network_interrupts_even_the_longest_retry() {
        let (steer, mut signals) = steered(WatchMode::Hidden);
        let mut failures = 3;
        let change = async {
            tokio::task::yield_now().await;
            steer.network.send(()).unwrap();
        };
        let started = Instant::now();
        let (retry, ()) = tokio::join!(retry(&mut signals, &mut failures, REFUSED_RETRY), change);
        assert!(retry);
        assert_eq!(started.elapsed(), Duration::ZERO);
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
        for (device, found) in [300, 1700].into_iter().enumerate() {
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
                (300, 0),
                (1000, 0),
                (1700, 1),
                (2000, 0),
                (2000, 1),
                (3000, 0),
                (3000, 1),
            ]
        );
    }

    #[tokio::test]
    async fn becoming_visible_interrupts_even_the_longest_retry() {
        let (steer, mut signals) = steered(WatchMode::Hidden);
        let mut failures = 3;
        let reopen = async {
            tokio::task::yield_now().await;
            steer.mode.send(WatchMode::visible_from_now()).unwrap();
        };
        let (retry, ()) = tokio::time::timeout(SAMPLE, async {
            tokio::join!(retry(&mut signals, &mut failures, REFUSED_RETRY), reopen)
        })
        .await
        .unwrap();
        assert!(retry);
        assert_eq!(failures, 0);
    }
}
