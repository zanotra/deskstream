//! Keeping an eye on one paired device for as long as the launcher runs.

use std::sync::Arc;
use std::time::Duration;

use deskstream_net::identity::Identity;
use deskstream_net::presence::PresenceWatch;
use deskstream_net::store::KnownHost;

use crate::rows::Observation;

/// How often the card's round trip and graph move.
const SAMPLE: Duration = Duration::from_secs(1);
/// Waits before trying again: soon after losing a device that was answering, so a hiccup passes
/// quickly, and longer when it was not, so a sleeping device costs little.
const AFTER_LOSS: Duration = Duration::from_secs(1);
const AFTER_SILENCE: Duration = Duration::from_secs(5);

/// Watches `host` until the task is aborted, reporting everything it sees.
pub async fn watch(identity: Arc<Identity>, host: KnownHost, report: impl Fn(Observation)) {
    loop {
        let pause = match PresenceWatch::open(&identity, &host).await {
            Ok((mut watch, presence)) => {
                report(Observation::Presence(presence));
                let round_trip = watch.round_trip();
                let sampling = async {
                    let mut sample = tokio::time::interval(SAMPLE);
                    loop {
                        sample.tick().await;
                        report(Observation::RoundTrip(round_trip.get()));
                    }
                };
                // `changed` is not cancellation safe, so it runs on while samples are taken
                // instead of being raced against each tick.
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
                    () = sampling => {}
                }
                AFTER_LOSS
            }
            Err(error) => {
                report(Observation::Failed(error));
                AFTER_SILENCE
            }
        };
        tokio::time::sleep(pause).await;
    }
}
