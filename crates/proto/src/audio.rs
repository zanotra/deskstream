//! Audio on the wire: Opus packets, each carrying a fixed stretch of sound, sent as QUIC
//! datagrams in both directions. The Mac's sound goes to the client, and the client's microphone
//! to the host.

use serde::{Deserialize, Serialize};

/// Every packet is Opus at this rate, whatever the devices at either end run at.
pub const SAMPLE_RATE: u32 = 48_000;

/// Sound in one packet: 10 ms. Shorter packets would cut packetization delay but double the
/// packet rate and cost Opus quality, while the Mac's capture hands over sound in larger blocks
/// than this anyway.
pub const FRAME_SAMPLES: usize = 480;

/// The largest Opus packet either side sends or accepts, which leaves a datagram room for its
/// header within the smallest QUIC datagram size.
pub const MAX_PACKET_BYTES: usize = 1_000;

/// What a client does with sound in a session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientAudio {
    /// The client plays the host's sound. False when it has no output device or its user turned
    /// sound off, so the host never captures or sends any.
    pub sound: bool,
    /// The client can send its microphone, if the host has somewhere to put it.
    pub microphone: bool,
}

/// What the host does with sound in a session, in answer to [`ClientAudio`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostAudio {
    /// The host sends its sound: the client asked and the host can capture it.
    pub sound: bool,
    /// The host takes the client's microphone: the client offered it and the host has a device
    /// to play it into. The client sends none otherwise.
    pub microphone: bool,
}

impl HostAudio {
    /// What a host that can do `self` does for a client that asked for `asked`: never more than
    /// was asked. Both ends apply it, so neither trusts the other to.
    pub fn within(self, asked: ClientAudio) -> Self {
        Self {
            sound: self.sound && asked.sound,
            microphone: self.microphone && asked.microphone,
        }
    }
}

/// One Opus packet of [`FRAME_SAMPLES`] per channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioPacket<T = Vec<u8>> {
    /// Counts the sender's packets from 0 in each direction of a session, so the receiver can
    /// put them in order and conceal one that never arrives.
    pub seq: u32,
    /// When the packet's first sample was captured, in microseconds on the host's session clock.
    /// The client relates its own clock to the host's before it sends.
    pub captured_us: u64,
    pub data: T,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_does_no_more_than_it_was_asked() {
        let can = HostAudio {
            sound: true,
            microphone: false,
        };
        let asked = ClientAudio {
            sound: false,
            microphone: true,
        };
        assert_eq!(can.within(asked), HostAudio::default());
        let all = ClientAudio {
            sound: true,
            microphone: true,
        };
        assert_eq!(can.within(all), can);
    }
}
