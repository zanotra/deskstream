//! Where each frame's time goes, from capture on the Mac to the picture on the PC's screen, for
//! the stats overlay and the summary a session ends with.

use std::collections::VecDeque;
use std::fmt;

use hdrhistogram::Histogram;
use macstream_net::FrameTiming;
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// From the time macOS stamps the frame with, when the Mac's own screen shows it, to the
    /// encoder handing it over. A frame encoded before the Mac's screen shows it counts 0 here,
    /// though the total still starts at the Mac's screen.
    Encode,
    /// Waiting on the Mac for the network to take the frame.
    Queue,
    /// From the Mac sending to the first byte arriving: the one-way trip.
    Network,
    /// From the first byte to the last: how long the frame's size takes at the link's speed.
    Transfer,
    /// Waiting on the PC for the decoder.
    Wait,
    /// Handing the frame to the GPU decoder until it returns the picture.
    Decode,
    /// Converting the picture onto the screen's buffer and presenting it. GPU decode work that
    /// was still running when the decoder returned finishes here.
    Present,
    /// From the Mac's screen showing the frame to the PC presenting it.
    Total,
}

impl Stage {
    pub const ALL: [Self; 8] = [
        Self::Encode,
        Self::Queue,
        Self::Network,
        Self::Transfer,
        Self::Wait,
        Self::Decode,
        Self::Present,
        Self::Total,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Encode => "capture+encode",
            Self::Queue => "host queue",
            Self::Network => "network",
            Self::Transfer => "transfer",
            Self::Wait => "client queue",
            Self::Decode => "decode",
            Self::Present => "draw+present",
            Self::Total => "total",
        }
    }
}

type Stages = [Option<u64>; Stage::ALL.len()];

/// What the client saw of one frame it put on screen, in microseconds on its session clock.
#[derive(Clone, Copy, Debug)]
pub struct Shown {
    pub timing: FrameTiming,
    /// When the host sent it, on this clock, once the clocks are related.
    pub sent_us: Option<i64>,
    pub keyframe: bool,
    pub decode_start_us: u64,
    pub decoded_us: u64,
    pub presented_us: u64,
}

impl Shown {
    fn stages(&self) -> Stages {
        let timing = &self.timing;
        // Times on one clock only move forward; across the two clocks, the offset estimate can
        // be off by a fraction of a round trip, which may put an arrival before its send.
        let after = |later: i64, earlier: i64| Some(later.saturating_sub(earlier).max(0) as u64);
        let captured = self
            .sent_us
            .map(|sent| sent - i64::from(timing.queue_us) - i64::from(timing.encode_us));
        [
            Some(timing.encode_us.max(0) as u64),
            Some(u64::from(timing.queue_us)),
            self.sent_us
                .and_then(|sent| after(timing.first_byte_us as i64, sent)),
            after(timing.received_us as i64, timing.first_byte_us as i64),
            after(self.decode_start_us as i64, timing.received_us as i64),
            after(self.decoded_us as i64, self.decode_start_us as i64),
            after(self.presented_us as i64, self.decoded_us as i64),
            captured.and_then(|captured| after(self.presented_us as i64, captured)),
        ]
    }
}

/// How far back the overlay looks.
const RECENT_US: u64 = 1_000_000;
/// The longest time a stage records; anything longer counts as this.
const LONGEST_US: u64 = 60_000_000;

/// Times on the client's session clock, in microseconds.
pub struct Stats {
    histograms: Vec<Histogram<u64>>,
    /// Shown frames in the last second, with their stages.
    recent: VecDeque<(u64, Stages)>,
    /// When frames reached the decoder in the last second, with the video bytes received by
    /// then, and the last arrival before that second as the baseline its bytes count from.
    recent_arrivals: VecDeque<(u64, u64)>,
    started_us: u64,
    shown: u64,
    keyframes: u64,
    /// Frame numbers that never reached the decoder.
    skipped: u64,
    /// Frames that reached the decoder but were not shown.
    not_shown: u64,
    next_number: u64,
    host_dropped: u32,
}

impl Stats {
    pub fn new(started_us: u64) -> Self {
        let histogram = || {
            Histogram::new_with_bounds(1, LONGEST_US, 3)
                .unwrap_or_else(|error| unreachable!("constant bounds are valid: {error}"))
        };
        Self {
            histograms: Stage::ALL.iter().map(|_| histogram()).collect(),
            recent: VecDeque::new(),
            recent_arrivals: VecDeque::new(),
            started_us,
            shown: 0,
            keyframes: 0,
            skipped: 0,
            not_shown: 0,
            next_number: 0,
            host_dropped: 0,
        }
    }

    /// Counts a frame reaching the decoder at `at_us`, when `video_bytes` had been received in
    /// all, and any frames skipped before it.
    pub fn arrived(&mut self, number: u64, timing: &FrameTiming, at_us: u64, video_bytes: u64) {
        let skipped = number.saturating_sub(self.next_number);
        if skipped > 0 {
            tracing::debug!(number, skipped, "frames skipped before this one");
        }
        self.skipped += skipped;
        self.next_number = self.next_number.max(number + 1);
        self.host_dropped = timing.host_dropped;
        self.recent_arrivals.push_back((at_us, video_bytes));
        while self
            .recent_arrivals
            .get(1)
            .is_some_and(|(next_us, _)| next_us + RECENT_US < at_us)
        {
            self.recent_arrivals.pop_front();
        }
    }

    /// Counts a frame that reached the decoder but will not be shown: one before a keyframe the
    /// decoder needs, one it failed, or one with nowhere to draw.
    pub fn not_shown(&mut self) {
        self.not_shown += 1;
    }

    pub fn shown(&mut self, frame: &Shown) {
        let stages = frame.stages();
        for (histogram, value) in self.histograms.iter_mut().zip(stages) {
            if let Some(value) = value {
                histogram.saturating_record(value.clamp(1, LONGEST_US));
            }
        }
        self.shown += 1;
        self.keyframes += u64::from(frame.keyframe);
        self.recent.push_back((frame.presented_us, stages));
        forget_before(&mut self.recent, frame.presented_us);
    }

    /// The overlay's text: rates and the median of each stage over the last second.
    pub fn overlay(&self, now_us: u64, round_trip_us: Option<u64>) -> String {
        let within = |at_us: u64| at_us + RECENT_US >= now_us;
        let recent: Vec<&Stages> = self
            .recent
            .iter()
            .filter(|(at_us, _)| within(*at_us))
            .map(|(_, stages)| stages)
            .collect();
        // Bytes received in the last second, idle time included: everything after the last
        // arrival before it, or after the session started.
        let received = self.recent_arrivals.back().map_or(0, |(_, bytes)| *bytes);
        let before = self
            .recent_arrivals
            .iter()
            .rev()
            .find(|(at_us, _)| !within(*at_us))
            .map_or(0, |(_, bytes)| *bytes);
        let span = now_us.saturating_sub(self.started_us).min(RECENT_US);
        let mut text = format!(
            "{} fps  {:.1} Mb/s  round trip {}\n",
            recent.len(),
            megabits(received - before, span),
            round_trip_us.map_or("-".to_owned(), |us| format!("{:.1} ms", ms(us)))
        );
        for (index, stage) in Stage::ALL.iter().enumerate() {
            let mut values: Vec<u64> = recent.iter().filter_map(|stages| stages[index]).collect();
            values.sort_unstable();
            let median = values
                .get(values.len() / 2)
                .map_or("-".to_owned(), |&us| format!("{:5.1} ms", ms(us)));
            text.push_str(&format!("{:<15}{median}\n", stage.name()));
        }
        text.push_str(&format!(
            "dropped  Mac {}  PC {}",
            self.host_dropped,
            self.dropped_by_client()
        ));
        text
    }

    /// The whole session's numbers, for a session that ended at `ended_us` having received
    /// `video_bytes`.
    pub fn summary(&self, ended_us: u64, video_bytes: u64, round_trip_us: Option<u64>) -> Summary {
        let span = ended_us.saturating_sub(self.started_us);
        let seconds = span as f64 / 1e6;
        Summary {
            seconds,
            frames_shown: self.shown,
            fps: if seconds > 0.0 {
                self.shown as f64 / seconds
            } else {
                0.0
            },
            megabits_per_second: megabits(video_bytes, span),
            keyframes: self.keyframes,
            dropped_by_host: self.host_dropped,
            dropped_by_client: self.dropped_by_client(),
            round_trip_ms: round_trip_us.map(ms),
            stages: Stage::ALL
                .iter()
                .zip(&self.histograms)
                .map(|(stage, histogram)| StageSummary {
                    stage: stage.name(),
                    samples: histogram.len(),
                    p50_ms: ms(histogram.value_at_quantile(0.5)),
                    p95_ms: ms(histogram.value_at_quantile(0.95)),
                    p99_ms: ms(histogram.value_at_quantile(0.99)),
                    max_ms: ms(histogram.max()),
                })
                .collect(),
        }
    }

    /// Frames the client never showed, whether skipped before decoding or after.
    fn dropped_by_client(&self) -> u64 {
        self.skipped + self.not_shown
    }
}

/// Drops entries older than a second before `now_us`; they arrive in order.
fn forget_before<T>(entries: &mut VecDeque<(u64, T)>, now_us: u64) {
    while entries
        .front()
        .is_some_and(|(at_us, _)| at_us + RECENT_US < now_us)
    {
        entries.pop_front();
    }
}

fn megabits(bytes: u64, span_us: u64) -> f64 {
    if span_us == 0 {
        return 0.0;
    }
    bytes as f64 * 8.0 / span_us as f64
}

fn ms(us: u64) -> f64 {
    us as f64 / 1000.0
}

#[derive(Clone, Debug, Serialize)]
pub struct Summary {
    pub seconds: f64,
    pub frames_shown: u64,
    pub fps: f64,
    pub megabits_per_second: f64,
    pub keyframes: u64,
    pub dropped_by_host: u32,
    pub dropped_by_client: u64,
    pub round_trip_ms: Option<f64>,
    pub stages: Vec<StageSummary>,
}

#[derive(Clone, Debug, Serialize)]
pub struct StageSummary {
    pub stage: &'static str,
    pub samples: u64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{} frames in {:.1} s: {:.1} fps, {:.1} Mb/s, {} keyframes, dropped {} on the Mac and {} on the PC",
            self.frames_shown,
            self.seconds,
            self.fps,
            self.megabits_per_second,
            self.keyframes,
            self.dropped_by_host,
            self.dropped_by_client
        )?;
        if let Some(round_trip) = self.round_trip_ms {
            writeln!(f, "round trip {round_trip:.2} ms")?;
        }
        writeln!(
            f,
            "{:<15}{:>9}{:>9}{:>9}{:>9}",
            "ms", "median", "p95", "p99", "max"
        )?;
        for stage in &self.stages {
            if stage.samples == 0 {
                writeln!(f, "{:<15}{:>9}", stage.stage, "-")?;
                continue;
            }
            writeln!(
                f,
                "{:<15}{:>9.2}{:>9.2}{:>9.2}{:>9.2}",
                stage.stage, stage.p50_ms, stage.p95_ms, stage.p99_ms, stage.max_ms
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown(number: u64, sent_us: Option<i64>) -> (u64, Shown) {
        let base = number * 16_667;
        let timing = FrameTiming {
            sent_us: 0,
            encode_us: 7_000,
            queue_us: 200,
            host_dropped: 0,
            first_byte_us: base + 500,
            received_us: base + 1_500,
        };
        let frame = Shown {
            timing,
            sent_us: sent_us.map(|_| base as i64),
            keyframe: number == 0,
            decode_start_us: base + 1_600,
            decoded_us: base + 2_400,
            presented_us: base + 3_400,
        };
        (number, frame)
    }

    #[test]
    fn stages_add_up_from_capture_to_screen() {
        let (_, frame) = shown(1, Some(0));
        let stages = frame.stages();
        assert_eq!(
            stages,
            [
                Some(7_000),
                Some(200),
                Some(500),
                Some(1_000),
                Some(100),
                Some(800),
                Some(1_000),
                Some(7_200 + 3_400)
            ]
        );
        let (_, unrelated) = shown(1, None);
        let stages = unrelated.stages();
        assert_eq!(
            (stages[2], stages[7]),
            (None, None),
            "no clock, no network or total"
        );
    }

    #[test]
    fn a_frame_encoded_before_the_macs_screen_shows_it_still_counts_from_there() {
        let (_, mut frame) = shown(1, Some(0));
        frame.timing.encode_us = -2_000;
        let stages = frame.stages();
        assert_eq!(stages[0], Some(0));
        assert_eq!(stages[7], Some(3_400 + 200 - 2_000));
    }

    #[test]
    fn a_send_estimated_after_its_arrival_counts_as_instant() {
        let (_, mut frame) = shown(0, Some(0));
        frame.sent_us = Some(frame.timing.first_byte_us as i64 + 50);
        assert_eq!(frame.stages()[2], Some(0));
    }

    #[test]
    fn a_session_summary_counts_frames_drops_and_percentiles() {
        let mut stats = Stats::new(0);
        for number in [1, 2, 5, 6] {
            let (number, frame) = shown(number, Some(0));
            stats.arrived(
                number,
                &frame.timing,
                frame.timing.received_us,
                number * 50_000,
            );
            if number == 6 {
                stats.not_shown();
            } else {
                stats.shown(&frame);
            }
        }
        let summary = stats.summary(500_000, 7 * 50_000, Some(600));
        assert_eq!(summary.frames_shown, 3);
        assert_eq!(
            summary.dropped_by_client, 4,
            "0, 3 and 4 skipped, 6 not shown"
        );
        assert_eq!(
            (summary.seconds, summary.fps),
            (0.5, 6.0),
            "over the whole session"
        );
        assert_eq!(
            summary.megabits_per_second, 5.6,
            "every byte received counts"
        );
        assert_eq!(summary.keyframes, 0);
        assert_eq!(summary.round_trip_ms, Some(0.6));
        let total = &summary.stages[7];
        assert_eq!((total.stage, total.samples), ("total", 3));
        assert!((total.p50_ms - 10.6).abs() < 0.05, "{total:?}");
        assert!(summary.to_string().contains("total"));
    }

    #[test]
    fn idle_time_counts_in_the_overlay_bitrate() {
        let mut stats = Stats::new(0);
        let timing = FrameTiming::default();
        stats.arrived(0, &timing, 2_000_000, 50_000);
        stats.arrived(1, &timing, 2_020_000, 100_000);
        assert!(
            stats
                .overlay(2_500_000, None)
                .starts_with("0 fps  0.8 Mb/s")
        );
        assert!(
            stats
                .overlay(3_500_000, None)
                .starts_with("0 fps  0.0 Mb/s")
        );
        stats.arrived(2, &timing, 3_600_000, 150_000);
        assert!(
            stats
                .overlay(3_700_000, None)
                .starts_with("0 fps  0.4 Mb/s"),
            "{}",
            stats.overlay(3_700_000, None)
        );
    }

    #[test]
    fn the_overlay_reads_the_last_second() {
        let mut stats = Stats::new(0);
        for number in 0..120 {
            let (number, frame) = shown(number, Some(0));
            stats.arrived(
                number,
                &frame.timing,
                frame.timing.received_us,
                (number + 1) * 50_000,
            );
            stats.shown(&frame);
        }
        let now = 119 * 16_667 + 3_400;
        let text = stats.overlay(now, Some(600));
        assert!(
            text.starts_with("60 fps  24.0 Mb/s  round trip 0.6 ms"),
            "{text}"
        );
        assert!(text.contains("total           10.6 ms"), "{text}");
    }
}
