//! Captured samples into Opus packets of [`FRAME_SAMPLES`], whatever size of block the capture
//! hands over.

use std::time::{Duration, Instant};

use deskstream_proto::audio::{FRAME_SAMPLES, MAX_PACKET_BYTES, SAMPLE_RATE};

use crate::{AudioError, opus_channels};

pub struct Encoder {
    opus: opus::Encoder,
    channels: usize,
    /// Samples not yet a whole packet, interleaved.
    pending: Vec<f32>,
    /// When the first pending sample was captured.
    pending_start: Option<Instant>,
    packet: Vec<u8>,
}

impl Encoder {
    /// An encoder for interleaved samples at [`SAMPLE_RATE`].
    pub fn new(channels: usize, bitrate: u32) -> Result<Self, AudioError> {
        // Restricted low delay: CELT only, with 2.5 ms of look-ahead.
        let mut opus = opus::Encoder::new(
            SAMPLE_RATE,
            opus_channels(channels)?,
            opus::Application::LowDelay,
        )?;
        opus.set_bitrate(opus::Bitrate::Bits(bitrate as i32))?;
        Ok(Self {
            opus,
            channels,
            pending: Vec::with_capacity(FRAME_SAMPLES * channels),
            pending_start: None,
            packet: vec![0; MAX_PACKET_BYTES],
        })
    }

    /// Takes interleaved samples whose first was captured at `captured_at`, and hands each whole
    /// packet to `packet` with the capture time of its first sample.
    pub fn push(
        &mut self,
        samples: &[f32],
        captured_at: Instant,
        mut packet: impl FnMut(&[u8], Instant),
    ) -> Result<(), AudioError> {
        // The newest capture time sets the timeline, so a gap in capture or a drifting count
        // never carries over.
        let pending_frames = self.pending.len() / self.channels;
        self.pending_start = Some(
            captured_at
                .checked_sub(frame_duration(pending_frames))
                .unwrap_or(captured_at),
        );
        let whole = FRAME_SAMPLES * self.channels;
        let mut rest = samples;
        while !rest.is_empty() {
            let take = (whole - self.pending.len()).min(rest.len());
            self.pending.extend_from_slice(&rest[..take]);
            rest = &rest[take..];
            if self.pending.len() < whole {
                break;
            }
            let start = self.pending_start.unwrap_or(captured_at);
            let len = self.opus.encode_float(&self.pending, &mut self.packet)?;
            packet(&self.packet[..len], start);
            self.pending.clear();
            self.pending_start = Some(start + frame_duration(FRAME_SAMPLES));
        }
        Ok(())
    }

    /// Forgets what was taken so far, for a capture that starts again after a pause.
    pub fn reset(&mut self) -> Result<(), AudioError> {
        self.pending.clear();
        self.pending_start = None;
        self.opus.reset_state()?;
        Ok(())
    }
}

fn frame_duration(frames: usize) -> Duration {
    Duration::from_micros(crate::frames_us(frames, SAMPLE_RATE))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn blocks_of_any_size_become_whole_packets_timed_from_their_capture() {
        let mut encoder = Encoder::new(2, 128_000).unwrap();
        let start = Instant::now();
        let mut packets = Vec::new();
        // 7 ms blocks, as a capture might hand over: a packet every 10 ms of sound.
        let block = vec![0.1f32; 336 * 2];
        for index in 0..10u64 {
            let at = start + Duration::from_micros(index * 7_000);
            encoder
                .push(&block, at, |data, captured| {
                    assert!(!data.is_empty() && data.len() <= MAX_PACKET_BYTES);
                    packets.push(captured);
                })
                .unwrap();
        }
        assert_eq!(packets.len(), 7, "70 ms of sound");
        for (index, captured) in packets.iter().enumerate() {
            let expected = start + Duration::from_micros(index as u64 * 10_000);
            let off = captured
                .max(&expected)
                .duration_since(*captured.min(&expected));
            assert!(
                off < Duration::from_micros(50),
                "packet {index} off by {off:?}"
            );
        }
    }

    #[test]
    fn a_gap_in_capture_moves_the_timeline() {
        let mut encoder = Encoder::new(1, 64_000).unwrap();
        let start = Instant::now();
        let mut packets = Vec::new();
        let half = vec![0.0f32; FRAME_SAMPLES / 2];
        encoder
            .push(&half, start, |_, at| packets.push(at))
            .unwrap();
        // The second half arrives 100 ms late: the packet is timed from it, back 5 ms.
        let late = start + Duration::from_millis(100);
        encoder.push(&half, late, |_, at| packets.push(at)).unwrap();
        assert_eq!(packets, [late - Duration::from_millis(5)]);
    }
}
