//! Watching whether a paired host is reachable and free, without starting a session.

use std::time::Duration;

use deskstream_proto::control::{
    ClientOpening, ExtensibleOpening, ExtensiblePresence, ExtensiblePresenceRequest, Presence,
    Streaming, decode_body, decode_json_body, encode_json_body,
};
use deskstream_proto::{
    CloseCode, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION, local_capabilities, negotiate_protocol,
};

use crate::error::{NetError, Result};
use crate::framing;
use crate::identity::Identity;
use crate::names::{clean_displays, clean_name};
use crate::store::KnownHost;
use crate::transport;

/// An open line to a paired host that reports its presence as it changes. Dropping it closes the
/// connection.
pub struct PresenceWatch {
    connection: quinn::Connection,
    recv: quinn::RecvStream,
    extensible: bool,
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
    /// Connects to `host` and reads its presence. Negotiates via the extensible JSON opening
    /// first, falling back to legacy protocol 19 if an older host rejects the extensible variant.
    /// Fails with [`NetError::is_unanswered`] when nothing answers at the host's address.
    pub async fn open(identity: &Identity, host: &KnownHost) -> Result<(Self, Presence)> {
        match Self::open_extensible(identity, host).await {
            Ok(Some(opened)) => Ok(opened),
            Ok(None) => Self::open_legacy(identity, host).await,
            Err(error) => Err(error),
        }
    }

    /// Returns `Ok(None)` when a legacy host closed before replying to [`ClientOpening::Extensible`].
    async fn open_extensible(
        identity: &Identity,
        host: &KnownHost,
    ) -> Result<Option<(Self, Presence)>> {
        let connection =
            transport::connect(identity, &host.address, Some(host.fingerprint)).await?;
        let (mut send, mut recv) = connection
            .open_bi()
            .await
            .map_err(NetError::from_connection)?;
        let payload = encode_json_body(&ExtensibleOpening::Presence(ExtensiblePresenceRequest {
            min_protocol: MIN_PROTOCOL_VERSION,
            max_protocol: PROTOCOL_VERSION,
            capabilities: local_capabilities(),
        }))?;
        framing::send(&mut send, &ClientOpening::Extensible(payload)).await?;
        // The host only writes from here on; it watches the connection, not this stream.
        let _ = send.finish();
        let body = match framing::recv_body(&mut recv).await {
            Ok(Some(body)) => body,
            Ok(None) => {
                close(&connection);
                return Ok(None);
            }
            Err(error) if framing::should_fallback_to_legacy(&error) => {
                close(&connection);
                return Ok(None);
            }
            Err(error) => {
                close(&connection);
                return Err(error);
            }
        };
        let presence = match read_extensible(&body) {
            Ok(presence) => presence,
            Err(error) => {
                close(&connection);
                return Err(error);
            }
        };
        let watch = Self {
            connection,
            recv,
            extensible: true,
        };
        Ok(Some((watch, presence)))
    }

    async fn open_legacy(identity: &Identity, host: &KnownHost) -> Result<(Self, Presence)> {
        let connection =
            transport::connect(identity, &host.address, Some(host.fingerprint)).await?;
        let (mut send, mut recv) = connection
            .open_bi()
            .await
            .map_err(NetError::from_connection)?;
        let opening = ClientOpening::Presence {
            protocol: MIN_PROTOCOL_VERSION,
        };
        framing::send(&mut send, &opening).await?;
        let _ = send.finish();
        let body = match framing::recv_body(&mut recv).await {
            Ok(Some(body)) => body,
            Ok(None) => {
                return Err(NetError::Protocol(
                    "the host closed without saying if it is free",
                ));
            }
            // A host from before presence existed cannot read the request and closes.
            Err(NetError::Closed(CloseCode::Normal | CloseCode::ProtocolError)) => {
                return Err(NetError::VersionMismatch { host: None });
            }
            Err(error) => return Err(error),
        };
        let presence = match read_first(&body) {
            Ok(presence) => presence,
            Err(error) => {
                close(&connection);
                return Err(error);
            }
        };
        let watch = Self {
            connection,
            recv,
            extensible: false,
        };
        Ok((watch, presence))
    }

    /// Waits for the host's presence to change. Fails once the connection ends. Not
    /// cancellation safe: a reply cut off mid-read loses the stream's framing.
    pub async fn changed(&mut self) -> Result<Presence> {
        if self.extensible {
            let ext: ExtensiblePresence =
                framing::expect_json(&mut self.recv, "the host stopped reporting if it is free")
                    .await?;
            Ok(from_extensible(ext))
        } else {
            framing::expect(&mut self.recv, "the host stopped reporting if it is free")
                .await
                .map(tidy)
        }
    }

    pub fn round_trip(&self) -> RoundTrip {
        RoundTrip(self.connection.clone())
    }
}

impl Drop for PresenceWatch {
    fn drop(&mut self) {
        close(&self.connection);
    }
}

fn read_extensible(body: &[u8]) -> Result<Presence> {
    let ext: ExtensiblePresence = decode_json_body(body)?;
    if ext.protocol == 0
        || negotiate_protocol(
            MIN_PROTOCOL_VERSION,
            PROTOCOL_VERSION,
            ext.min_protocol,
            ext.max_protocol,
        )
        .is_none()
    {
        return Err(NetError::VersionMismatch {
            host: Some(ext.max_protocol),
        });
    }
    Ok(from_extensible(ext))
}

fn from_extensible(ext: ExtensiblePresence) -> Presence {
    tidy(Presence {
        // Carry the host's highest supported version so the launcher can show a non-blocking
        // update hint when versions differ while keeping Connect enabled.
        protocol: ext.max_protocol,
        host_name: ext.host_name,
        streaming: ext.streaming,
        os: ext.os,
        machine: ext.machine,
        displays: ext.displays,
        makes_displays: ext.makes_displays,
    })
}

/// Reads the host's first legacy presence, checking its version before the rest, whose shape may
/// differ on an older version.
fn read_first(body: &[u8]) -> Result<Presence> {
    // The version leads every presence, and decoding ignores whatever follows it.
    let protocol: u32 = decode_body(body)?;
    if negotiate_protocol(MIN_PROTOCOL_VERSION, PROTOCOL_VERSION, protocol, protocol).is_none() {
        return Err(NetError::VersionMismatch {
            host: Some(protocol),
        });
    }
    Ok(tidy(decode_body(body)?))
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

fn close(connection: &quinn::Connection) {
    connection.close(quinn::VarInt::from_u32(CloseCode::Normal as u32), b"");
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use deskstream_proto::control::{Os, encode_frame};
    use serde::Serialize;

    use super::*;

    /// The presence protocol 3 sent, before it said what kind of Mac the host is.
    #[derive(Serialize)]
    struct PresenceV3 {
        protocol: u32,
        host_name: String,
        streaming: Streaming,
    }

    #[test]
    fn a_host_on_another_version_is_named_by_version_whatever_its_presence_holds() {
        let older = encode_frame(&PresenceV3 {
            protocol: 3,
            host_name: "Mac Studio".into(),
            streaming: Streaming::Nobody,
        })
        .unwrap();
        // Past the length prefix.
        assert!(matches!(
            read_first(&older[4..]),
            Err(NetError::VersionMismatch { host: Some(3) })
        ));

        let compatible_v19 = Presence {
            protocol: MIN_PROTOCOL_VERSION,
            host_name: "Mac\u{7}Studio".into(),
            streaming: Streaming::Nobody,
            os: Os::MacOs,
            machine: None,
            displays: Vec::new(),
            makes_displays: false,
        };
        let read = read_first(&encode_frame(&compatible_v19).unwrap()[4..]).unwrap();
        assert_eq!(read.protocol, MIN_PROTOCOL_VERSION);
        assert_eq!(read.host_name, clean_name(&compatible_v19.host_name));
    }

    #[test]
    fn extensible_presence_ignores_unknown_future_fields_and_reports_breaking_versions() {
        let future_compatible = br#"{
            "protocol": 20,
            "min_protocol": 20,
            "max_protocol": 25,
            "host_name": "Studio Mac",
            "streaming": "Nobody",
            "os": "MacOs",
            "hdr_capable": true,
            "future_nested": { "version": 99 }
        }"#;
        let read = read_extensible(future_compatible).unwrap();
        assert_eq!(read.protocol, 25);
        assert_eq!(read.host_name, "Studio Mac");

        let future_breaking = br#"{
            "protocol": 0,
            "min_protocol": 30,
            "max_protocol": 30,
            "host_name": "Studio Mac",
            "streaming": "Nobody",
            "os": "MacOs"
        }"#;
        assert!(matches!(
            read_extensible(future_breaking),
            Err(NetError::VersionMismatch { host: Some(30) })
        ));
    }
}
