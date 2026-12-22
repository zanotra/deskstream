//! A capture device's samples, at its own rate and channels, into the Opus packets a session
//! sends at [`SAMPLE_RATE`]: the PC's microphone, and the Mac's sound.

use std::time::{Duration, Instant};

use deskstream_proto::audio::SAMPLE_RATE;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Async, Resampler, Resizable};

use crate::{AudioError, Encoder, frames_us};

/// The microphone is speech, so one channel carries it all.
pub const MICROPHONE_CHANNELS: usize = 1;
/// Low-delay Opus codes speech cleanly at this rate, a third of what the Mac's sound takes.
pub const MICROPHONE_BITRATE: u32 = 48_000;

pub struct Capture {
    device_rate: u32,
    device_channels: usize,
    /// The channels sent: one mixes the device's down, two keeps its first two.
    channels: usize,
    /// None when the device already runs at [`SAMPLE_RATE`].
    resampler: Option<Async<f32>>,
    /// The most device frames the resampler takes at a time: 10 ms.
    chunk: usize,
    /// The device's latest samples as the sent channels, interleaved.
    mixed: Vec<f32>,
    resampled: Vec<f32>,
    encoder: Encoder,
}

impl Capture {
    /// Encodes a device's interleaved samples as `channels` at `bitrate`.
    pub fn new(
        device_rate: u32,
        device_channels: usize,
        channels: usize,
        bitrate: u32,
    ) -> Result<Self, AudioError> {
        if device_channels == 0 || device_rate == 0 {
            return Err(AudioError::Channels(device_channels));
        }
        let chunk = device_rate as usize / 100;
        let resampler = (device_rate != SAMPLE_RATE)
            .then(|| crate::resampler(device_rate, SAMPLE_RATE, 1.0, chunk, channels))
            .transpose()?;
        let resampled = vec![
            0.0;
            resampler
                .as_ref()
                .map_or(0, |resampler| resampler.output_frames_max() * channels)
        ];
        Ok(Self {
            device_rate,
            device_channels,
            channels,
            resampler,
            chunk,
            mixed: Vec::with_capacity(chunk * channels),
            resampled,
            encoder: Encoder::new(channels, bitrate)?,
        })
    }

    /// Takes interleaved samples from the device whose first was captured at `captured_at`, and
    /// hands each whole packet to `packet` with the capture time of its first sample.
    pub fn push(
        &mut self,
        samples: &[f32],
        captured_at: Instant,
        mut packet: impl FnMut(&[u8], Instant),
    ) -> Result<(), AudioError> {
        let channels = self.channels;
        self.mixed.clear();
        take(&mut self.mixed, samples, self.device_channels, channels);
        let Some(resampler) = self.resampler.as_mut() else {
            return self.encoder.push(&self.mixed, captured_at, packet);
        };
        // The resampler hands out each sample this much later than it took it.
        let delay = duration(resampler.output_delay(), SAMPLE_RATE);
        let mut start = captured_at.checked_sub(delay).unwrap_or(captured_at);
        let out_frames = self.resampled.len() / channels;
        for input in self.mixed.chunks(self.chunk * channels) {
            let frames = input.len() / channels;
            // Samples held back to fill a fixed chunk would leave their packet a few short, to
            // wait for the device's next block.
            resampler.set_chunk_size(frames)?;
            let input = InterleavedSlice::new(input, channels, frames)?;
            let mut output =
                InterleavedSlice::new_mut(&mut self.resampled[..], channels, out_frames)?;
            let (_, produced) = resampler.process_into_buffer(&input, &mut output, None)?;
            self.encoder
                .push(&self.resampled[..produced * channels], start, &mut packet)?;
            start += duration(frames, self.device_rate);
        }
        Ok(())
    }

    /// Forgets what was taken so far, so a capture that starts again after a pause sends
    /// nothing from before it.
    pub fn reset(&mut self) -> Result<(), AudioError> {
        if let Some(resampler) = self.resampler.as_mut() {
            resampler.reset();
        }
        self.encoder.reset()
    }
}

/// Appends the device's interleaved `samples` to `out` as `channels`.
fn take(out: &mut Vec<f32>, samples: &[f32], device_channels: usize, channels: usize) {
    for frame in samples.chunks_exact(device_channels) {
        match channels {
            1 => out.push(frame.iter().sum::<f32>() / device_channels as f32),
            _ => {
                let left = frame[0];
                let right = frame.get(1).copied().unwrap_or(left);
                out.extend_from_slice(&[left, right]);
            }
        }
    }
}

fn duration(frames: usize, rate: u32) -> Duration {
    Duration::from_micros(frames_us(frames, rate))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::{FRAME_SAMPLES, Playout, SOUND_BITRATE, SOUND_CHANNELS};

    /// A stereo device at `rate` with 440 Hz on the left and `right` Hz on the right, captured
    /// in 7 ms blocks as `channels`, through the packets and a playout to a 48 kHz device of
    /// the same channels.
    fn round_trip(
        rate: u32,
        right: f32,
        channels: usize,
        bitrate: u32,
    ) -> (Vec<Instant>, Vec<f32>, Instant) {
        let mut capture = Capture::new(rate, 2, channels, bitrate).unwrap();
        let start = Instant::now();
        let block = rate as usize * 7 / 1000;
        let tone = |hz: f32, n: usize| {
            0.5 * (2.0 * std::f32::consts::PI * hz * n as f32 / rate as f32).sin()
        };
        let mut packets = Vec::new();
        for index in 0..200usize {
            let samples: Vec<f32> = (index * block..(index + 1) * block)
                .flat_map(|n| [tone(440.0, n), tone(right, n)])
                .collect();
            let at = start + duration(index * block, rate);
            capture
                .push(&samples, at, |data, captured| {
                    packets.push((data.to_vec(), captured));
                })
                .unwrap();
        }
        let mut playout = Playout::new(channels, SAMPLE_RATE, channels).unwrap();
        let mut out = Vec::new();
        let mut block = vec![0.0; FRAME_SAMPLES * channels];
        let mut times = Vec::with_capacity(packets.len());
        for (seq, (data, at)) in packets.into_iter().enumerate() {
            times.push(at);
            playout.push(seq as u32, data, None, seq as u64 * 10_000);
            playout.pull(&mut block, seq as u64 * 10_000, 0);
            out.extend_from_slice(&block);
        }
        (times, out, start)
    }

    /// Upward zero crossings per second over the second half of `samples` at 48 kHz.
    fn frequency(samples: &[f32]) -> f64 {
        let half = &samples[samples.len() / 2..];
        let crossings = half
            .windows(2)
            .filter(|w| w[0] < 0.0 && w[1] >= 0.0)
            .count();
        crossings as f64 * f64::from(SAMPLE_RATE) / half.len() as f64
    }

    /// Each packet is timed from its first sample's capture, give or take the resampler's
    /// delay, and 1.4 s of sound arrives less what the resampler still holds.
    fn assert_timed(rate: u32, times: &[Instant], start: Instant) {
        assert!(
            (138..=140).contains(&times.len()),
            "{rate}: {}",
            times.len()
        );
        for (index, at) in times.iter().enumerate() {
            let expected = start + Duration::from_millis(index as u64 * 10);
            let early = expected.saturating_duration_since(*at);
            let late = at.saturating_duration_since(expected);
            assert!(
                early < Duration::from_millis(2) && late < Duration::from_micros(100),
                "{rate}: packet {index} early {early:?} late {late:?}"
            );
        }
    }

    #[test]
    fn a_device_at_any_rate_becomes_mono_speech_at_48_khz() {
        for rate in [44_100, 48_000, 16_000] {
            let (times, out, start) =
                round_trip(rate, 440.0, MICROPHONE_CHANNELS, MICROPHONE_BITRATE);
            assert_timed(rate, &times, start);
            let pitch = frequency(&out);
            assert!((pitch - 440.0).abs() < 3.0, "{rate}: {pitch} Hz");
        }
    }

    #[test]
    fn the_macs_sound_keeps_its_two_channels_apart_at_any_rate() {
        for rate in [44_100, 48_000, 96_000] {
            let (times, out, start) = round_trip(rate, 660.0, SOUND_CHANNELS, SOUND_BITRATE);
            assert_timed(rate, &times, start);
            let left: Vec<f32> = out.iter().step_by(2).copied().collect();
            let right: Vec<f32> = out.iter().skip(1).step_by(2).copied().collect();
            let (left, right) = (frequency(&left), frequency(&right));
            assert!((left - 440.0).abs() < 3.0, "{rate}: left {left} Hz");
            assert!((right - 660.0).abs() < 3.0, "{rate}: right {right} Hz");
        }
    }

    /// A packet leaves with the block that completes it: after its own 10 ms, the resampler's
    /// delay and at most that block, whatever the device's rate and block size.
    #[test]
    fn a_packet_waits_for_no_sound_after_the_block_that_completes_it() {
        let mut late = Vec::new();
        for rate in [16_000, 44_100, 48_000, 96_000] {
            for block in [128, rate as usize / 100] {
                let mut capture = Capture::new(rate, 2, SOUND_CHANNELS, SOUND_BITRATE).unwrap();
                let filter = capture
                    .resampler
                    .as_ref()
                    .map_or(0, Resampler::output_delay);
                // Rounding to whole frames and microseconds takes a little more.
                let limit = duration(FRAME_SAMPLES + filter, SAMPLE_RATE)
                    + duration(block + 2, rate)
                    + Duration::from_micros(50);
                let samples = vec![0.1; block * 2];
                let start = Instant::now();
                let mut waits = Vec::new();
                for index in 0..rate as usize / block {
                    let at = start + duration(index * block, rate);
                    let handed_over = start + duration((index + 1) * block, rate);
                    capture
                        .push(&samples, at, |_, captured| {
                            waits.push(handed_over - captured)
                        })
                        .unwrap();
                }
                assert!(waits.len() >= 98, "{rate}: {} packets", waits.len());
                let longest = waits.into_iter().max().unwrap();
                if longest > limit {
                    late.push(format!(
                        "{rate} Hz, {block} frames: {longest:?}, over {limit:?}"
                    ));
                }
            }
        }
        assert!(late.is_empty(), "{late:#?}");
    }
}
