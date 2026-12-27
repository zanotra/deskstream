//! PIN pairing. The host shows a short PIN; both sides run SPAKE2 with it, then each proves it
//! derived the same key by a MAC over the TLS session's exported keying material. The export
//! binds the proof to this TLS session, and so to both certificates, so a machine relaying
//! between two TLS sessions cannot complete it without the PIN, and a wrong guess costs one
//! online attempt.

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use deskstream_proto::CloseCode;
use deskstream_proto::control::{PairConfirm, PairRefusal, PairReply, PairResult};
use hmac::{Hmac, KeyInit, Mac};
use sha2::Sha256;
use spake2::{Ed25519Group, Identity as SpakeIdentity, Password, Spake2};

use crate::error::{NetError, Result};
use crate::framing;
use crate::identity::{Fingerprint, Identity};
use crate::opening;
use crate::pin::Pin;
use crate::store::KnownHost;
use crate::tls::peer_fingerprint;

const EXPORT_LABEL: &[u8] = b"EXPORTER-deskstream-pairing";
const CLIENT_ROLE: &[u8] = b"deskstream client";
const HOST_ROLE: &[u8] = b"deskstream host";

/// How long a PIN stays valid after the host opens pairing.
pub const PAIRING_WINDOW: Duration = Duration::from_secs(120);
/// Wrong PINs that close the window, so an attacker gets this many guesses in a million.
pub const MAX_PIN_FAILURES: u32 = 3;

fn spake_start(pin: &Pin, host: bool) -> (Spake2<Ed25519Group>, Vec<u8>) {
    let password = Password::new(pin.digits());
    let (a, b) = (
        SpakeIdentity::new(CLIENT_ROLE),
        SpakeIdentity::new(HOST_ROLE),
    );
    if host {
        Spake2::start_b(&password, &a, &b)
    } else {
        Spake2::start_a(&password, &a, &b)
    }
}

fn exported(connection: &quinn::Connection) -> Result<[u8; 32]> {
    let mut out = [0u8; 32];
    connection
        .export_keying_material(&mut out, EXPORT_LABEL, b"")
        .map_err(|_| NetError::Protocol("TLS session cannot export keying material"))?;
    Ok(out)
}

fn confirmation(key: &[u8], role: &[u8], exported: &[u8; 32]) -> [u8; 32] {
    // HMAC takes keys of any length.
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC accepts any key");
    mac.update(role);
    mac.update(exported);
    mac.finalize().into_bytes().into()
}

fn verify(key: &[u8], role: &[u8], exported: &[u8; 32], claimed: &[u8; 32]) -> bool {
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC accepts any key");
    mac.update(role);
    mac.update(exported);
    // Constant time, so timing reveals nothing about how close a guess was.
    mac.verify_slice(claimed).is_ok()
}

/// Pairs with the host at `address` using the PIN it shows. `host_port` is the UDP port where
/// this device listens when hosting (`None` for tools that do not host), allowing the host to
/// record this device for mutual two-way pairing. Falls back to legacy protocol 19 if an older
/// host does not understand the extensible opening. On success the host has recorded this client,
/// and the returned entry is what the client keeps to reconnect.
pub async fn pair(
    identity: &Identity,
    address: &str,
    client_name: &str,
    host_port: Option<u16>,
    pin: &Pin,
) -> Result<KnownHost> {
    let (mut channel, spake, (host_name, inbound)) =
        opening::pair(identity, address, client_name, host_port, || {
            spake_start(pin, false)
        })
        .await?;
    let result = async {
        let fingerprint = peer_fingerprint(&channel.connection)
            .ok_or(NetError::Protocol("host presented no certificate"))?;
        let key = spake
            .finish(&inbound)
            .map_err(|_| NetError::Protocol("malformed SPAKE2 message"))?;
        let exported = exported(&channel.connection)?;
        framing::send(
            &mut channel.send,
            &PairConfirm {
                mac: confirmation(&key, CLIENT_ROLE, &exported),
            },
        )
        .await?;
        match framing::expect(&mut channel.recv, "host ended pairing").await? {
            PairResult::Confirmed { mac } if verify(&key, HOST_ROLE, &exported, &mac) => {
                Ok(KnownHost {
                    name: host_name,
                    address: address.to_owned(),
                    fingerprint,
                })
            }
            PairResult::Confirmed { .. } => Err(NetError::HostNotAuthenticated),
            PairResult::Refused(refusal) => Err(opening::pair_refusal(refusal, None)),
        }
    }
    .await;
    let code = if result.is_ok() {
        CloseCode::Paired
    } else {
        CloseCode::Normal
    };
    opening::close(&channel.connection, code);
    result
}

#[derive(Debug)]
struct PairingWindow {
    id: u64,
    pin: Pin,
    opened: Instant,
    /// Attempts started, counted before the outcome is known, so attempts run side by side cannot
    /// try more PINs than the limit.
    attempts: u32,
}

/// One pairing attempt's claim on the window that was open when it started.
#[derive(Debug)]
pub(crate) struct Ticket {
    window: u64,
    pin: Pin,
}

/// The host's pairing window: at most one open, closed by expiry, by a success, or once
/// [`MAX_PIN_FAILURES`] attempts have started.
#[derive(Debug, Default)]
pub(crate) struct PairingSlot {
    window: Option<PairingWindow>,
    opened: u64,
}

impl PairingSlot {
    /// Opens a window with a fresh PIN, replacing any open one. Returns its id and PIN.
    pub fn open(&mut self) -> (u64, Pin) {
        self.opened += 1;
        let pin = Pin::random();
        self.window = Some(PairingWindow {
            id: self.opened,
            pin: pin.clone(),
            opened: Instant::now(),
            attempts: 0,
        });
        (self.opened, pin)
    }

    pub fn close(&mut self) {
        self.window = None;
    }

    /// Closes window `id` if it is still the open one.
    pub fn close_if(&mut self, id: u64) {
        if self.window.as_ref().is_some_and(|window| window.id == id) {
            self.window = None;
        }
    }

    /// The PIN of the open window, after dropping an expired one.
    pub fn pin(&mut self) -> Option<&Pin> {
        if self
            .window
            .as_ref()
            .is_some_and(|window| window.opened.elapsed() > PAIRING_WINDOW)
        {
            self.window = None;
        }
        self.window.as_ref().map(|window| &window.pin)
    }

    pub fn begin(&mut self) -> Result<Ticket, PairRefusal> {
        self.pin();
        let window = self.window.as_mut().ok_or(PairRefusal::NotPairing)?;
        if window.attempts >= MAX_PIN_FAILURES {
            return Err(PairRefusal::TooManyAttempts);
        }
        window.attempts += 1;
        Ok(Ticket {
            window: window.id,
            pin: window.pin.clone(),
        })
    }

    /// Records a wrong PIN; the last allowed attempt closes the window.
    pub fn fail(&mut self, ticket: &Ticket) -> PairRefusal {
        match &self.window {
            Some(window) if window.id == ticket.window && window.attempts >= MAX_PIN_FAILURES => {
                self.window = None;
                PairRefusal::TooManyAttempts
            }
            _ => PairRefusal::WrongPin,
        }
    }

    /// Pairs a correct PIN through `record`, then closes the window. Ok(false) without calling
    /// `record` when the window closed or changed meanwhile, since that attempt must not pair. A
    /// failed `record` leaves the window open, so the person can try again.
    pub fn succeed<E>(
        &mut self,
        ticket: &Ticket,
        record: impl FnOnce() -> Result<(), E>,
    ) -> Result<bool, E> {
        self.pin();
        if !self
            .window
            .as_ref()
            .is_some_and(|window| window.id == ticket.window)
        {
            return Ok(false);
        }
        record()?;
        self.window = None;
        Ok(true)
    }
}

/// Where the host's side of pairing reads and updates the pairing window, under the host's lock.
pub(crate) trait PairingGate {
    fn begin(&self) -> Result<Ticket, PairRefusal>;
    fn fail(&self, ticket: &Ticket) -> PairRefusal;
    /// Records the client and closes the window, if the ticket's window is still open. Ok(false)
    /// when it closed meanwhile, in which case the attempt must not pair.
    fn succeed(&self, ticket: &Ticket, peer: &PairedPeer) -> Result<bool>;
}

/// What the host learns from a pairing attempt that succeeded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairedPeer {
    pub name: String,
    pub fingerprint: Fingerprint,
    /// Reachable address for this peer when it hosts, computed from the connection's source IP
    /// and the host port the peer advertised in the opening.
    pub host_address: Option<String>,
}

/// Formats a peer's observed IP and advertised host port into an address [`crate::transport::resolve`]
/// accepts. Omits the default port and unwraps IPv4-mapped IPv6 addresses.
pub(crate) fn peer_address(ip: IpAddr, port: u16) -> Option<String> {
    if port == 0 {
        return None;
    }
    let ip = ip.to_canonical();
    if port == deskstream_proto::DEFAULT_PORT {
        Some(ip.to_string())
    } else {
        Some(SocketAddr::new(ip, port).to_string())
    }
}

pub(crate) async fn host_pair(
    connection: &quinn::Connection,
    reply: &mut opening::Reply,
    recv: &mut quinn::RecvStream,
    start: opening::Pairing,
    host_name: &str,
    gate: &impl PairingGate,
) -> Result<Option<PairedPeer>> {
    let ticket = match gate.begin() {
        Ok(ticket) => ticket,
        Err(refusal) => {
            reply.pair(PairReply::Refused(refusal)).await?;
            return Ok(None);
        }
    };
    let fingerprint = peer_fingerprint(connection)
        .ok_or(NetError::Protocol("client presented no certificate"))?;
    let (spake, outbound) = spake_start(&ticket.pin, true);
    reply
        .pair(PairReply::Spake {
            host_name: host_name.to_owned(),
            spake: outbound,
        })
        .await?;
    let peer = PairedPeer {
        name: crate::names::clean_name(&start.client_name),
        fingerprint,
        host_address: start
            .host_port
            .and_then(|port| peer_address(connection.remote_address().ip(), port)),
    };
    let send = reply.stream();
    let confirm: PairConfirm = framing::expect(recv, "client ended pairing").await?;
    let key = spake
        .finish(&start.spake)
        .map_err(|_| NetError::Protocol("malformed SPAKE2 message"))?;
    let exported = exported(connection)?;
    if !verify(&key, CLIENT_ROLE, &exported, &confirm.mac) {
        framing::send(send, &PairResult::Refused(gate.fail(&ticket))).await?;
        return Ok(None);
    }
    // Recorded before the client hears it succeeded, so a client told it paired always is.
    match gate.succeed(&ticket, &peer) {
        Ok(true) => {}
        Ok(false) => {
            framing::send(send, &PairResult::Refused(PairRefusal::NotPairing)).await?;
            return Ok(None);
        }
        Err(error) => {
            // The save failure is what gets reported; telling the client is best effort.
            let _ = framing::send(send, &PairResult::Refused(PairRefusal::NotSaved)).await;
            return Err(error);
        }
    }
    framing::send(
        send,
        &PairResult::Confirmed {
            mac: confirmation(&key, HOST_ROLE, &exported),
        },
    )
    .await?;
    Ok(Some(peer))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attempts_count_when_they_start() {
        let mut slot = PairingSlot::default();
        assert_eq!(slot.begin().unwrap_err(), PairRefusal::NotPairing);
        slot.open();
        let tickets: Vec<_> = (0..MAX_PIN_FAILURES)
            .map(|_| slot.begin().unwrap())
            .collect();
        assert_eq!(slot.begin().unwrap_err(), PairRefusal::TooManyAttempts);
        assert_eq!(slot.fail(&tickets[0]), PairRefusal::TooManyAttempts);
        assert!(slot.pin().is_none());
        assert!(
            !succeed(&mut slot, &tickets[1]),
            "a closed window pairs nobody"
        );
    }

    #[test]
    fn a_success_needs_the_window_it_started_in() {
        let mut slot = PairingSlot::default();
        slot.open();
        let stale = slot.begin().unwrap();
        slot.open();
        let current = slot.begin().unwrap();
        assert!(
            !succeed(&mut slot, &stale),
            "reopening invalidates earlier attempts"
        );
        assert_eq!(
            slot.succeed(&current, || Err("disk full")),
            Err("disk full")
        );
        assert!(slot.pin().is_some(), "a failed save leaves pairing open");
        assert!(succeed(&mut slot, &current));
        assert!(slot.pin().is_none(), "a success closes pairing");
        assert!(!succeed(&mut slot, &current), "one success per window");
    }

    fn succeed(slot: &mut PairingSlot, ticket: &Ticket) -> bool {
        slot.succeed(ticket, || Ok::<_, ()>(())).unwrap()
    }

    #[test]
    fn peer_address_formats_canonical_ips_and_ports() {
        use std::net::{Ipv4Addr, Ipv6Addr};

        let default_port = deskstream_proto::DEFAULT_PORT;
        let v4 = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 20));
        assert_eq!(
            peer_address(v4, default_port).as_deref(),
            Some("192.0.2.20")
        );
        assert_eq!(peer_address(v4, 9420).as_deref(), Some("192.0.2.20:9420"));
        assert_eq!(peer_address(v4, 0), None);

        // Dual-stack IPv6 sockets report IPv4 peers as IPv4-mapped IPv6 addresses.
        let mapped = IpAddr::V6(Ipv4Addr::new(192, 0, 2, 20).to_ipv6_mapped());
        assert_eq!(
            peer_address(mapped, default_port).as_deref(),
            Some("192.0.2.20")
        );
        assert_eq!(
            peer_address(mapped, 9420).as_deref(),
            Some("192.0.2.20:9420")
        );

        let v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
        assert_eq!(peer_address(v6, default_port).as_deref(), Some("::1"));
        assert_eq!(peer_address(v6, 9420).as_deref(), Some("[::1]:9420"));
    }
}
