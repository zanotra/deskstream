//! Audio between the two ends of a session, as datagrams: the host's sound to the client and the
//! client's microphone to the host. Late audio is useless, so nothing here waits or retransmits:
//! a packet that cannot go out at once is dropped, and the receiver conceals the gap its
//! sequence number leaves.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use deskstream_proto::audio::{AudioPacket, MAX_PACKET_BYTES};
use deskstream_proto::control::{Datagram, encode_datagram};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::clock::SessionClock;

/// Packets waiting to go out on the host, 80 ms of sound. A network that has not taken them by
/// then is congested, and newer sound is worth more than older.
pub(crate) const HOST_AUDIO_QUEUE: usize = 8;
/// Packets received and not yet taken by the player, 160 ms of sound.
pub(crate) const CLIENT_AUDIO_QUEUE: usize = 16;

/// One Opus packet from the host's encoder.
#[derive(Clone, Debug)]
pub struct EncodedAudio {
    pub data: Bytes,
    /// When the packet's first sample was captured.
    pub captured_at: Instant,
}

/// Where the host platform delivers its encoded sound. Cheap to clone and safe to call from a
/// capture callback.
#[derive(Clone, Debug)]
pub struct AudioSink {
    tx: mpsc::Sender<(u32, EncodedAudio)>,
    next_seq: Arc<AtomicU32>,
}

impl AudioSink {
    /// A sink and what the session sends from it; the host makes one per session, and a
    /// platform's tests make their own.
    pub fn new() -> (Self, mpsc::Receiver<(u32, EncodedAudio)>) {
        let (tx, rx) = mpsc::channel(HOST_AUDIO_QUEUE);
        let sink = Self {
            tx,
            next_seq: Arc::new(AtomicU32::new(0)),
        };
        (sink, rx)
    }

    /// Queues a packet, or drops it when the network has not taken the ones before it. Either
    /// way it uses up a sequence number, so the client knows sound is missing.
    pub fn push(&self, packet: EncodedAudio) {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        if packet.data.len() > MAX_PACKET_BYTES {
            warn!(
                bytes = packet.data.len(),
                "dropped an oversized audio packet"
            );
            return;
        }
        // Full: dropped, as above. Closed: the session is not sending sound.
        let _ = self.tx.try_send((seq, packet));
    }

    /// True once nothing will send the sound: the session ended or the client takes none.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// A packet of the host's sound as the client received it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SoundPacket {
    pub seq: u32,
    /// When its first sample was captured on the Mac, on the client's session clock, once the
    /// clocks are related.
    pub captured_us: Option<i64>,
    pub data: Bytes,
}

/// Sends the client's microphone to the host. Callable from any thread without blocking.
#[derive(Clone, Debug)]
pub struct MicrophoneSender {
    connection: quinn::Connection,
    clock: Arc<SessionClock>,
    next_seq: Arc<AtomicU32>,
}

impl MicrophoneSender {
    pub(crate) fn new(connection: quinn::Connection, clock: Arc<SessionClock>) -> Self {
        Self {
            connection,
            clock,
            next_seq: Arc::new(AtomicU32::new(0)),
        }
    }

    /// Sends one Opus packet whose first sample was captured at `captured_at`. A packet the
    /// connection cannot take now is dropped, and the host conceals it.
    pub fn send(&self, data: &[u8], captured_at: Instant) {
        // The host could not place a packet in time until the first ping relates the clocks,
        // one round trip into the session, nor sound from before its clock started. Nothing
        // has gone out by then, so no gap shows.
        let Some(captured_us) = self.clock.to_host(self.clock.us_at(captured_at)) else {
            return;
        };
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        if data.len() > MAX_PACKET_BYTES {
            warn!(bytes = data.len(), "dropped an oversized microphone packet");
            return;
        }
        let packet = AudioPacket {
            seq,
            captured_us,
            data: data.to_vec(),
        };
        send_audio(&self.connection, packet);
    }
}

/// A packet of the client's microphone as the host received it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MicrophonePacket {
    pub seq: u32,
    /// When its first sample was captured on the PC, on the host's clock.
    pub captured_at: Instant,
    pub data: Bytes,
}

impl MicrophonePacket {
    /// A received packet, whose capture time is on the session's clock that started at `epoch`.
    pub(crate) fn new(packet: AudioPacket, epoch: Instant) -> Self {
        Self {
            seq: packet.seq,
            captured_at: epoch + Duration::from_micros(packet.captured_us),
            data: packet.data.into(),
        }
    }

    /// When it was captured, in microseconds after `epoch`; negative for before it.
    pub fn captured_us_after(&self, epoch: Instant) -> i64 {
        match self.captured_at.checked_duration_since(epoch) {
            Some(after) => after.as_micros() as i64,
            None => -(epoch.duration_since(self.captured_at).as_micros() as i64),
        }
    }
}

/// Sends one packet as a datagram, which quinn puts ahead of stream data in each packet it
/// builds, so sound never waits behind a video frame. Says whether the connection still lives.
pub(crate) fn send_audio(connection: &quinn::Connection, packet: AudioPacket) -> bool {
    let datagram = encode_datagram(&Datagram::Audio(packet));
    match connection.send_datagram(datagram.into()) {
        Ok(()) => true,
        Err(quinn::SendDatagramError::ConnectionLost(_)) => false,
        Err(quinn::SendDatagramError::TooLarge) => {
            debug!("an audio packet did not fit the path's datagrams");
            true
        }
        // Datagrams were agreed in the handshake; a peer without them fails here at once.
        Err(error) => {
            debug!(%error, "could not send audio");
            true
        }
    }
}
