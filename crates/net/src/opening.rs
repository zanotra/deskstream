//! The first control exchange. The opening selects the reply codec, even when the
//! negotiated version is 19. After it, only presence updates keep that codec.

use std::net::SocketAddr;

use deskstream_proto::audio::HostAudio;
use deskstream_proto::control::{
    ClientHello, ClientOpening, Display, DisplayId, ExtensibleClientHello, ExtensibleHostHello,
    ExtensibleOpening, ExtensiblePairReply, ExtensiblePairStart, ExtensiblePresence,
    ExtensiblePresenceRequest, HostHello, Os, PairRefusal, PairReply, PairStart, Presence,
    StreamInfo, decode_body, decode_json_body, encode_json_body,
};
use deskstream_proto::share::Sharing;
use deskstream_proto::{
    CAPABILITY_RAW_WHEEL, CloseCode, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION, local_capabilities,
    negotiate_protocol,
};

use crate::client::SessionOptions;
use crate::error::{NetError, Result};
use crate::identity::Identity;
use crate::store::KnownHost;
use crate::tokens::Tokens;
use crate::transport::SessionEndpoint;
use crate::{framing, names, transport};

#[derive(Clone, Copy)]
enum Codec {
    Json,
    Postcard,
}

impl Codec {
    fn encode(self, opening: ExtensibleOpening) -> Result<ClientOpening> {
        Ok(match self {
            Codec::Json => ClientOpening::Extensible(encode_json_body(&opening)?),
            Codec::Postcard => match opening {
                ExtensibleOpening::Presence(_) => ClientOpening::Presence {
                    protocol: MIN_PROTOCOL_VERSION,
                },
                ExtensibleOpening::Session(hello) => {
                    ClientOpening::Session(hello.into_legacy(MIN_PROTOCOL_VERSION))
                }
                ExtensibleOpening::Pair(start) => ClientOpening::Pair(PairStart {
                    protocol: MIN_PROTOCOL_VERSION,
                    client_name: start.client_name,
                    spake: start.spake,
                }),
            },
        })
    }
}

fn negotiate(min: u32, max: u32) -> Option<u32> {
    negotiate_protocol(MIN_PROTOCOL_VERSION, PROTOCOL_VERSION, min, max)
}

fn check_version(protocol: u32, min: u32, max: u32) -> Result<()> {
    if negotiate(min, max) != Some(protocol) {
        return Err(NetError::VersionMismatch { host: Some(max) });
    }
    Ok(())
}

pub(crate) fn close(connection: &quinn::Connection, code: CloseCode) {
    connection.close(quinn::VarInt::from_u32(code as u32), b"");
}

pub(crate) struct Channel {
    pub connection: quinn::Connection,
    pub send: quinn::SendStream,
    pub recv: quinn::RecvStream,
}

/// Borrow the dial parameters until the first reply so a retry uses the same certificate pin.
pub(crate) struct Client<'a> {
    connection: quinn::Connection,
    identity: &'a Identity,
    destination: Destination<'a>,
}

enum Destination<'a> {
    Pair(&'a str),
    Session(&'a SessionEndpoint, &'a KnownHost, Option<&'a Tokens>),
    Presence(&'a transport::PresenceEndpoint, SocketAddr, &'a KnownHost),
}

impl Destination<'_> {
    async fn connect(&self, identity: &Identity) -> Result<quinn::Connection> {
        match self {
            Self::Pair(address) => transport::connect(identity, address, None).await,
            Self::Session(endpoint, host, tokens) => {
                endpoint.connect(identity, host, *tokens).await
            }
            Self::Presence(endpoint, remote, host) => {
                endpoint.connect(identity, *remote, host).await
            }
        }
    }
}

impl<'a> Client<'a> {
    pub async fn connect(
        endpoint: &'a SessionEndpoint,
        identity: &'a Identity,
        host: &'a KnownHost,
        tokens: Option<&'a Tokens>,
    ) -> Result<Self> {
        Self::dial(identity, Destination::Session(endpoint, host, tokens)).await
    }

    pub async fn watch(
        endpoint: &'a transport::PresenceEndpoint,
        identity: &'a Identity,
        remote: SocketAddr,
        host: &'a KnownHost,
    ) -> Result<Self> {
        Self::dial(identity, Destination::Presence(endpoint, remote, host)).await
    }

    async fn dial(identity: &'a Identity, destination: Destination<'a>) -> Result<Self> {
        let connection = destination.connect(identity).await?;
        Ok(Self {
            connection,
            identity,
            destination,
        })
    }

    /// Build a fresh request on each connection, including fresh pairing state.
    async fn exchange<S, R>(
        mut self,
        request: impl Fn() -> (ExtensibleOpening, S),
        decode: impl Fn(Codec, &[u8]) -> Result<R>,
    ) -> Result<(Channel, S, R)> {
        let mut codec = Codec::Json;
        loop {
            let (opening, state) = request();
            let (mut send, mut recv) = self
                .connection
                .open_bi()
                .await
                .map_err(NetError::from_connection)?;
            let missing = match &opening {
                ExtensibleOpening::Session(_) => {
                    // Input and clock pings preempt background transfers.
                    let _ = send.set_priority(transport::CONTROL_PRIORITY);
                    "host ended the session before accepting it"
                }
                ExtensibleOpening::Presence(_) => "the host closed without saying if it is free",
                ExtensibleOpening::Pair(_) => "host ended pairing",
            };
            let presence = matches!(opening, ExtensibleOpening::Presence(_));
            let message = codec.encode(opening)?;
            framing::send(&mut send, &message).await?;
            if presence {
                // The host only writes from here on. A closed stream will surface on read.
                let _ = send.finish();
            }
            let result = match framing::recv_body(&mut recv).await {
                Ok(Some(body)) => decode(codec, &body),
                // Only a drop before the first reply can mean an unknown opening variant.
                Ok(None)
                | Err(
                    NetError::Closed(CloseCode::Normal | CloseCode::ProtocolError)
                    | NetError::Read(quinn::ReadError::Reset(_))
                    | NetError::Connection(_),
                ) if matches!(codec, Codec::Json) => {
                    close(&self.connection, CloseCode::Normal);
                    self.connection = self.destination.connect(self.identity).await?;
                    codec = Codec::Postcard;
                    continue;
                }
                Ok(None) => Err(NetError::Protocol(missing)),
                // Hosts predating presence cannot read even the positional watch request.
                Err(NetError::Closed(CloseCode::Normal | CloseCode::ProtocolError)) if presence => {
                    Err(NetError::VersionMismatch { host: None })
                }
                Err(error) => Err(error),
            };
            let value = result.inspect_err(|_| close(&self.connection, CloseCode::Normal))?;
            return Ok((
                Channel {
                    connection: self.connection,
                    send,
                    recv,
                },
                state,
                value,
            ));
        }
    }

    pub async fn session(self, options: &SessionOptions) -> Result<(Channel, Accepted)> {
        let request = || {
            let mut capabilities = local_capabilities();
            if options.raw_wheel {
                capabilities.push(CAPABILITY_RAW_WHEEL.to_owned());
            }
            let opening = ExtensibleOpening::Session(ExtensibleClientHello {
                min_protocol: MIN_PROTOCOL_VERSION,
                max_protocol: PROTOCOL_VERSION,
                formats: options.formats.clone(),
                fit: options.fit,
                audio: options.audio,
                sharing: options.sharing,
                show: options.show,
                make: options.make.clone(),
                max_bitrate: options.max_bitrate,
                requests: options.requests,
                capabilities,
            });
            (opening, ())
        };
        let (channel, (), accepted) = self.exchange(request, read_session).await?;
        Ok((channel, accepted))
    }

    pub async fn presence(self) -> Result<(quinn::Connection, PresenceReader, Presence)> {
        let request = || {
            let opening = ExtensibleOpening::Presence(ExtensiblePresenceRequest {
                min_protocol: MIN_PROTOCOL_VERSION,
                max_protocol: PROTOCOL_VERSION,
                capabilities: local_capabilities(),
            });
            (opening, ())
        };
        let (channel, (), (codec, presence)) = self
            .exchange(request, |codec, body| {
                Ok((codec, read_presence(codec, body)?))
            })
            .await?;
        Ok((
            channel.connection,
            PresenceReader {
                codec,
                recv: channel.recv,
            },
            presence,
        ))
    }
}

pub(crate) async fn pair<S>(
    identity: &Identity,
    address: &str,
    client_name: &str,
    host_port: Option<u16>,
    start: impl Fn() -> (S, Vec<u8>),
) -> Result<(Channel, S, (String, Vec<u8>))> {
    let client = Client::dial(identity, Destination::Pair(address)).await?;
    let request = || {
        let (state, spake) = start();
        let opening = ExtensibleOpening::Pair(ExtensiblePairStart {
            min_protocol: MIN_PROTOCOL_VERSION,
            max_protocol: PROTOCOL_VERSION,
            client_name: client_name.to_owned(),
            host_port,
            spake,
            capabilities: local_capabilities(),
        });
        (opening, state)
    };
    client.exchange(request, read_pair).await
}

fn read_pair(codec: Codec, body: &[u8]) -> Result<(String, Vec<u8>)> {
    let (host_name, spake) = match codec {
        Codec::Json => match decode_json_body(body)? {
            ExtensiblePairReply::Spake {
                protocol,
                min_protocol,
                max_protocol,
                host_name,
                spake,
                ..
            } => {
                check_version(protocol, min_protocol, max_protocol)?;
                (host_name, spake)
            }
            ExtensiblePairReply::Refused {
                protocol,
                min_protocol,
                max_protocol,
                refusal,
            } => {
                check_version(protocol, min_protocol, max_protocol)?;
                return Err(pair_refusal(refusal, Some(max_protocol)));
            }
        },
        Codec::Postcard => match decode_body(body)? {
            PairReply::Spake { host_name, spake } => (host_name, spake),
            PairReply::Refused(refusal) => return Err(pair_refusal(refusal, None)),
        },
    };
    Ok((names::clean_name(&host_name), spake))
}

pub(crate) fn pair_refusal(refusal: PairRefusal, host: Option<u32>) -> NetError {
    match refusal {
        PairRefusal::VersionMismatch => NetError::VersionMismatch { host },
        other => NetError::PairingRefused(other),
    }
}

pub(crate) struct PresenceReader {
    codec: Codec,
    recv: quinn::RecvStream,
}

impl PresenceReader {
    pub async fn changed(&mut self) -> Result<Presence> {
        let body = framing::recv_body(&mut self.recv)
            .await?
            .ok_or(NetError::Protocol(
                "the host stopped reporting if it is free",
            ))?;
        read_presence(self.codec, &body)
    }
}

fn read_presence(codec: Codec, body: &[u8]) -> Result<Presence> {
    match codec {
        Codec::Json => {
            let ext: ExtensiblePresence = decode_json_body(body)?;
            check_version(ext.protocol, ext.min_protocol, ext.max_protocol)?;
            Ok(Presence {
                // The launcher shows an update hint based on the host's highest version.
                protocol: ext.max_protocol,
                host_name: ext.host_name,
                streaming: ext.streaming,
                os: ext.os,
                machine: ext.machine,
                displays: ext.displays,
                makes_displays: ext.makes_displays,
            })
        }
        Codec::Postcard => {
            // The version leads every presence, even ones too old to decode in full.
            let protocol: u32 = decode_body(body)?;
            check_version(protocol, protocol, protocol)?;
            Ok(decode_body(body)?)
        }
    }
}

pub(crate) struct Accepted {
    pub host_name: String,
    pub os: Os,
    pub stream: StreamInfo,
    pub audio: HostAudio,
    pub displays: Vec<Display>,
    pub makes_displays: bool,
    pub made: Vec<Option<DisplayId>>,
    pub sharing: Sharing,
    /// What the host can do beyond the protocol version. Protocol 19 says nothing of it.
    pub capabilities: Vec<String>,
}

fn read_session(codec: Codec, body: &[u8]) -> Result<Accepted> {
    let mut accepted = match codec {
        Codec::Json => match decode_json_body(body)? {
            ExtensibleHostHello::Accepted {
                protocol,
                min_protocol,
                max_protocol,
                host_name,
                os,
                stream,
                audio,
                displays,
                makes_displays,
                made,
                sharing,
                capabilities,
            } => {
                check_version(protocol, min_protocol, max_protocol)?;
                Accepted {
                    host_name,
                    os,
                    stream,
                    audio,
                    displays,
                    makes_displays,
                    made,
                    sharing,
                    capabilities,
                }
            }
            ExtensibleHostHello::Refused {
                protocol,
                min_protocol,
                max_protocol,
                reason,
            } => {
                check_version(protocol, min_protocol, max_protocol)?;
                return Err(NetError::SessionRefused(names::clean_reason(&reason)));
            }
        },
        Codec::Postcard => match decode_body(body)? {
            HostHello::Accepted {
                protocol,
                host_name,
                os,
                stream,
                audio,
                displays,
                makes_displays,
                made,
                sharing,
            } => {
                check_version(protocol, protocol, protocol)?;
                Accepted {
                    host_name,
                    os,
                    stream,
                    audio,
                    displays,
                    makes_displays,
                    made,
                    sharing,
                    capabilities: Vec::new(),
                }
            }
            HostHello::Refused { protocol, reason } => {
                check_version(protocol, protocol, protocol)?;
                return Err(NetError::SessionRefused(names::clean_reason(&reason)));
            }
        },
    };
    accepted.host_name = names::clean_name(&accepted.host_name);
    accepted.displays = names::clean_displays(accepted.displays);
    Ok(accepted)
}

pub(crate) enum Request {
    Presence,
    Session {
        hello: ClientHello,
        /// What the client can do beyond the protocol version. Protocol 19 says nothing of it.
        capabilities: Vec<String>,
    },
    Pair(Pairing),
}

pub(crate) struct Pairing {
    pub client_name: String,
    pub host_port: Option<u16>,
    pub spake: Vec<u8>,
}

/// Keeps the reply format with the stream until the opening is complete.
pub(crate) struct Reply {
    send: quinn::SendStream,
    codec: Codec,
    negotiated: Option<u32>,
    deadline: tokio::time::Instant,
}

pub(crate) async fn accept(
    connection: &quinn::Connection,
    deadline: tokio::time::Instant,
    is_paired: impl FnOnce() -> bool,
) -> Result<(Request, Reply, quinn::RecvStream)> {
    let read = async {
        let (send, mut recv) = connection
            .accept_bi()
            .await
            .map_err(NetError::from_connection)?;
        let opening = framing::expect(&mut recv, "client sent nothing").await?;
        Ok::<_, NetError>((send, recv, opening))
    };
    let (send, recv, opening) = tokio::time::timeout_at(deadline, read)
        .await
        .map_err(|_| {
            close(connection, CloseCode::ProtocolError);
            NetError::Protocol("client sent nothing in time")
        })??;
    let (request, codec, min, max) =
        decode_request(opening).inspect_err(|_| close(connection, CloseCode::ProtocolError))?;
    // No reply to a stranger, even for a version mismatch. Registration and the
    // presence watch recheck pairing under the host's lock.
    if !matches!(request, Request::Pair(_)) && !is_paired() {
        close(connection, CloseCode::NotPaired);
        return Err(NetError::Closed(CloseCode::NotPaired));
    }
    let mut reply = Reply {
        send,
        codec,
        negotiated: negotiate(min, max),
        deadline,
    };
    if reply.negotiated.is_none() {
        let sent = match request {
            Request::Pair(_) => {
                let refused = PairReply::Refused(PairRefusal::VersionMismatch);
                tokio::time::timeout_at(deadline, reply.pair(refused)).await
            }
            Request::Session { .. } => {
                let reason = format!(
                    "the host speaks protocol {MIN_PROTOCOL_VERSION}..={PROTOCOL_VERSION} and the client {min}..={max}"
                );
                tokio::time::timeout_at(deadline, reply.refusal(reason)).await
            }
            // The first presence snapshot carries the version even on mismatch.
            Request::Presence => return Ok((request, reply, recv)),
        };
        // Close with the mismatch code even if the peer never gave us send credit.
        if let Ok(result) = sent {
            result?;
        }
        return Err(reply.mismatch(connection).await);
    }
    Ok((request, reply, recv))
}

fn decode_request(opening: ClientOpening) -> Result<(Request, Codec, u32, u32)> {
    Ok(match opening {
        ClientOpening::Presence { protocol } => {
            (Request::Presence, Codec::Postcard, protocol, protocol)
        }
        ClientOpening::Session(hello) => {
            let protocol = hello.protocol;
            let request = Request::Session {
                hello,
                capabilities: Vec::new(),
            };
            (request, Codec::Postcard, protocol, protocol)
        }
        ClientOpening::Pair(start) => (
            Request::Pair(Pairing {
                client_name: start.client_name,
                host_port: None,
                spake: start.spake,
            }),
            Codec::Postcard,
            start.protocol,
            start.protocol,
        ),
        ClientOpening::Extensible(bytes) => match decode_json_body(&bytes)? {
            ExtensibleOpening::Presence(req) => (
                Request::Presence,
                Codec::Json,
                req.min_protocol,
                req.max_protocol,
            ),
            ExtensibleOpening::Session(mut hello) => {
                let (min, max) = (hello.min_protocol, hello.max_protocol);
                let capabilities = std::mem::take(&mut hello.capabilities);
                let request = Request::Session {
                    hello: hello.into_legacy(max),
                    capabilities,
                };
                (request, Codec::Json, min, max)
            }
            ExtensibleOpening::Pair(start) => (
                Request::Pair(Pairing {
                    client_name: start.client_name,
                    host_port: start.host_port,
                    spake: start.spake,
                }),
                Codec::Json,
                start.min_protocol,
                start.max_protocol,
            ),
        },
    })
}

impl Reply {
    fn protocol(&self) -> u32 {
        self.negotiated.unwrap_or(match self.codec {
            Codec::Json => 0,
            Codec::Postcard => PROTOCOL_VERSION,
        })
    }

    pub fn stream(&mut self) -> &mut quinn::SendStream {
        &mut self.send
    }

    async fn mismatch(&mut self, connection: &quinn::Connection) -> NetError {
        // QUIC close can overtake a queued reply. Give it until the original opening
        // deadline to arrive, then close even if the peer stopped reading.
        if self.send.finish().is_ok() {
            let _ = tokio::time::timeout_at(self.deadline, self.send.stopped()).await;
        }
        close(connection, CloseCode::VersionMismatch);
        NetError::Closed(CloseCode::VersionMismatch)
    }

    pub async fn presence(
        &mut self,
        connection: &quinn::Connection,
        snapshot: impl FnOnce(u32) -> Presence,
    ) -> Result<()> {
        let presence = snapshot(self.protocol());
        match self.codec {
            Codec::Postcard => framing::send(&mut self.send, &presence).await?,
            Codec::Json => {
                framing::send_json(
                    &mut self.send,
                    &ExtensiblePresence {
                        protocol: presence.protocol,
                        min_protocol: MIN_PROTOCOL_VERSION,
                        max_protocol: PROTOCOL_VERSION,
                        host_name: presence.host_name,
                        streaming: presence.streaming,
                        os: presence.os,
                        machine: presence.machine,
                        displays: presence.displays,
                        makes_displays: presence.makes_displays,
                        capabilities: local_capabilities(),
                    },
                )
                .await?
            }
        }
        if self.negotiated.is_none() {
            return Err(self.mismatch(connection).await);
        }
        Ok(())
    }

    pub async fn pair(&mut self, reply: PairReply) -> Result<()> {
        let protocol = self.protocol();
        let message = match (self.codec, reply) {
            (Codec::Postcard, reply) => return framing::send(&mut self.send, &reply).await,
            (Codec::Json, PairReply::Refused(refusal)) => ExtensiblePairReply::Refused {
                protocol,
                min_protocol: MIN_PROTOCOL_VERSION,
                max_protocol: PROTOCOL_VERSION,
                refusal,
            },
            (Codec::Json, PairReply::Spake { host_name, spake }) => ExtensiblePairReply::Spake {
                protocol,
                min_protocol: MIN_PROTOCOL_VERSION,
                max_protocol: PROTOCOL_VERSION,
                host_name,
                spake,
                capabilities: local_capabilities(),
            },
        };
        framing::send_json(&mut self.send, &message).await
    }

    pub async fn refusal(&mut self, reason: String) -> Result<()> {
        let protocol = self.protocol();
        match self.codec {
            Codec::Json => {
                framing::send_json(
                    &mut self.send,
                    &ExtensibleHostHello::Refused {
                        protocol,
                        min_protocol: MIN_PROTOCOL_VERSION,
                        max_protocol: PROTOCOL_VERSION,
                        reason,
                    },
                )
                .await
            }
            Codec::Postcard => {
                framing::send(&mut self.send, &HostHello::Refused { protocol, reason }).await
            }
        }
    }

    pub async fn accept_session(mut self, accepted: Accepted) -> Result<quinn::SendStream> {
        // Control replies preempt queued video frames.
        let _ = self.send.set_priority(transport::CONTROL_PRIORITY);
        let protocol = self.protocol();
        let Accepted {
            host_name,
            os,
            stream,
            audio,
            sharing,
            displays,
            makes_displays,
            made,
            capabilities,
        } = accepted;
        match self.codec {
            Codec::Json => {
                framing::send_json(
                    &mut self.send,
                    &ExtensibleHostHello::Accepted {
                        protocol,
                        min_protocol: MIN_PROTOCOL_VERSION,
                        max_protocol: PROTOCOL_VERSION,
                        host_name,
                        os,
                        stream,
                        audio,
                        sharing,
                        displays,
                        makes_displays,
                        made,
                        capabilities,
                    },
                )
                .await?
            }
            Codec::Postcard => {
                framing::send(
                    &mut self.send,
                    &HostHello::Accepted {
                        protocol,
                        host_name,
                        os,
                        stream,
                        audio,
                        sharing,
                        displays,
                        makes_displays,
                        made,
                    },
                )
                .await?
            }
        }
        Ok(self.send)
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use deskstream_proto::control::{Os, Streaming, encode_frame};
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
            read_presence(Codec::Postcard, &older[4..]),
            Err(NetError::VersionMismatch { host: Some(3) })
        ));

        let compatible_v19 = Presence {
            protocol: MIN_PROTOCOL_VERSION,
            host_name: "Mac Studio".into(),
            streaming: Streaming::Nobody,
            os: Os::MacOs,
            machine: None,
            displays: Vec::new(),
            makes_displays: false,
        };
        let read = read_presence(
            Codec::Postcard,
            &encode_frame(&compatible_v19).unwrap()[4..],
        )
        .unwrap();
        assert_eq!(read.protocol, MIN_PROTOCOL_VERSION);
        assert_eq!(read.host_name, compatible_v19.host_name);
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
        let read = read_presence(Codec::Json, future_compatible).unwrap();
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
            read_presence(Codec::Json, future_breaking),
            Err(NetError::VersionMismatch { host: Some(30) })
        ));
    }
}
