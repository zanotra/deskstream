//! Watching whether a paired host is reachable and free, without starting a session.

use std::time::Duration;

use deskstream_proto::CloseCode;
use deskstream_proto::control::{Presence, Streaming};

use crate::error::{NetError, Result};
use crate::identity::Identity;
use crate::names::{clean_displays, clean_name};
use crate::store::KnownHost;
pub use crate::transport::PresenceEndpoint;
use crate::{opening, transport};

/// How long a device has to give its first presence. Packets to a silent one go out at 0, 1 and
/// 3 seconds and would next at 7, so a new attempt reaches a device that just woke sooner. Left to
/// itself, quinn waits out the idle timeout, which is far longer to keep an open watch cheap.
const ANSWER_LIMIT: Duration = Duration::from_secs(4);

/// An open line to a paired host that reports its presence as it changes. Dropping it closes the
/// connection.
pub struct PresenceWatch {
    connection: quinn::Connection,
    reader: opening::PresenceReader,
}

/// Reads a watched host's round trip, apart from the watch so reading never waits on a reply.
#[derive(Clone)]
pub struct RoundTrip(quinn::Connection);

impl RoundTrip {
    /// The connection's smoothed round trip time, kept current by its keep-alives.
    pub fn get(&self) -> Duration {
        self.0.rtt()
    }
}

impl PresenceWatch {
    /// Connects to the host and reads its presence. Fails with
    /// [`crate::NetError::is_unanswered`] when nothing answers at the host's address.
    pub async fn open(identity: &Identity, host: &KnownHost) -> Result<(Self, Presence)> {
        Self::open_on(&PresenceEndpoint::default(), identity, host).await
    }

    pub async fn open_on(
        endpoint: &PresenceEndpoint,
        identity: &Identity,
        host: &KnownHost,
    ) -> Result<(Self, Presence)> {
        // Outside the limit: a slow name server says nothing about the device.
        let remote = transport::resolve(&host.address).await?;
        let (connection, reader, presence) = tokio::time::timeout(ANSWER_LIMIT, async {
            opening::Client::watch(endpoint, identity, remote, host.fingerprint)
                .await?
                .presence()
                .await
        })
        .await
        .unwrap_or(Err(NetError::Connection(quinn::ConnectionError::TimedOut)))?;
        Ok((Self { connection, reader }, tidy(presence)))
    }

    /// Waits for the host's presence to change. Fails once the connection ends. Not
    /// cancellation safe: a reply cut off mid-read loses the stream's framing.
    pub async fn changed(&mut self) -> Result<Presence> {
        self.reader.changed().await.map(tidy)
    }

    pub fn round_trip(&self) -> RoundTrip {
        RoundTrip(self.connection.clone())
    }
}

impl Drop for PresenceWatch {
    fn drop(&mut self) {
        opening::close(&self.connection, CloseCode::Normal);
    }
}

/// Names from the host are shown in the launcher and tray, so they get the same cleaning as
/// names at pairing.
fn tidy(mut presence: Presence) -> Presence {
    presence.host_name = clean_name(&presence.host_name);
    if let Streaming::Other(client) = &mut presence.streaming {
        *client = clean_name(client);
    }
    presence.displays = clean_displays(presence.displays);
    presence
}
