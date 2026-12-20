#![allow(clippy::unwrap_used)]

use std::time::{Duration, Instant};

use super::*;
use crate::Encoder;

/// A sender and a device on their own clocks, run on a virtual one in microseconds.
struct Sim {
    encoder: Encoder,
    playout: Playout,
    device_rate: u32,
    device_channels: usize,
    /// The sender's clock runs this much fast, in parts per million of the device's.
    sender_ppm: f64,
    /// The network's delay for each packet, by sequence number.
    delay_us: Box<dyn FnMut(u32) -> Option<u64>>,
    /// How far ahead of a pull its sound plays: the device's own buffer.
    device_us: u64,
    period_frames: usize,
    epoch: Instant,
    now_us: u64,
    sent: u32,
    /// The level of the tone the sender sends, by sample.
    level: fn(u64) -> f64,
    samples_sent: u64,
    next_send_us: f64,
    next_pull_us: f64,
    in_flight: Vec<(u64, u32, Vec<u8>, i64)>,
    /// Every sample the device played, interleaved.
    played: Vec<f32>,
}

/// Not a whole number of cycles in any run of packets shorter than a second, so sound skipped
/// mid-stream breaks the tone's phase.
const TONE_HZ: f64 = 443.0;

impl Sim {
    fn new(device_rate: u32, device_channels: usize) -> Self {
        Self {
            encoder: Encoder::new(2, 128_000).unwrap(),
            playout: Playout::new(2, device_rate, device_channels).unwrap(),
            device_rate,
            device_channels,
            sender_ppm: 0.0,
            delay_us: Box::new(|_| Some(2_000)),
            device_us: 10_000,
            period_frames: device_rate as usize / 100,
            epoch: Instant::now(),
            now_us: 0,
            sent: 0,
            level: |_| 0.5,
            samples_sent: 0,
            next_send_us: 0.0,
            next_pull_us: 5_000.0,
            in_flight: Vec::new(),
            played: Vec::new(),
        }
    }

    fn run(&mut self, seconds: f64) {
        let end = self.now_us + (seconds * 1e6) as u64;
        let send_interval = FRAME_US as f64 / (1.0 + self.sender_ppm / 1e6);
        let pull_interval = self.period_frames as f64 * 1e6 / f64::from(self.device_rate);
        while self.now_us < end {
            let arrival = self.in_flight.iter().map(|packet| packet.0).min();
            let next = [
                Some(self.next_send_us as u64),
                Some(self.next_pull_us as u64),
                arrival,
            ]
            .into_iter()
            .flatten()
            .min()
            .unwrap();
            self.now_us = next;
            if self.next_send_us as u64 == next {
                self.send();
                self.next_send_us += send_interval;
            }
            if let Some(index) = self.in_flight.iter().position(|packet| packet.0 == next) {
                let (_, seq, data, captured) = self.in_flight.swap_remove(index);
                self.playout.push(seq, data, Some(captured), next);
            }
            if self.next_pull_us as u64 == next {
                let mut out = vec![0.0; self.period_frames * self.device_channels];
                self.playout.pull(&mut out, next, self.device_us);
                self.played.extend_from_slice(&out);
                self.next_pull_us += pull_interval;
            }
        }
    }

    fn send(&mut self) {
        let mut samples = Vec::with_capacity(FRAME_SAMPLES * 2);
        for _ in 0..FRAME_SAMPLES {
            let value = self.source(self.samples_sent as f64) as f32;
            samples.extend_from_slice(&[value, value]);
            self.samples_sent += 1;
        }
        let captured = self.now_us;
        let at = self.epoch + Duration::from_micros(captured);
        let mut packets = Vec::new();
        self.encoder
            .push(&samples, at, |data, _| packets.push(data.to_vec()))
            .unwrap();
        for data in packets {
            let seq = self.sent;
            self.sent = self.sent.wrapping_add(1);
            if let Some(delay) = (self.delay_us)(seq) {
                self.in_flight
                    .push((self.now_us + delay, seq, data, captured as i64));
            }
        }
    }

    /// The sound sent, at `sample` (in samples at [`SAMPLE_RATE`]) from the start.
    fn source(&self, sample: f64) -> f64 {
        let level = (self.level)(sample.max(0.0) as u64);
        level * (sample / f64::from(SAMPLE_RATE) * TONE_HZ * std::f64::consts::TAU).sin()
    }

    /// Sign changes per second in the first channel of the last `seconds` played.
    fn crossings_per_second(&self, seconds: f64) -> f64 {
        let frames = (seconds * f64::from(self.device_rate)) as usize;
        let left: Vec<f32> = self
            .played
            .chunks_exact(self.device_channels)
            .map(|frame| frame[0])
            .collect();
        let tail = &left[left.len() - frames..];
        let crossings = tail
            .windows(2)
            .filter(|pair| (pair[0] < 0.0) != (pair[1] < 0.0))
            .count();
        crossings as f64 / seconds
    }
}

/// The latency every packet played with, in milliseconds: median and highest.
fn latency_ms(playout: &Playout) -> (f64, f64) {
    let latency = playout.latency();
    (
        latency.value_at_quantile(0.5) as f64 / 1e3,
        latency.max() as f64 / 1e3,
    )
}

#[test]
fn a_steady_stream_plays_whole_with_little_queued() {
    let mut sim = Sim::new(48_000, 2);
    sim.run(5.0);
    let stats = sim.playout.stats();
    assert_eq!(stats.concealed, 0);
    assert_eq!(stats.late, 0);
    assert!(stats.queued_us <= 8_000, "{stats:?}");
    assert!(stats.skew_ppm.abs() < 200.0, "{stats:?}");
    let latency = stats.latency_us.unwrap();
    // 2 ms of network and 10 ms in the device; the rest is the queue and the resampler.
    assert!((12_000..30_000).contains(&latency), "{stats:?}");
    let crossings = sim.crossings_per_second(1.0);
    assert!((crossings - 2.0 * TONE_HZ).abs() < 4.0, "{crossings}");
}

#[test]
fn the_playout_follows_a_sender_clock_that_runs_fast_or_slow() {
    for ppm in [1_000.0, -1_000.0] {
        let mut sim = Sim::new(48_000, 2);
        sim.sender_ppm = ppm;
        // A thousandth fast or slow moves 30 ms in 30 s, which the queue must not take up.
        sim.run(5.0);
        let settled = sim.playout.stats();
        sim.run(25.0);
        let stats = sim.playout.stats();
        assert_eq!(stats.underruns, settled.underruns, "{ppm} ppm: {stats:?}");
        assert_eq!(stats.dropped_us, settled.dropped_us, "{ppm} ppm: {stats:?}");
        let (_, worst) = latency_ms(&sim.playout);
        assert!(worst < 40.0, "{ppm} ppm: up to {worst} ms");
        // Over the run the device plays the sender's sound at the sender's speed: the tone
        // comes out a thousandth sharp or flat.
        let crossings = sim.crossings_per_second(20.0);
        let expected = 2.0 * TONE_HZ * (1.0 + ppm / 1e6);
        assert!(
            (crossings - expected).abs() < 0.3,
            "{ppm} ppm: {crossings} crossings a second, expected {expected}"
        );
    }
}

#[test]
fn jitter_grows_the_queue_until_it_stops_running_dry() {
    let mut sim = Sim::new(48_000, 2);
    // Up to 15 ms late, from a fixed sequence so the test repeats.
    let mut state = 12_345u32;
    sim.delay_us = Box::new(move |_| {
        state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        Some(1_000 + u64::from(state >> 16) % 15_000)
    });
    sim.run(10.0);
    let settled = sim.playout.stats();
    sim.run(20.0);
    let stats = sim.playout.stats();
    assert!(
        stats.underruns - settled.underruns <= 2,
        "{settled:?} then {stats:?}"
    );
    let (median, _) = latency_ms(&sim.playout);
    assert!(median < 50.0, "{median} ms {stats:?}");
}

#[test]
fn lost_packets_are_concealed_and_late_ones_dropped() {
    let mut sim = Sim::new(48_000, 2);
    sim.delay_us = Box::new(|seq| match seq % 50 {
        // Lost, alone and two in a row.
        10 | 20 | 21 => None,
        // So late its sound has long been made up.
        30 => Some(200_000),
        _ => Some(2_000),
    });
    sim.run(5.0);
    let stats = sim.playout.stats();
    // Thirty lost and ten late in 500 packets, less the last late one still on its way.
    assert!((39..=40).contains(&stats.concealed), "{stats:?}");
    assert!((9..=10).contains(&stats.late), "{stats:?}");
    // With the queue at its margin a loss shows first as the device running dry. The sound made
    // up then stands in for the lost packet, so the queue does not grow with every loss.
    assert!(stats.underruns <= stats.concealed, "{stats:?}");
    // A loss in the first window looks like a late packet there, so the start's headroom stays.
    let (_, worst) = latency_ms(&sim.playout);
    assert!(worst < 45.0, "up to {worst} ms {stats:?}");
}

#[test]
fn a_device_at_another_rate_and_layout_gets_the_same_sound() {
    for (rate, channels) in [(44_100, 2), (96_000, 6), (48_000, 1)] {
        let mut sim = Sim::new(rate, channels);
        sim.run(3.0);
        let crossings = sim.crossings_per_second(1.0);
        assert!(
            (crossings - 2.0 * TONE_HZ).abs() < 4.0,
            "{rate} Hz × {channels}: {crossings}"
        );
        if channels == 6 {
            let rear = sim
                .played
                .as_chunks::<6>()
                .0
                .iter()
                .map(|frame| frame[4].abs())
                .sum::<f32>();
            assert_eq!(rear, 0.0, "stereo fills the front channels only");
        }
    }
}

#[test]
fn a_sender_that_stops_and_skips_ahead_starts_again() {
    let mut sim = Sim::new(48_000, 2);
    sim.run(2.0);
    // Muted for half a second: the sender keeps counting but sends nothing.
    sim.delay_us = Box::new(|_| None);
    sim.run(0.5);
    let tail = &sim.played[sim.played.len() - 4_800..];
    assert!(
        tail.iter().all(|&sample| sample == 0.0),
        "silence once stalled"
    );
    sim.delay_us = Box::new(|_| Some(2_000));
    sim.run(2.0);
    let crossings = sim.crossings_per_second(1.0);
    assert!((crossings - 2.0 * TONE_HZ).abs() < 4.0, "{crossings}");
    let latency = sim.playout.stats().latency_us.unwrap();
    assert!(latency < 30_000, "{latency}");
}

#[test]
fn sound_waits_for_a_slower_picture_but_never_runs_ahead_of_it() {
    let mut sim = Sim::new(48_000, 2);
    sim.playout.sync_to(Some(70_000));
    sim.run(15.0);
    let latency = sim.playout.stats().latency_us.unwrap();
    assert!((65_000..75_000).contains(&latency), "{latency}");

    // After a mute the sound starts again in step, not 0.3% at a time, even with a picture
    // that got slower meanwhile.
    sim.playout.stop();
    sim.playout.sync_to(Some(130_000));
    sim.run(2.0);
    let latency = sim.playout.stats().latency_us.unwrap();
    assert!(
        (125_000..135_000).contains(&latency),
        "after a stop: {latency}"
    );

    // A picture faster than the sound can be leaves the sound as early as it can be.
    sim.playout.sync_to(Some(1_000));
    sim.run(20.0);
    let latency = sim.playout.stats().latency_us.unwrap();
    assert!(latency < 30_000, "{latency}");
    assert_eq!(sim.playout.stats().concealed, 0);
}

#[test]
fn sequence_numbers_wrap() {
    let mut sim = Sim::new(48_000, 2);
    sim.sent = u32::MAX - 100;
    sim.run(3.0);
    let stats = sim.playout.stats();
    assert_eq!((stats.concealed, stats.late, stats.underruns), (0, 0, 0));
}

#[test]
fn a_new_device_picks_up_the_stream_and_a_stop_silences_it_at_once() {
    let mut sim = Sim::new(48_000, 2);
    sim.run(2.0);
    sim.playout.set_device(44_100, 1).unwrap();
    (sim.device_rate, sim.device_channels, sim.period_frames) = (44_100, 1, 441);
    sim.played.clear();
    sim.run(3.0);
    let crossings = sim.crossings_per_second(1.0);
    assert!((crossings - 2.0 * TONE_HZ).abs() < 4.0, "{crossings}");
    assert!(sim.playout.stats().received > 400, "counts carry over");

    sim.playout.stop();
    let mut out = vec![1.0; 441];
    sim.playout.pull(&mut out, sim.now_us, sim.device_us);
    assert!(out.iter().all(|&sample| sample == 0.0), "nothing made up");
}

#[test]
fn sound_starts_at_its_margin_wherever_packets_land_between_reads() {
    let mut first_median = None;
    for offset_us in (0..10_000).step_by(1_000) {
        let mut sim = Sim::new(48_000, 2);
        sim.next_pull_us = f64::from(offset_us);
        sim.run(1.0);
        let queued = sim.playout.stats().queued_us;
        assert!(
            (queued - MARGIN_US).abs() <= 500,
            "offset {offset_us}: {queued} us queued"
        );
        sim.run(3.0);
        // The first window plays with a packet of headroom, under 5% of the packets here.
        let latency = sim.playout.latency();
        let median = latency.value_at_quantile(0.5);
        let spread_us = latency.value_at_quantile(0.95) - median;
        assert!(
            spread_us < 500,
            "offset {offset_us}: p95 {spread_us} us over the median"
        );
        // Every start plays with the same latency, which the sound skipped must not shift.
        let first = *first_median.get_or_insert(median);
        assert!(
            median.abs_diff(first) < 500,
            "offset {offset_us}: median {median} us against {first}"
        );
        assert_eq!(sim.playout.stats().underruns, 0, "offset {offset_us}");
    }
}

#[test]
fn a_wider_margin_keeps_that_much_more_queued() {
    let mut lowest = Sim::new(48_000, 2);
    lowest.run(4.0);
    let mut steadier = Sim::new(48_000, 2);
    steadier.playout = Playout::new(2, 48_000, 2)
        .unwrap()
        .with_margin(MARGIN_US + 20_000);
    steadier.run(4.0);
    let (lowest, steadier) = (lowest.playout.stats(), steadier.playout.stats());
    let more_us = steadier.queued_us - lowest.queued_us;
    assert!(
        (19_000..=21_000).contains(&more_us),
        "{lowest:?} {steadier:?}"
    );
    let more_latency_us = steadier.latency_us.unwrap() as i64 - lowest.latency_us.unwrap() as i64;
    assert!(
        (19_000..=21_000).contains(&more_latency_us),
        "{lowest:?} {steadier:?}"
    );
    assert_eq!(steadier.underruns, 0);
}

#[test]
fn sound_starts_above_its_margin_when_packets_come_late() {
    // The last runs have a packet overdue just as the first window ends.
    let runs = (0..10_000)
        .step_by(1_000)
        .map(|offset| (offset, 12_345 + offset));
    for (offset_us, seed) in runs.chain([(5_000, 17_362)]) {
        let mut sim = Sim::new(48_000, 2);
        sim.next_pull_us = f64::from(offset_us);
        // As measured on the PC's link: packets come up to 4.6 ms after their 10 ms cadence.
        let mut state: u32 = seed;
        sim.delay_us = Box::new(move |_| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            Some(2_000 + u64::from(state >> 16) % 4_600)
        });
        sim.run(1.0);
        let stats = sim.playout.stats();
        assert!(
            (0..=MARGIN_US + 2_000).contains(&stats.queued_us),
            "offset {offset_us}, seed {seed}: {stats:?}"
        );
        sim.run(4.0);
        let latency = sim.playout.latency();
        let spread_us = latency.value_at_quantile(0.95) - latency.value_at_quantile(0.5);
        assert!(
            spread_us < 1_000,
            "offset {offset_us}: p95 {spread_us} us over the median"
        );
        assert_eq!(sim.playout.stats().underruns, 0, "offset {offset_us}");
    }
}

/// How far the first channel of what was played since `from` frames strays from a pure tone at
/// [`TONE_HZ`], at its worst: a sine meets `x[n-1] + x[n+1] = 2 cos(w) x[n]` at any phase and
/// level, so only a break in the tone leaves a remainder.
fn largest_break(sim: &Sim, from: usize) -> f64 {
    let two_cos = 2.0 * (std::f64::consts::TAU * TONE_HZ / f64::from(sim.device_rate)).cos();
    let left: Vec<f64> = sim.played[from * sim.device_channels..]
        .chunks_exact(sim.device_channels)
        .map(|frame| f64::from(frame[0]))
        .collect();
    left.windows(3)
        .map(|run| (run[0] + run[2] - two_cos * run[1]).abs())
        .fold(0.0, f64::max)
}

/// Runs until the playout catches up, from sound queued far over its target, and returns the
/// device frame the cut is at, give or take a read.
fn catch_up(sim: &mut Sim) -> usize {
    sim.playout.sync_to(Some(130_000));
    // A restart starts in step with the picture, which the speed change alone would take
    // seconds to reach.
    sim.run(2.0);
    sim.playout.stop();
    sim.run(3.0);
    assert!(sim.playout.stats().latency_us.unwrap() > 120_000);
    // A picture that got much faster leaves sound queued far over the target at once.
    sim.playout.sync_to(None);
    while sim.playout.stats().dropped_us == 0 {
        assert!(sim.now_us < 7_000_000, "no catch-up");
        sim.run(0.001);
    }
    sim.played.len() / sim.device_channels
}

#[test]
fn catching_up_fades_across_the_cut() {
    let mut sim = Sim::new(48_000, 2);
    let at = catch_up(&mut sim);
    sim.run(1.0);
    let stats = sim.playout.stats();
    assert!(stats.dropped_us >= 80_000, "{stats:?}");
    assert!(stats.latency_us.unwrap() < 30_000, "{stats:?}");
    // The codec alone leaves about a hundredth of this, and a cut without a fade jumps by up to
    // the tone's whole height.
    let step = largest_break(&sim, at - 4_800);
    assert!(step < 0.01, "the tone breaks by {step}");
}

#[test]
fn catching_up_plays_the_sound_after_the_cut_as_sent() {
    let mut sim = Sim::new(48_000, 2);
    // Louder and quieter every 37 ms, which the codec codes as changes from packet to packet.
    sim.level = |sample| if (sample / 1_776) % 2 == 0 { 0.5 } else { 0.08 };
    let at = catch_up(&mut sim) + 480;
    // Long enough that the last window's latency is all after the cut.
    sim.run(1.2);
    // The device plays the sound sent this many samples earlier, which steady at the target is
    // the same for every sample: about the latency, and found exactly by matching the sound.
    let played: Vec<f64> = sim.played[at * 2..(at + 14_400) * 2]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|frame| f64::from(frame[0]))
        .collect();
    let error = |behind: f64| -> Vec<(f64, f64)> {
        played
            .as_chunks::<480>()
            .0
            .iter()
            .enumerate()
            .map(|(block, samples)| {
                samples
                    .iter()
                    .enumerate()
                    .fold((0.0, 0.0), |(signal, error), (i, x)| {
                        let sent = sim.source((at + block * 480 + i) as f64 - behind);
                        (signal + sent * sent, error + (x - sent).powi(2))
                    })
            })
            .collect()
    };
    let total = |behind: &f64| error(*behind).iter().map(|block| block.1).sum::<f64>();
    let nearest = |around: f64, step: f64| {
        (-20..=20)
            .map(|steps| around + f64::from(steps) * step)
            .min_by(|a, b| total(a).total_cmp(&total(b)))
            .unwrap()
    };
    // Frame 0 was read at 5 ms and each frame plays a device's delay after its read.
    let read_us = 5_000 + sim.device_us;
    let latency_us = sim.playout.stats().latency_us.unwrap() - read_us;
    let behind = nearest(nearest(latency_us as f64 * 48e-3, 1.0), 0.05);
    // A packet skipped without decoding leaves the decoder expecting the wrong level, and the
    // packets after it play louder or quieter than sent for tens of milliseconds.
    for (block, (signal, error)) in error(behind).into_iter().enumerate() {
        let snr = 10.0 * (signal / error).log10();
        assert!(snr > 15.0, "{snr:.1} dB, {block} x 10 ms after the cut");
    }
}

#[test]
fn unity_bypasses_filter_and_drift_resumes_without_clicks() {
    let mut player = Playout::new(1, SAMPLE_RATE, 1).unwrap();
    let sample = |index: usize| (index as f32 * 0.05).sin();
    for block in 0..12 {
        let skew = if (4..8).contains(&block) { 0.002 } else { 0.0 };
        player.set_skew(skew);
        for (i, x) in player.decoded.iter_mut().enumerate() {
            *x = sample(block * FRAME_SAMPLES + i);
        }
        player.resample();
        assert_eq!(player.direct_tail.is_some(), skew == 0.0);
        if block == 2 {
            let tail = player.direct_tail.unwrap();
            assert_eq!(
                player.pcm.back(),
                Some(&sample(3 * FRAME_SAMPLES - tail - 1))
            );
        }
    }
    let largest = player
        .pcm
        .make_contiguous()
        .windows(2)
        .map(|w| (w[0] - w[1]).abs())
        .fold(0.0f32, f32::max);
    assert!(largest < 0.055, "largest jump {largest}");
}
