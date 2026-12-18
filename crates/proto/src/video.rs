//! The header that starts each video frame's unidirectional stream. The encoded frame follows it
//! as an Annex B byte stream (start codes, with parameter sets ahead of every keyframe) until the
//! stream ends.

use crate::control::{Codec, Slot};

pub const HEADER_LEN: usize = 33;
const MAGIC: [u8; 2] = *b"MV";
const FLAG_KEYFRAME: u8 = 1;

/// The largest encoded frame a client reads, well above a 4K keyframe at high bitrate.
pub const MAX_FRAME_BYTES: usize = 32 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameHeader {
    /// The stream the frame belongs to.
    pub slot: Slot,
    /// Counts every frame the host sends in the slot's stream, from [`first_frame`], so the
    /// client can put frames that finish out of order back in sequence and notice one that never
    /// arrives.
    pub number: u64,
    /// When the host started sending the frame, in microseconds on the host's session clock,
    /// which the client relates to its own with `Ping` and `Pong`.
    pub sent_us: u64,
    /// From the frame's presentation time, when the Mac's screen shows it, to the encoder handing
    /// it over. Negative when encoding finished first.
    pub encode_us: i32,
    /// From the encoder handing the frame over to the host starting to send it.
    pub queue_us: u32,
    /// Frames of this stream the host has dropped so far because the network fell behind or the
    /// encoder failed one.
    pub host_dropped: u32,
    pub codec: Codec,
    pub keyframe: bool,
}

/// The number of the first frame of a slot's `opening`th stream: the hello opens stream 0 as
/// opening 0, and each `Open` for a slot opens the next, refused or not. Each opening numbers
/// from a range of its own, so frames of a stream closed before, still on their way, fall behind
/// those of the stream that took its slot.
pub fn first_frame(opening: u32) -> u64 {
    u64::from(opening) << 40
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum HeaderError {
    #[error("video frame header is {0} bytes, expected {HEADER_LEN}")]
    Short(usize),
    #[error("video stream does not start with the frame magic")]
    BadMagic,
    #[error("video frame names unknown codec {0}")]
    UnknownCodec(u8),
}

impl FrameHeader {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[0..2].copy_from_slice(&MAGIC);
        out[2] = match self.codec {
            Codec::H264 => 1,
            Codec::Hevc => 2,
        };
        out[3] = if self.keyframe { FLAG_KEYFRAME } else { 0 };
        out[4..8].copy_from_slice(&self.encode_us.to_le_bytes());
        out[8..16].copy_from_slice(&self.number.to_le_bytes());
        out[16..24].copy_from_slice(&self.sent_us.to_le_bytes());
        out[24..28].copy_from_slice(&self.queue_us.to_le_bytes());
        out[28..32].copy_from_slice(&self.host_dropped.to_le_bytes());
        out[32] = self.slot;
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, HeaderError> {
        let bytes: &[u8; HEADER_LEN] = bytes
            .try_into()
            .map_err(|_| HeaderError::Short(bytes.len()))?;
        if bytes[0..2] != MAGIC {
            return Err(HeaderError::BadMagic);
        }
        let codec = match bytes[2] {
            1 => Codec::H264,
            2 => Codec::Hevc,
            other => return Err(HeaderError::UnknownCodec(other)),
        };
        let u32_at = |at: usize| {
            let mut word = [0u8; 4];
            word.copy_from_slice(&bytes[at..at + 4]);
            u32::from_le_bytes(word)
        };
        let u64_at = |at: usize| {
            let mut word = [0u8; 8];
            word.copy_from_slice(&bytes[at..at + 8]);
            u64::from_le_bytes(word)
        };
        Ok(Self {
            slot: bytes[32],
            number: u64_at(8),
            sent_us: u64_at(16),
            encode_us: u32_at(4) as i32,
            queue_us: u32_at(24),
            host_dropped: u32_at(28),
            codec,
            keyframe: bytes[3] & FLAG_KEYFRAME != 0,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_round_trips() {
        let header = FrameHeader {
            slot: 3,
            number: 42,
            sent_us: 123_456_789,
            encode_us: -1_500,
            queue_us: 300,
            host_dropped: 5,
            codec: Codec::Hevc,
            keyframe: true,
        };
        assert_eq!(FrameHeader::decode(&header.encode()), Ok(header));
    }

    #[test]
    fn header_rejects_garbage() {
        assert_eq!(FrameHeader::decode(&[0; 3]), Err(HeaderError::Short(3)));
        assert_eq!(
            FrameHeader::decode(&[0; HEADER_LEN]),
            Err(HeaderError::BadMagic)
        );
    }
}
