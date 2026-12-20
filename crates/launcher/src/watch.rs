//! Keeping an eye on one paired device for as long as the launcher runs.

use std::sync::Arc;
use std::time::Duration;

use deskstream_net::identity::Identity;
use deskstream_net::presence::{PresenceEndpoint, PresenceWatch};
use deskstream_net::store::KnownHost;
use tokio::sync::watch;

use crate::rows::Observation;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WatchMode {
    Visible,
    Hidden,
}

const SAMPLE: Duration = Duration::from_secs(1);
const HIDDEN_RETRIES: [u64; 4] = [5, 10, 20, 60];

async fn retry(mode: &mut watch::Receiver<WatchMode>, failures: &mut usize, lost: bool) -> bool {
    let mut delay = if lost { 1 } else { 5 };
    loop {
        if *mode.borrow_and_update() == WatchMode::Hidden {
            delay = HIDDEN_RETRIES[*failures];
            *failures = (*failures + 1).min(HIDDEN_RETRIES.len() - 1);
        } else {
            *failures = 0;
        }
        tokio::select! {
            () = tokio::time::sleep(Duration::from_secs(delay)) => return true,
            change = mode.changed() => {
                if change.is_err() { return false; }
                if *mode.borrow() == WatchMode::Visible {
                    *failures = 0;
                    return true;
                }
            }
        }
    }
}

async fn sample_while_visible(mode: &mut watch::Receiver<WatchMode>, sample: impl Fn()) {
    loop {
        if mode.wait_for(|m| *m == WatchMode::Visible).await.is_err() {
            return;
        }
        sample();
        tokio::select! {
            () = tokio::time::sleep(SAMPLE) => (),
            change = mode.changed() => if change.is_err() { return; },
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
    loop {
        // A silent address can still be in the handshake when the user reopens the window.
        let hidden = *mode.borrow_and_update() == WatchMode::Hidden;
        let opened = tokio::select! {
            opened = PresenceWatch::open_on(&endpoint, &identity, &host) => opened,
            visible = mode.wait_for(|m| *m == WatchMode::Visible), if hidden => {
                if visible.is_err() { return; }
                failures = 0;
                continue;
            }
        };
        let lost = match opened {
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
                true
            }
            Err(error) => {
                report(Observation::Failed(error));
                false
            }
        };
        if !retry(&mut mode, &mut failures, lost).await {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hidden_sampling_sleeps_until_visible_and_stops_on_close() {
        let (sender, mut mode) = watch::channel(WatchMode::Hidden);
        let (samples, mut received) = tokio::sync::mpsc::unbounded_channel();
        let sampling = sample_while_visible(&mut mode, || samples.send(()).unwrap());
        let exercise = async {
            tokio::task::yield_now().await;
            assert!(received.try_recv().is_err());
            sender.send(WatchMode::Visible).unwrap();
            assert_eq!(received.recv().await, Some(()));
            sender.send(WatchMode::Hidden).unwrap();
            assert!(
                tokio::time::timeout(SAMPLE + Duration::from_millis(50), received.recv())
                    .await
                    .is_err()
            );
            sender.send(WatchMode::Visible).unwrap();
            assert_eq!(received.recv().await, Some(()));
            drop(sender);
        };
        tokio::time::timeout(SAMPLE * 4, async { tokio::join!(sampling, exercise) })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn becoming_visible_interrupts_even_the_longest_retry() {
        let (sender, mut mode) = watch::channel(WatchMode::Hidden);
        let mut failures = 3;
        let reopen = async {
            tokio::task::yield_now().await;
            sender.send(WatchMode::Visible).unwrap();
        };
        let (retry, ()) = tokio::time::timeout(SAMPLE, async {
            tokio::join!(retry(&mut mode, &mut failures, false), reopen)
        })
        .await
        .unwrap();
        assert!(retry);
        assert_eq!(failures, 0);
    }
}
