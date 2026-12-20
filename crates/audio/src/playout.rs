//! Opus packets from the network back to samples for a device that runs on its own clock.
//!
//! Packets arrive with jitter, sometimes out of order or not at all, and the sender's sample clock
//! drifts from the device's by tens of parts per million. The playout keeps just enough sound
//! queued that the device never runs dry, and steers that amount towards a small margin by
//! playing a fraction of a percent faster or slower through the resampler that also converts to
//! the device's rate. That one loop absorbs jitter and follows the sender's clock. A packet that
//! never comes is concealed by Opus; a device that runs dry gets concealment too and keeps the
//! packet's place, so the queue grows by what the network's jitter needed.
//!
//! What the loop watches is the sound queued as each packet arrives, less the time since the
//! device last took any: the device plays continuously, so that is how much is left at the
//! queue's lowest point, just before the packet lands. Sampled at the device's reads instead, the
//! level would jump by a packet whenever the clocks' drift carried arrivals past a read, and a
//! loop chasing it would run the device dry once each time.

use std::collections::{BTreeMap, VecDeque};

use deskstream_proto::audio::{FRAME_SAMPLES, SAMPLE_RATE};
use hdrhistogram::Histogram;
use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Adjustable, Async, Resampler};

use crate::{AudioError, frames_us, opus_channels};

const FRAME_US: u64 = 10_000;
/// What the queue should still hold at its lowest, unless the playout keeps more.
pub const MARGIN_US: i64 = 3_000;
/// Opus's look-ahead in restricted low-delay mode: each packet's first sample comes out of the
/// decoder this many samples into its sound.
const CODEC_DELAY_SAMPLES: u64 = SAMPLE_RATE as u64 / 400;
/// How long the lowest point is remembered, as windows of [`WINDOW_US`]. A late packet every few
/// seconds is remembered between them, rather than the queue shrinking until it underruns again.
/// A window without arrivals changes nothing.
const WINDOW_US: u64 = 500_000;
const WINDOWS_REMEMBERED: usize = 4;
/// The first window after playing starts, which finds where the queue's low point landed.
const SETTLE_US: u64 = 100_000;
/// The speed change closes the gap to the margin over about this long.
const CORRECTION_US: f64 = 3_000_000.0;
/// The most the speed changes: 0.3% is about five cents of pitch, and clocks differ by far
/// less.
const MAX_SKEW: f64 = 0.003;
/// Sound queued past the target by more than this is cut instead of played faster, as after
/// the network held packets back and then delivered them at once.
const CATCH_UP_US: i64 = 80_000;
/// How long a cut in the sound fades from what came before it to what comes after.
const FADE_US: u64 = 2_000;
/// Concealment in a row before playing stops, when the sender has stopped sending.
const STALL_FRAMES: usize = 6;
/// A packet this far ahead of the one due starts the stream again: the sender skipped sound,
/// as it does while muted.
const RESTART_AHEAD: u64 = 50;
/// How far sound may be delayed to match the video.
const MAX_SYNC_US: i64 = 150_000;

struct Queued {
    data: Vec<u8>,
    captured_us: Option<i64>,
}

/// What a playout has done, for the stats overlay and the session summary.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PlayoutStats {
    /// From capture on the sender to the device playing the sound, over the last window.
    pub latency_us: Option<u64>,
    /// The least sound left queued over the remembered windows; negative when packets came
    /// after the device needed them.
    pub queued_us: i64,
    /// The speed change following the sender's clock, in parts per million; positive plays
    /// slower.
    pub skew_ppm: f64,
    pub received: u64,
    /// Packets that never came in time and were made up by the decoder.
    pub concealed: u64,
    /// Packets that came after their sound had been made up, and duplicates.
    pub late: u64,
    /// Times the device ran dry.
    pub underruns: u64,
    /// Sound cut to catch up after a burst, in microseconds.
    pub dropped_us: u64,
}

struct Window {
    started_us: u64,
    min_queued_us: Option<i64>,
    latency_sum_us: i64,
    latency_count: i64,
}

pub struct Playout {
    decoder: opus::Decoder,
    channels: usize,
    device_rate: u32,
    device_channels: usize,
    resampler: Async<f32>,
    /// While bypassing, the start of resampled holds this many delayed PCM frames.
    direct_tail: Option<usize>,
    packets: BTreeMap<u64, Queued>,
    /// The sequence number unwrapped packets are counted from.
    anchor: Option<u64>,
    /// The packet the device needs next, while there is a stream.
    next: Option<u64>,
    playing: bool,
    /// Whether the first window since playing started has cut the queue to its target.
    settled: bool,
    /// Concealed frames in a row with nothing queued.
    starved: usize,
    decoded: Vec<f32>,
    resampled: Vec<f32>,
    /// Sound at the device's rate and channels, interleaved, ready for the device.
    pcm: VecDeque<f32>,
    /// Device frames ever put in `pcm` and taken from it.
    written: u64,
    read: u64,
    /// When the device last took sound.
    last_pull_us: Option<u64>,
    /// When the last packet in order came.
    arrived_us: u64,
    /// The device frame at which a packet's first sample plays, and when it was captured.
    marks: VecDeque<(u64, i64)>,
    window: Option<Window>,
    minima: VecDeque<i64>,
    /// The latency to hold sound back to, so it plays with the picture.
    sync_to_us: Option<u64>,
    /// The latency sound would have with only the margin queued, as last measured.
    at_margin_us: Option<i64>,
    /// What the queue should still hold at its lowest.
    margin_us: i64,
    stats: PlayoutStats,
    latency: Histogram<u32>,
}

impl Playout {
    /// A playout for a stream of `channels` at [`SAMPLE_RATE`], to a device at `device_rate`
    /// with `device_channels`.
    pub fn new(
        channels: usize,
        device_rate: u32,
        device_channels: usize,
    ) -> Result<Self, AudioError> {
        if device_channels == 0 {
            return Err(AudioError::Channels(0));
        }
        let decoder = opus::Decoder::new(SAMPLE_RATE, opus_channels(channels)?)?;
        let resampler = resampler(channels, device_rate)?;
        let resampled = vec![0.0; resampler.output_frames_max() * channels];
        Ok(Self {
            decoder,
            channels,
            device_rate,
            device_channels,
            resampler,
            direct_tail: None,
            packets: BTreeMap::new(),
            anchor: None,
            next: None,
            playing: false,
            settled: false,
            starved: 0,
            decoded: vec![0.0; FRAME_SAMPLES * channels],
            resampled,
            pcm: VecDeque::new(),
            written: 0,
            read: 0,
            last_pull_us: None,
            arrived_us: 0,
            marks: VecDeque::new(),
            window: None,
            minima: VecDeque::new(),
            sync_to_us: None,
            at_margin_us: None,
            margin_us: MARGIN_US,
            stats: PlayoutStats::default(),
            latency: Histogram::new_with_bounds(1, 10_000_000, 2)
                .unwrap_or_else(|error| unreachable!("constant bounds are valid: {error}")),
        })
    }

    /// Keeps `margin_us` queued at the lowest instead of [`MARGIN_US`]: more delay, for a
    /// network whose packets come less evenly.
    pub fn with_margin(mut self, margin_us: i64) -> Self {
        self.margin_us = margin_us;
        self
    }

    /// Takes a packet arriving at `now_us`. `captured_us` is when its first sample was
    /// captured, when the sender's clock is related to this one.
    pub fn push(&mut self, seq: u32, data: Vec<u8>, captured_us: Option<i64>, now_us: u64) {
        self.stats.received += 1;
        let seq = self.unwrap(seq);
        let in_order = self
            .packets
            .keys()
            .next_back()
            .is_none_or(|&last| seq > last);
        if in_order {
            self.arrived_us = now_us;
        }
        if let (true, true, Some(pulled_us)) = (self.playing, in_order, self.last_pull_us) {
            let left = self.queued_us() as i64 - now_us.saturating_sub(pulled_us) as i64;
            let window = self.window(now_us);
            window.min_queued_us = Some(window.min_queued_us.map_or(left, |min| min.min(left)));
        }
        if let Some(next) = self.next {
            if seq < next {
                self.stats.late += 1;
                return;
            }
            if seq >= next + RESTART_AHEAD {
                self.stop();
            }
        }
        if self.packets.contains_key(&seq) {
            self.stats.late += 1;
            return;
        }
        self.packets.insert(seq, Queued { data, captured_us });
        if self.next.is_none() {
            self.next = self.packets.keys().next().copied();
        }
    }

    /// Fills `out`, interleaved for the device, as the device takes it at `now_us`, to play
    /// `delay_us` later.
    pub fn pull(&mut self, out: &mut [f32], now_us: u64, delay_us: u64) {
        let frames = out.len() / self.device_channels;
        self.last_pull_us = Some(now_us);
        if !self.playing {
            // Playing starts once the queue's low point, just before the next packet lands, would
            // be a packet over the target, and skips what it would be over that. The packet is
            // headroom for a next packet that comes later than its cadence; the first window
            // measures the low point and cuts what is left. Without that, where packets land
            // between the device's reads would leave up to a packet more, for the speed change
            // to take off over seconds. A restart already knows how far the picture holds sound
            // back, and starts there the same way.
            let low_us = self.low_ahead_us(now_us) - frames_us(frames, self.device_rate) as i64;
            let start_us = self.margin_us + self.sync_extra() + FRAME_US as i64;
            if low_us >= start_us {
                self.playing = true;
                let excess_us = (low_us - start_us).unsigned_abs();
                tracing::debug!(excess_us, "the playout started");
                self.cut(excess_us);
            } else {
                out.fill(0.0);
                return;
            }
        }
        while self.pcm.len() < frames * self.device_channels && self.playing {
            self.produce();
        }
        let available = (self.pcm.len() / self.device_channels).min(frames);
        for (slot, sample) in out
            .iter_mut()
            .zip(self.pcm.drain(..available * self.device_channels))
        {
            *slot = sample;
        }
        out[available * self.device_channels..].fill(0.0);
        self.measure(now_us, delay_us, available);
        self.read += available as u64;
        if self.playing {
            self.steer(now_us);
        }
    }

    /// Whether sound is playing, rather than silence while enough queues to start.
    pub fn playing(&self) -> bool {
        self.playing
    }

    /// Plays to a different device from now on, starting again as [`Playout::stop`] does.
    pub fn set_device(
        &mut self,
        device_rate: u32,
        device_channels: usize,
    ) -> Result<(), AudioError> {
        if device_channels == 0 {
            return Err(AudioError::Channels(0));
        }
        if (device_rate, device_channels) == (self.device_rate, self.device_channels) {
            self.stop();
            return Ok(());
        }
        let resampler = resampler(self.channels, device_rate)?;
        self.stop();
        self.resampled = vec![0.0; resampler.output_frames_max() * self.channels];
        self.resampler = resampler;
        self.device_rate = device_rate;
        self.device_channels = device_channels;
        Ok(())
    }

    /// Holds the sound back until it trails its capture by `latency_us`, so it plays with a
    /// picture that takes that long; None plays it as early as the network allows. Sound never
    /// plays earlier than that for the picture's sake.
    pub fn sync_to(&mut self, latency_us: Option<u64>) {
        self.sync_to_us = latency_us;
    }

    pub fn stats(&self) -> PlayoutStats {
        self.stats
    }

    /// The latency of every packet played so far, for a session summary.
    pub fn latency(&self) -> &Histogram<u32> {
        &self.latency
    }

    /// Sequence numbers wrap; the playout counts them on from the first it saw.
    fn unwrap(&mut self, seq: u32) -> u64 {
        let anchor = *self.anchor.get_or_insert((1 << 32) + u64::from(seq));
        let delta = i64::from(seq.wrapping_sub(anchor as u32) as i32);
        let unwrapped = anchor.saturating_add_signed(delta);
        if unwrapped > anchor {
            self.anchor = Some(unwrapped);
        }
        unwrapped
    }

    fn queued_packets_us(&self) -> u64 {
        match (self.next, self.packets.keys().next_back()) {
            (Some(next), Some(&last)) if last >= next => (last - next + 1) * FRAME_US,
            _ => 0,
        }
    }

    fn queued_us(&self) -> u64 {
        let pcm = frames_us(self.pcm.len() / self.device_channels, self.device_rate);
        pcm + self.queued_packets_us()
    }

    /// Decodes the next packet, or makes up its sound, into `pcm`.
    fn produce(&mut self) {
        let Some(next) = self.next else {
            self.stop();
            return;
        };
        let codec_delay =
            CODEC_DELAY_SAMPLES * u64::from(self.device_rate) / u64::from(SAMPLE_RATE);
        let mark = self.written + self.resampler.output_delay() as u64 + codec_delay;
        let decoded = match self.packets.remove(&next) {
            Some(packet) => {
                self.starved = 0;
                self.next = Some(next + 1);
                if let Some(captured_us) = packet.captured_us {
                    self.marks.push_back((mark, captured_us));
                }
                self.decoder
                    .decode_float(&packet.data, &mut self.decoded, false)
                    .ok()
            }
            None if self.packets.is_empty() => {
                // Nothing to play yet: make sound up and keep the packet's place, so the queue
                // grows by however late it turns out to be.
                if self.starved == 0 {
                    self.stats.underruns += 1;
                }
                self.starved += 1;
                if self.starved > STALL_FRAMES {
                    self.stop();
                    return;
                }
                None
            }
            None => {
                // Later packets are here, so this one is lost or too late to wait for.
                self.stats.concealed += 1;
                self.next = Some(next + 1);
                if self.starved > 0 {
                    // A frame made up while waiting already stands in for it.
                    self.starved -= 1;
                    return;
                }
                None
            }
        };
        if decoded.is_none() {
            // An empty packet asks Opus to conceal one frame.
            if self
                .decoder
                .decode_float(&[], &mut self.decoded, false)
                .is_err()
            {
                self.decoded.fill(0.0);
            }
        }
        self.resample();
    }

    fn filter(&mut self) -> usize {
        let frames_out = self.resampled.len() / self.channels;
        match (
            InterleavedSlice::new(&self.decoded[..], self.channels, FRAME_SAMPLES),
            InterleavedSlice::new_mut(&mut self.resampled[..], self.channels, frames_out),
        ) {
            (Ok(input), Ok(mut output)) => self
                .resampler
                .process_into_buffer(&input, &mut output, None)
                .map_or(0, |(_, produced)| produced),
            _ => 0,
        }
    }

    fn resample(&mut self) {
        let channels = self.channels;
        if let Some(tail) = self.direct_tail {
            let split = self.decoded.len() - tail * channels;
            for frame in self.resampled[..tail * channels]
                .chunks_exact(channels)
                .chain(self.decoded[..split].chunks_exact(channels))
            {
                push_frame(&mut self.pcm, frame, self.device_channels);
            }
            self.resampled[..tail * channels].copy_from_slice(&self.decoded[split..]);
            self.written += FRAME_SAMPLES as u64;
            return;
        }

        let produced = self.filter();
        if self.device_rate == SAMPLE_RATE && self.stats.skew_ppm.abs() < 1.0 && produced != 0 {
            // Finish the ratio ramp through the filter, then fade its fractional phase
            // into integer samples. A fresh filter holds back a few extra samples on
            // its first call in addition to the sinc group delay. Rubato advances
            // the input index once before emitting the first sample.
            self.resampler.reset();
            let tail = self.resampler.output_delay() + FRAME_SAMPLES
                - self.resampler.output_frames_next()
                - 1;
            let fade = (FADE_US * u64::from(SAMPLE_RATE) / 1_000_000) as usize;
            for i in 0..fade {
                let weight = (i + 1) as f32 / fade as f32;
                for channel in 0..channels {
                    let out = &mut self.resampled[(produced - fade + i) * channels + channel];
                    let input =
                        self.decoded[(FRAME_SAMPLES - tail - fade + i) * channels + channel];
                    *out += weight * (input - *out);
                }
            }
            self.direct_tail = Some(tail);
        }
        for frame in self.resampled[..produced * channels].chunks_exact(channels) {
            push_frame(&mut self.pcm, frame, self.device_channels);
        }
        self.written += produced as u64;
        if let Some(tail) = self.direct_tail {
            self.resampled[..tail * channels]
                .copy_from_slice(&self.decoded[(FRAME_SAMPLES - tail) * channels..]);
        }
    }

    fn set_skew(&mut self, skew: f64) {
        self.stats.skew_ppm = skew * 1e6;
        if self.direct_tail.is_some() {
            if self.stats.skew_ppm.abs() < 1.0 {
                return;
            }
            // Prime the reset filter with the preceding packet before decode overwrites it.
            self.filter();
            self.direct_tail = None;
        }
        // The ratio is within the bounds the resampler was made with.
        let _ = self.resampler.set_resample_ratio_relative(1.0 + skew, true);
    }

    /// Records the latency of each packet whose first sample is among the `frames` the device
    /// took at `now_us` to play `delay_us` later.
    fn measure(&mut self, now_us: u64, delay_us: u64, frames: usize) {
        let plays_at_us = now_us + delay_us;
        let end = self.read + frames as u64;
        while let Some(&(frame, captured_us)) = self.marks.front() {
            if frame >= end {
                break;
            }
            self.marks.pop_front();
            if frame < self.read {
                continue;
            }
            let plays_us = plays_at_us + frames_us((frame - self.read) as usize, self.device_rate);
            let latency = plays_us as i64 - captured_us;
            if latency > 0 {
                self.latency.saturating_record(latency as u64);
                let window = self.window(now_us);
                window.latency_sum_us += latency;
                window.latency_count += 1;
            }
        }
    }

    fn window(&mut self, now_us: u64) -> &mut Window {
        self.window.get_or_insert(Window {
            started_us: now_us,
            min_queued_us: None,
            latency_sum_us: 0,
            latency_count: 0,
        })
    }

    /// Follows the lowest point of the queue, once a window, with the speed of play.
    fn steer(&mut self, now_us: u64) {
        let length = if self.settled { WINDOW_US } else { SETTLE_US };
        if self.window(now_us).started_us + length > now_us {
            return;
        }
        let Some(window) = self.window.take() else {
            return;
        };
        let latency = (window.latency_count > 0)
            .then(|| (window.latency_sum_us / window.latency_count) as u64);
        self.stats.latency_us = latency.or(self.stats.latency_us);
        let Some(window_min) = window.min_queued_us else {
            return;
        };
        if self.minima.len() == WINDOWS_REMEMBERED {
            self.minima.pop_front();
        }
        self.minima.push_back(window_min);
        let mut lowest = self.minima.iter().copied().min().unwrap_or(window_min);
        // Sound plays at least as late as the picture: the latency it would have with only the
        // margin left, raised to the picture's.
        if let Some(latency) = latency {
            self.at_margin_us = Some(latency as i64 - (lowest - self.margin_us));
        }
        let target = self.margin_us + self.sync_extra();
        // A packet overdue right now leaves less queued than the window saw, so a cut waits for
        // the next window.
        let in_step = self.low_ahead_us(now_us) >= lowest;
        if !self.settled && in_step {
            self.settled = true;
            if lowest > target {
                tracing::debug!(excess_us = lowest - target, "the playout settled");
                self.cut((lowest - target).unsigned_abs());
                self.minima.clear();
                lowest = target;
            }
        }
        if in_step && lowest > target + CATCH_UP_US {
            let excess_us = (lowest - target).unsigned_abs();
            tracing::debug!(excess_us, "the playout caught up");
            self.stats.dropped_us += self.cut(excess_us);
            self.minima.clear();
            lowest = target;
        }
        let error = (lowest - target) as f64;
        let skew = (-error / CORRECTION_US).clamp(-MAX_SKEW, MAX_SKEW);
        self.set_skew(skew);
        self.stats.queued_us = lowest;
        tracing::debug!(
            latency_us = latency,
            window_min_us = window_min,
            lowest_us = lowest,
            skew_ppm = self.stats.skew_ppm,
            underruns = self.stats.underruns,
            concealed = self.stats.concealed,
            "playout window"
        );
    }

    /// What will be queued just before the next packet lands, expected a packet after the last
    /// one, or a whole packet from now once it is overdue.
    fn low_ahead_us(&self, now_us: u64) -> i64 {
        let since_us = now_us.saturating_sub(self.arrived_us);
        let until_next_us = if since_us < FRAME_US {
            FRAME_US - since_us
        } else {
            FRAME_US
        };
        self.queued_us() as i64 - until_next_us as i64
    }

    /// How much later than the margin alone needs sound plays, to meet the picture.
    fn sync_extra(&self) -> i64 {
        match (self.sync_to_us, self.at_margin_us) {
            (Some(sync_to), Some(at_margin)) => (sync_to as i64 - at_margin).clamp(0, MAX_SYNC_US),
            _ => 0,
        }
    }

    /// Plays `excess_us` less of what is queued, fading across the cut so it does not click, and
    /// returns how much it cut. Every packet is decoded, so the decoder's state follows the
    /// stream.
    fn cut(&mut self, excess_us: u64) -> u64 {
        let channels = self.device_channels;
        let rate = u64::from(self.device_rate);
        let mut skip = (excess_us * rate / 1_000_000) as usize;
        let mut fade = (FADE_US * rate / 1_000_000) as usize;
        while self.pcm.len() < (skip + fade) * channels && !self.packets.is_empty() {
            self.produce();
        }
        let frames = self.pcm.len() / channels;
        skip = skip.min(frames);
        fade = fade.min(frames - skip);
        // Backwards, so a cut shorter than the fade reads each sample before it is blended.
        for index in (0..fade * channels).rev() {
            let weight = (index / channels + 1) as f32 / (fade + 1) as f32;
            let after = skip * channels + index;
            self.pcm[after] = self.pcm[index] * (1.0 - weight) + self.pcm[after] * weight;
        }
        self.pcm.drain(..skip * channels);
        // The device never takes the frames cut, so their marks pass unmeasured.
        self.read += skip as u64;
        frames_us(skip, self.device_rate)
    }

    /// Forgets what is queued and plays silence until enough packets queue again, as at the
    /// start. For a pause the sender announced, such as a mute, so the last sound is not made up.
    pub fn stop(&mut self) {
        self.playing = false;
        self.settled = false;
        self.starved = 0;
        self.next = None;
        self.packets.clear();
        self.marks.clear();
        self.window = None;
        self.minima.clear();
        self.last_pull_us = None;
        self.read += (self.pcm.len() / self.device_channels) as u64;
        self.pcm.clear();
        // Concealment fades out on its own; the next stream starts clean.
        let _ = self.decoder.reset_state();
        self.resampler.reset();
        self.direct_tail = None;
        self.stats.skew_ppm = 0.0;
    }
}

/// Converts from the stream's rate to the device's, a fraction of a percent faster or slower
/// as the playout steers.
fn resampler(channels: usize, device_rate: u32) -> Result<Async<f32>, AudioError> {
    crate::resampler(
        SAMPLE_RATE,
        device_rate,
        1.0 + MAX_SKEW * 2.0,
        FRAME_SAMPLES,
        channels,
    )
}

/// Appends one frame of the stream to the device's channels: stereo folds to mono, and a stream
/// fills the first channels of a device with more.
fn push_frame(pcm: &mut VecDeque<f32>, frame: &[f32], device_channels: usize) {
    match (frame, device_channels) {
        ([left, right], 1) => pcm.push_back((left + right) / 2.0),
        ([mono], _) => {
            for channel in 0..device_channels {
                pcm.push_back(if channel < 2 { *mono } else { 0.0 });
            }
        }
        (frame, _) => {
            for channel in 0..device_channels {
                pcm.push_back(frame.get(channel).copied().unwrap_or(0.0));
            }
        }
    }
}

#[cfg(test)]
mod tests;
