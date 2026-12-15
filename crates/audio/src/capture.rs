//! A microphone's samples, at its device's rate and channels, into the Opus packets a session
//! sends: mono at [`SAMPLE_RATE`].

use std::time::{Duration, Instant};

use macstream_proto::audio::SAMPLE_RATE;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Async, Resampler};

use crate::{AudioError, Encoder, frames_us};

/// The microphone is speech, so one channel carries it all.
pub const MICROPHONE_CHANNELS: usize = 1;
/// Low-delay Opus codes speech cleanly at this rate, a third of what the Mac's sound takes.
pub const MICROPHONE_BITRATE: u32 = 48_000;

pub struct Capture {
    device_rate: u32,
    device_channels: usize,
    /// None when the device already runs at [`SAMPLE_RATE`].
    resampler: Option<Async<f32>>,
    /// Device frames the resampler takes at a time: 10 ms.
    chunk: usize,
    /// Mono at the device's rate, not yet a whole chunk.
    mono: Vec<f32>,
    resampled: Vec<f32>,
    encoder: Encoder,
}

impl Capture {
    pub fn new(device_rate: u32, device_channels: usize) -> Result<Self, AudioError> {
        if device_channels == 0 || device_rate == 0 {
            return Err(AudioError::Channels(device_channels));
        }
        let chunk = device_rate as usize / 100;
        let resampler = (device_rate != SAMPLE_RATE)
            .then(|| crate::resampler(device_rate, SAMPLE_RATE, 1.0, chunk, MICROPHONE_CHANNELS))
            .transpose()?;
        let resampled = vec![0.0; resampler.as_ref().map_or(0, Resampler::output_frames_max)];
        Ok(Self {
            device_rate,
            device_channels,
            resampler,
            chunk,
            mono: Vec::with_capacity(chunk),
            resampled,
            encoder: Encoder::new(MICROPHONE_CHANNELS, MICROPHONE_BITRATE)?,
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
        let channels = self.device_channels;
        let mono = samples
            .chunks_exact(channels)
            .map(|frame| frame.iter().sum::<f32>() / channels as f32);
        let Some(resampler) = self.resampler.as_mut() else {
            self.mono.clear();
            self.mono.extend(mono);
            return self.encoder.push(&self.mono, captured_at, packet);
        };
        // As in the encoder, the newest capture time sets the timeline.
        let pending = duration(self.mono.len(), self.device_rate);
        let mut start = captured_at.checked_sub(pending).unwrap_or(captured_at);
        self.mono.extend(mono);
        // The resampler hands out each sample this much later than it took it.
        let delay = duration(resampler.output_delay(), SAMPLE_RATE);
        let mut taken = 0;
        let out_frames = self.resampled.len();
        while self.mono.len() - taken >= self.chunk {
            let input = &self.mono[taken..taken + self.chunk];
            let input = InterleavedSlice::new(input, MICROPHONE_CHANNELS, self.chunk)?;
            let mut output = InterleavedSlice::new_mut(
                &mut self.resampled[..],
                MICROPHONE_CHANNELS,
                out_frames,
            )?;
            let (_, produced) = resampler.process_into_buffer(&input, &mut output, None)?;
            let at = start.checked_sub(delay).unwrap_or(start);
            self.encoder
                .push(&self.resampled[..produced], at, &mut packet)?;
            taken += self.chunk;
            start += duration(self.chunk, self.device_rate);
        }
        self.mono.drain(..taken);
        Ok(())
    }

    /// Forgets what was taken so far, so a capture that starts again after a pause sends
    /// nothing from before it.
    pub fn reset(&mut self) -> Result<(), AudioError> {
        self.mono.clear();
        if let Some(resampler) = self.resampler.as_mut() {
            resampler.reset();
        }
        self.encoder.reset()
    }
}

fn duration(frames: usize, rate: u32) -> Duration {
    Duration::from_micros(frames_us(frames, rate))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::{FRAME_SAMPLES, Playout};

    /// A 440 Hz tone from a stereo device at `rate`, captured in 7 ms blocks, through the
    /// microphone's packets and a playout to a 48 kHz mono device.
    fn round_trip(rate: u32) -> (Vec<Instant>, Vec<f32>, Instant) {
        let mut capture = Capture::new(rate, 2).unwrap();
        let start = Instant::now();
        let block = rate as usize * 7 / 1000;
        let mut packets = Vec::new();
        for index in 0..200usize {
            let samples: Vec<f32> = (index * block..(index + 1) * block)
                .flat_map(|n| {
                    let value =
                        0.5 * (2.0 * std::f32::consts::PI * 440.0 * n as f32 / rate as f32).sin();
                    [value, value]
                })
                .collect();
            let at = start + duration(index * block, rate);
            capture
                .push(&samples, at, |data, captured| {
                    packets.push((data.to_vec(), captured));
                })
                .unwrap();
        }
        let mut playout = Playout::new(MICROPHONE_CHANNELS, SAMPLE_RATE, 1).unwrap();
        let mut out = Vec::new();
        let mut block = vec![0.0; FRAME_SAMPLES];
        for (seq, (data, _)) in packets.iter().enumerate() {
            playout.push(seq as u32, data, None, seq as u64 * 10_000);
            playout.pull(&mut block, seq as u64 * 10_000, 0);
            out.extend_from_slice(&block);
        }
        let times = packets.into_iter().map(|(_, at)| at).collect();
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

    #[test]
    fn a_device_at_any_rate_becomes_mono_speech_at_48_khz() {
        for rate in [44_100, 48_000, 16_000] {
            let (times, out, start) = round_trip(rate);
            // 1.4 s of sound, less what the resampler still holds.
            assert!(
                (138..=140).contains(&times.len()),
                "{rate}: {}",
                times.len()
            );
            let pitch = frequency(&out);
            assert!((pitch - 440.0).abs() < 3.0, "{rate}: {pitch} Hz");
            // Each packet is timed from its first sample's capture, give or take the
            // resampler's delay.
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
    }
}
