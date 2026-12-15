//! The header that starts each video frame's unidirectional stream. The encoded frame follows it
//! as an Annex B byte stream (start codes, with parameter sets ahead of every keyframe) until the
//! stream ends.

use crate::control::Codec;

pub const HEADER_LEN: usize = 24;
const MAGIC: [u8; 2] = *b"MV";
const FLAG_KEYFRAME: u8 = 1;

/// The largest encoded frame a client reads, well above a 4K keyframe at high bitrate.
pub const MAX_FRAME_BYTES: usize = 32 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameHeader {
    /// Counts every frame the host sends in a session, from 0, so the client can put frames
    /// that finish out of order back in sequence and notice one that never arrives.
    pub number: u64,
    /// When the host captured the frame, in microseconds on the host's monotonic clock.
    pub capture_us: u64,
    pub codec: Codec,
    pub keyframe: bool,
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
        out[8..16].copy_from_slice(&self.number.to_le_bytes());
        out[16..24].copy_from_slice(&self.capture_us.to_le_bytes());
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
        let u64_at = |at: usize| {
            let mut word = [0u8; 8];
            word.copy_from_slice(&bytes[at..at + 8]);
            u64::from_le_bytes(word)
        };
        Ok(Self {
            number: u64_at(8),
            capture_us: u64_at(16),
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
            number: 42,
            capture_us: 123_456_789,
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
