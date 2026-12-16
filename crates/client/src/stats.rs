//! Where each frame's time goes, from capture on the host to the picture on the client's screen, and
//! how the host's sound plays, for the stats overlay and the summary a session ends with.

use std::collections::VecDeque;
use std::fmt;
use std::time::Instant;

use hdrhistogram::Histogram;
use macstream_audio::PlayoutStats;
use macstream_net::FrameTiming;
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// From the time macOS stamps the frame with, when the host's own screen shows it, to the
    /// encoder handing it over. A frame encoded before the host's screen shows it counts 0 here,
    /// though the total still starts at the host's screen.
    Encode,
    /// Waiting on the host for the network to take the frame.
    Queue,
    /// From the host sending to the first byte arriving: the one-way trip.
    Network,
    /// From the first byte to the last: how long the frame's size takes at the link's speed.
    Transfer,
    /// Waiting on the client for the decoder.
    Wait,
    /// Handing the frame to the GPU decoder until it returns the picture.
    Decode,
    /// Converting the picture onto the screen's buffer and presenting it. GPU decode work that
    /// was still running when the decoder returned finishes here.
    Present,
    /// From the host's screen showing the frame to the client presenting it.
    Total,
    /// From presenting to the client's display starting to show the picture, as the system
    /// reports it or, where it reports nothing, as estimated from the display's refreshes.
    Display,
    /// From the host's screen showing the frame to the client's screen showing it.
    Glass,
}

impl Stage {
    pub const ALL: [Self; 10] = [
        Self::Encode,
        Self::Queue,
        Self::Network,
        Self::Transfer,
        Self::Wait,
        Self::Decode,
        Self::Present,
        Self::Total,
        Self::Display,
        Self::Glass,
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
            Self::Display => "display",
            Self::Glass => "glass to glass",
        }
    }

    /// Whether the stage ends on the client's screen, which is known only after presenting.
    fn on_screen(self) -> bool {
        matches!(self, Self::Display | Self::Glass)
    }
}

/// Where a frame's time on the client's screen came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenTime {
    /// The system said when the display began showing it.
    Reported,
    /// Worked out from the display's refreshes, for a display that says nothing. It can be off
    /// by a refresh.
    Estimated,
}

/// Marks an estimated stage's name in the overlay and the summary.
const ESTIMATED: &str = "*";
/// Says what the mark means, below the stages.
const ESTIMATED_NOTE: &str = "* estimated: first refresh after the GPU finished";

fn label(stage: &str, estimated: bool) -> String {
    if estimated {
        format!("{stage}{ESTIMATED}")
    } else {
        stage.to_owned()
    }
}

type Stages = [Option<u64>; Stage::ALL.len()];

/// What the client saw of one frame it put on screen, in microseconds on its session clock.
#[derive(Clone, Copy, Debug)]
pub struct Shown {
    pub timing: FrameTiming,
    /// When the host sent it, on this clock, once the clocks are related.
    pub sent_us: Option<i64>,
    pub decode_start_us: u64,
    pub decoded_us: u64,
    pub presented_us: u64,
}

/// Times on one clock only move forward; across the two clocks, the offset estimate can be off
/// by a fraction of a round trip, which may put an arrival before its send.
fn after(later: i64, earlier: i64) -> Option<u64> {
    Some(later.saturating_sub(earlier).max(0) as u64)
}

impl Shown {
    /// When the host's screen showed the frame, on this clock.
    fn captured_us(&self) -> Option<i64> {
        let timing = &self.timing;
        self.sent_us
            .map(|sent| sent - i64::from(timing.queue_us) - i64::from(timing.encode_us))
    }

    /// Every stage but the display's, which is known only later.
    fn stages(&self) -> Stages {
        let timing = &self.timing;
        let captured = self.captured_us();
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
            None,
            None,
        ]
    }
}

/// How far back the overlay looks.
const RECENT_US: u64 = 1_000_000;
/// The longest time a stage records; anything longer counts as this.
const LONGEST_US: u64 = 60_000_000;

/// Times on the client's session clock, in microseconds. Rates count from its origin, so the
/// video that arrived while the GPU was starting counts too.
pub struct Stats {
    histograms: Vec<Histogram<u64>>,
    /// Shown frames in the last second, with their stages.
    recent: VecDeque<(u64, Stages)>,
    /// When frames reached the decoder in the last second, with the video bytes received by
    /// then, and the last arrival before that second as the baseline its bytes count from.
    recent_arrivals: VecDeque<(u64, u64)>,
    shown: u64,
    keyframes: u64,
    /// Frame numbers that never reached the decoder.
    skipped: u64,
    /// Frames that reached the decoder but were not shown.
    not_shown: u64,
    next_number: u64,
    host_dropped: u32,
    pub startup: Startup,
    /// The client display's measured refresh rate.
    pub display_hz: Option<f64>,
    /// Which kind of screen time fills the display stages. Reported times replace estimates for
    /// good: a system that reports times leaves out only frames that never showed.
    screen_times: Option<ScreenTime>,
}

/// When each step of opening a session finished, in milliseconds from the start of connecting.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct Startup {
    #[serde(skip)]
    started: Instant,
    /// The QUIC handshake with the host.
    pub handshake_ms: Option<f64>,
    /// Media Foundation started and the hardware decoders listed, for the session's hello.
    pub codecs_ms: Option<f64>,
    /// The GPU device that decodes and draws.
    pub device_ms: Option<f64>,
    /// The host accepting the session, once its capture started.
    pub accepted_ms: Option<f64>,
    /// The window's swap chain and the decoder, ready for the first frame.
    pub renderer_ms: Option<f64>,
    /// The first frame's last byte arriving.
    pub first_frame_ms: Option<f64>,
    /// The first picture presented.
    pub first_picture_ms: Option<f64>,
    /// The first of the host's sound reaching the speaker, when WASAPI said it would.
    pub first_sound_ms: Option<f64>,
}

impl Startup {
    pub fn new(started: Instant) -> Self {
        Self {
            started,
            handshake_ms: None,
            codecs_ms: None,
            device_ms: None,
            accepted_ms: None,
            renderer_ms: None,
            first_frame_ms: None,
            first_picture_ms: None,
            first_sound_ms: None,
        }
    }

    /// Milliseconds from the start of connecting to `at`.
    pub fn at(&self, at: Instant) -> Option<f64> {
        Some(at.saturating_duration_since(self.started).as_secs_f64() * 1e3)
    }
}

impl Stats {
    pub fn new(startup: Startup) -> Self {
        let histogram = || {
            Histogram::new_with_bounds(1, LONGEST_US, 3)
                .unwrap_or_else(|error| unreachable!("constant bounds are valid: {error}"))
        };
        Self {
            histograms: Stage::ALL.iter().map(|_| histogram()).collect(),
            recent: VecDeque::new(),
            recent_arrivals: VecDeque::new(),
            shown: 0,
            keyframes: 0,
            skipped: 0,
            not_shown: 0,
            next_number: 0,
            host_dropped: 0,
            startup,
            display_hz: None,
            screen_times: None,
        }
    }

    fn estimated(&self) -> bool {
        self.screen_times == Some(ScreenTime::Estimated)
    }

    /// Counts a frame reaching the decoder at `at_us`, when `video_bytes` had been received in
    /// all, and any frames skipped before it.
    pub fn arrived(
        &mut self,
        number: u64,
        keyframe: bool,
        timing: &FrameTiming,
        at_us: u64,
        video_bytes: u64,
    ) {
        self.keyframes += u64::from(keyframe);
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
        self.recent.push_back((frame.presented_us, stages));
        forget_before(&mut self.recent, frame.presented_us);
    }

    /// Records when the client's display began showing a frame already counted by [`Self::shown`].
    pub fn displayed(&mut self, frame: &Shown, displayed_us: u64, how: ScreenTime) {
        match (self.screen_times, how) {
            (Some(ScreenTime::Reported), ScreenTime::Estimated) => return,
            (Some(ScreenTime::Estimated), ScreenTime::Reported) => self.forget_screen_times(),
            _ => {}
        }
        self.screen_times = Some(how);
        let display = after(displayed_us as i64, frame.presented_us as i64);
        let glass = frame
            .captured_us()
            .and_then(|captured| after(displayed_us as i64, captured));
        for (stage, value) in [(Stage::Display, display), (Stage::Glass, glass)] {
            if let Some(value) = value {
                self.histograms[stage as usize].saturating_record(value.clamp(1, LONGEST_US));
            }
            if let Some((_, stages)) = self
                .recent
                .iter_mut()
                .rev()
                .find(|(at_us, _)| *at_us == frame.presented_us)
            {
                stages[stage as usize] = value;
            }
        }
    }

    fn forget_screen_times(&mut self) {
        for stage in Stage::ALL.into_iter().filter(|stage| stage.on_screen()) {
            self.histograms[stage as usize].reset();
            for (_, stages) in &mut self.recent {
                stages[stage as usize] = None;
            }
        }
    }

    /// The median time from the host's screen to the client's over the last second, which sound
    /// waits for so it plays with the picture. The display's own delay counts once the system reports
    /// it; before then, or on a display that never does, the time to presenting is the nearest.
    pub fn recent_total_us(&self, now_us: u64) -> Option<u64> {
        let recent = self.recent_stages(now_us);
        median(&recent, Stage::Glass as usize).or_else(|| median(&recent, Stage::Total as usize))
    }

    fn recent_stages(&self, now_us: u64) -> Vec<&Stages> {
        self.recent
            .iter()
            .filter(|(at_us, _)| at_us + RECENT_US >= now_us)
            .map(|(_, stages)| stages)
            .collect()
    }

    /// The overlay's text: rates and the median of each stage over the last second, then sound
    /// and the microphone.
    pub fn overlay(
        &self,
        now_us: u64,
        round_trip_us: Option<u64>,
        sound: SoundState,
        microphone: MicrophoneState,
    ) -> String {
        let within = |at_us: u64| at_us + RECENT_US >= now_us;
        let recent = self.recent_stages(now_us);
        // Bytes received in the last second, idle time included: everything after the last
        // arrival before it, or after the session started.
        let received = self.recent_arrivals.back().map_or(0, |(_, bytes)| *bytes);
        let before = self
            .recent_arrivals
            .iter()
            .rev()
            .find(|(at_us, _)| !within(*at_us))
            .map_or(0, |(_, bytes)| *bytes);
        let span = now_us.min(RECENT_US);
        let mut text = format!(
            "{} fps  {:.1} Mb/s  round trip {}\n",
            recent.len(),
            megabits(received - before, span),
            round_trip_us.map_or("-".to_owned(), |us| format!("{:.1} ms", ms(us)))
        );
        let estimated = self.estimated();
        for (index, stage) in Stage::ALL.iter().enumerate() {
            let median =
                median(&recent, index).map_or("-".to_owned(), |us| format!("{:5.1} ms", ms(us)));
            let name = label(stage.name(), estimated && stage.on_screen());
            text.push_str(&format!("{name:<15} {median}\n"));
        }
        if estimated {
            text.push_str(ESTIMATED_NOTE);
            text.push('\n');
        }
        text.push_str(&format!(
            "dropped  host {}  here {}\n",
            self.host_dropped,
            self.dropped_by_client()
        ));
        text.push_str(&match sound {
            SoundState::Off => "sound off".to_owned(),
            SoundState::Muted => "sound muted".to_owned(),
            SoundState::NoDevice => "sound waiting for an output device".to_owned(),
            SoundState::Playing(stats) => format!(
                "{:<15} {}  queued {:.1} ms  lost {}  ran dry {}",
                "sound",
                stats
                    .latency_us
                    .map_or("-".to_owned(), |us| format!("{:5.1} ms", ms(us))),
                stats.queued_us as f64 / 1000.0,
                stats.concealed,
                stats.underruns
            ),
        });
        text.push_str(match microphone {
            MicrophoneState::Off => "\nmicrophone off",
            MicrophoneState::Muted => "\nmicrophone muted",
            MicrophoneState::NoDevice => "\nmicrophone waiting for an input device",
            MicrophoneState::On => "\nmicrophone on",
        });
        text
    }

    /// The whole session's numbers, for a session that ended at `ended_us` having received
    /// `video_bytes`.
    pub fn summary(&self, ended_us: u64, video_bytes: u64, round_trip_us: Option<u64>) -> Summary {
        let seconds = ended_us as f64 / 1e6;
        Summary {
            seconds,
            frames_shown: self.shown,
            fps: if seconds > 0.0 {
                self.shown as f64 / seconds
            } else {
                0.0
            },
            megabits_per_second: megabits(video_bytes, ended_us),
            keyframes: self.keyframes,
            dropped_by_host: self.host_dropped,
            dropped_by_client: self.dropped_by_client(),
            round_trip_ms: round_trip_us.map(ms),
            startup: self.startup,
            display_hz: self.display_hz,
            stages: Stage::ALL
                .iter()
                .zip(&self.histograms)
                .map(|(stage, histogram)| StageSummary {
                    estimated: self.estimated() && stage.on_screen(),
                    ..StageSummary::new(stage.name(), histogram)
                })
                .collect(),
            sound: None,
        }
    }

    /// Frames the client never showed, whether skipped before decoding or after.
    fn dropped_by_client(&self) -> u64 {
        self.skipped + self.not_shown
    }
}

fn median(stages: &[&Stages], index: usize) -> Option<u64> {
    let mut values: Vec<u64> = stages.iter().filter_map(|stages| stages[index]).collect();
    values.sort_unstable();
    values.get(values.len() / 2).copied()
}

/// What the session's sound is doing, for the overlay.
#[derive(Clone, Copy, Debug)]
pub enum SoundState {
    /// The session has no sound: it is turned off here, or the host sends none.
    Off,
    Muted,
    NoDevice,
    Playing(PlayoutStats),
}

/// What the session does with this computer's microphone, for the overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MicrophoneState {
    /// The session takes no microphone: it is turned off here, or the host has nowhere to
    /// play it.
    Off,
    Muted,
    NoDevice,
    On,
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
    pub startup: Startup,
    pub display_hz: Option<f64>,
    pub stages: Vec<StageSummary>,
    /// None when the session had no sound.
    pub sound: Option<SoundSummary>,
}

#[derive(Clone, Debug, Serialize)]
pub struct StageSummary {
    pub stage: &'static str,
    pub samples: u64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
    /// Worked out from the display's refreshes rather than reported by the system.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub estimated: bool,
}

impl StageSummary {
    fn new(stage: &'static str, histogram: &Histogram<u64>) -> Self {
        Self {
            stage,
            samples: histogram.len(),
            p50_ms: ms(histogram.value_at_quantile(0.5)),
            p95_ms: ms(histogram.value_at_quantile(0.95)),
            p99_ms: ms(histogram.value_at_quantile(0.99)),
            max_ms: ms(histogram.max()),
            estimated: false,
        }
    }

    fn row(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = label(self.stage, self.estimated);
        if self.samples == 0 {
            return writeln!(f, "{name:<15}{:>9}", "-");
        }
        writeln!(
            f,
            "{name:<15}{:>9.2}{:>9.2}{:>9.2}{:>9.2}",
            self.p50_ms, self.p95_ms, self.p99_ms, self.max_ms
        )
    }
}

/// How the host's sound played over a session.
#[derive(Clone, Debug, Serialize)]
pub struct SoundSummary {
    pub received: u64,
    /// Packets lost or too late, made up by the decoder.
    pub concealed: u64,
    pub late: u64,
    /// Times the device ran dry and sound was made up until packets came.
    pub underruns: u64,
    /// Sound cut to catch up after the network held it back.
    pub dropped_ms: f64,
    /// From capture on the host to the client's speaker.
    pub latency: StageSummary,
    /// From the device taking sound to the speaker playing it, as WASAPI last said; part of
    /// the latency.
    pub device_delay_ms: Option<f64>,
}

impl SoundSummary {
    pub fn new(
        stats: &PlayoutStats,
        latency: &Histogram<u64>,
        device_delay_us: Option<u64>,
    ) -> Self {
        Self {
            received: stats.received,
            concealed: stats.concealed,
            late: stats.late,
            underruns: stats.underruns,
            dropped_ms: ms(stats.dropped_us),
            latency: StageSummary::new("sound", latency),
            device_delay_ms: device_delay_us.map(ms),
        }
    }
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{} frames in {:.1} s: {:.1} fps, {:.1} Mb/s, {} keyframes, dropped {} on the host and {} here",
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
        if let Some(hz) = self.display_hz {
            writeln!(f, "display {hz:.1} Hz")?;
        }
        let startup = &self.startup;
        let steps = [
            ("handshake", startup.handshake_ms),
            ("decoders listed", startup.codecs_ms),
            ("accepted", startup.accepted_ms),
            ("device", startup.device_ms),
            ("renderer", startup.renderer_ms),
            ("first frame", startup.first_frame_ms),
            ("first picture", startup.first_picture_ms),
            ("first sound", startup.first_sound_ms),
        ];
        let steps: Vec<String> = steps
            .iter()
            .filter_map(|(name, at)| at.map(|at| format!("{name} {at:.1}")))
            .collect();
        if !steps.is_empty() {
            writeln!(f, "connect, ms from the start: {}", steps.join(", "))?;
        }
        writeln!(
            f,
            "{:<15}{:>9}{:>9}{:>9}{:>9}",
            "ms", "median", "p95", "p99", "max"
        )?;
        for stage in &self.stages {
            stage.row(f)?;
        }
        if self.stages.iter().any(|stage| stage.estimated) {
            writeln!(f, "{ESTIMATED_NOTE}")?;
        }
        if let Some(sound) = &self.sound {
            sound.latency.row(f)?;
            writeln!(
                f,
                "sound: {} packets, {} made up, {} late, {} times the speaker ran dry, {:.0} ms dropped to catch up",
                sound.received, sound.concealed, sound.late, sound.underruns, sound.dropped_ms
            )?;
            if let Some(delay) = sound.device_delay_ms {
                writeln!(
                    f,
                    "the speaker plays sound {delay:.1} ms after the device takes it"
                )?;
            }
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
                Some(7_200 + 3_400),
                None,
                None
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
        let mut stats = Stats::new(Startup::new(Instant::now()));
        for number in [1, 2, 5, 6] {
            let (number, frame) = shown(number, Some(0));
            stats.arrived(
                number,
                number == 6,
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
        assert_eq!(summary.keyframes, 1, "counted even when not shown");
        assert_eq!(summary.round_trip_ms, Some(0.6));
        let total = &summary.stages[7];
        assert_eq!((total.stage, total.samples), ("total", 3));
        assert!((total.p50_ms - 10.6).abs() < 0.05, "{total:?}");
        assert!(summary.to_string().contains("total"));
    }

    #[test]
    fn the_display_stages_count_from_present_and_from_the_macs_screen() {
        let mut stats = Stats::new(Startup::new(Instant::now()));
        let (_, frame) = shown(1, Some(0));
        stats.shown(&frame);
        stats.displayed(&frame, frame.presented_us + 900, ScreenTime::Reported);
        let summary = stats.summary(1_000_000, 0, None);
        let display = &summary.stages[Stage::Display as usize];
        let glass = &summary.stages[Stage::Glass as usize];
        assert_eq!((display.stage, display.samples), ("display", 1));
        assert!((display.p50_ms - 0.9).abs() < 0.005, "{display:?}");
        assert!((glass.p50_ms - 11.5).abs() < 0.05, "{glass:?}");
        let text = stats.overlay(
            frame.presented_us,
            None,
            SoundState::Off,
            MicrophoneState::Off,
        );
        assert!(text.contains("display           0.9 ms"), "{text}");
    }

    #[test]
    fn estimated_screen_times_are_marked_until_a_reported_one_replaces_them() {
        let mut stats = Stats::new(Startup::new(Instant::now()));
        let (_, first) = shown(1, Some(0));
        stats.shown(&first);
        stats.displayed(&first, first.presented_us + 2_000, ScreenTime::Estimated);
        let summary = stats.summary(1_000_000, 0, None);
        let display = &summary.stages[Stage::Display as usize];
        assert!(display.estimated && summary.stages[Stage::Glass as usize].estimated);
        assert!(!summary.stages[Stage::Total as usize].estimated);
        let json = serde_json::to_string(&summary).unwrap();
        assert_eq!(json.matches(r#""estimated":true"#).count(), 2, "{json}");
        assert!(!json.contains(r#""estimated":false"#), "{json}");
        let text = summary.to_string();
        assert!(text.contains("\ndisplay*            2.00"), "{text}");
        assert!(text.contains("\nglass to glass*"), "{text}");
        assert!(text.contains(ESTIMATED_NOTE), "{text}");
        let overlay = stats.overlay(
            first.presented_us,
            None,
            SoundState::Off,
            MicrophoneState::Off,
        );
        assert!(overlay.contains("display*          2.0 ms"), "{overlay}");
        assert!(overlay.contains(ESTIMATED_NOTE), "{overlay}");

        let (_, second) = shown(2, Some(0));
        stats.shown(&second);
        stats.displayed(&second, second.presented_us + 900, ScreenTime::Reported);
        let (_, third) = shown(3, Some(0));
        stats.shown(&third);
        stats.displayed(&third, third.presented_us + 2_000, ScreenTime::Estimated);
        let summary = stats.summary(1_000_000, 0, None);
        let display = &summary.stages[Stage::Display as usize];
        assert!(!display.estimated, "{display:?}");
        assert_eq!(display.samples, 1, "only the reported time counts");
        assert!((display.p50_ms - 0.9).abs() < 0.005, "{display:?}");
        let overlay = stats.overlay(
            third.presented_us,
            None,
            SoundState::Off,
            MicrophoneState::Off,
        );
        assert!(overlay.contains("display           0.9 ms"), "{overlay}");
        assert!(!overlay.contains('*'), "{overlay}");
    }

    #[test]
    fn the_summary_lists_the_connect_steps_it_has() {
        let mut stats = Stats::new(Startup::new(Instant::now()));
        stats.startup.accepted_ms = Some(108.25);
        stats.startup.first_picture_ms = Some(130.0);
        let text = stats.summary(1, 0, None).to_string();
        assert!(
            text.contains("connect, ms from the start: accepted 108.2, first picture 130.0\n"),
            "{text}"
        );
    }

    #[test]
    fn idle_time_counts_in_the_overlay_bitrate() {
        let mut stats = Stats::new(Startup::new(Instant::now()));
        let timing = FrameTiming::default();
        stats.arrived(0, false, &timing, 2_000_000, 50_000);
        stats.arrived(1, false, &timing, 2_020_000, 100_000);
        assert!(
            stats
                .overlay(2_500_000, None, SoundState::Off, MicrophoneState::Off)
                .starts_with("0 fps  0.8 Mb/s")
        );
        assert!(
            stats
                .overlay(3_500_000, None, SoundState::Off, MicrophoneState::Off)
                .starts_with("0 fps  0.0 Mb/s")
        );
        stats.arrived(2, false, &timing, 3_600_000, 150_000);
        assert!(
            stats
                .overlay(3_700_000, None, SoundState::Off, MicrophoneState::Off)
                .starts_with("0 fps  0.4 Mb/s"),
            "{}",
            stats.overlay(3_700_000, None, SoundState::Off, MicrophoneState::Off)
        );
    }

    #[test]
    fn the_overlay_reads_the_last_second() {
        let mut stats = Stats::new(Startup::new(Instant::now()));
        let mut frames = Vec::new();
        for number in 0..120 {
            let (number, frame) = shown(number, Some(0));
            stats.arrived(
                number,
                number == 0,
                &frame.timing,
                frame.timing.received_us,
                (number + 1) * 50_000,
            );
            stats.shown(&frame);
            frames.push(frame);
        }
        let now = 119 * 16_667 + 3_400;
        let text = stats.overlay(now, Some(600), SoundState::Muted, MicrophoneState::Off);
        assert!(
            text.starts_with("60 fps  24.0 Mb/s  round trip 0.6 ms"),
            "{text}"
        );
        assert!(text.contains("total            10.6 ms"), "{text}");
        assert!(text.ends_with("\nsound muted\nmicrophone off"), "{text}");
        assert_eq!(stats.recent_total_us(now), Some(10_600));
        assert_eq!(stats.recent_total_us(now + 2 * RECENT_US), None);
        // Once the display reports, sound waits for the screen rather than for presenting.
        for frame in &frames {
            stats.displayed(frame, frame.presented_us + 5_000, ScreenTime::Reported);
        }
        assert_eq!(stats.recent_total_us(now), Some(15_600));

        let playing = PlayoutStats {
            latency_us: Some(31_250),
            queued_us: 3_400,
            concealed: 2,
            underruns: 1,
            ..PlayoutStats::default()
        };
        let text = stats.overlay(
            now,
            Some(600),
            SoundState::Playing(playing),
            MicrophoneState::On,
        );
        assert!(
            text.ends_with(
                "\nsound            31.2 ms  queued 3.4 ms  lost 2  ran dry 1\nmicrophone on"
            ),
            "{text}"
        );
    }

    #[test]
    fn the_summary_reports_sound_when_there_was_some() {
        let mut latency = Histogram::new_with_bounds(1, LONGEST_US, 3).unwrap();
        for us in [30_000, 32_000, 34_000] {
            latency.record(us).unwrap();
        }
        let played = PlayoutStats {
            received: 3,
            late: 1,
            ..PlayoutStats::default()
        };
        let mut summary = Stats::new(Startup::new(Instant::now())).summary(1_000_000, 0, None);
        assert!(!summary.to_string().contains("sound"));
        summary.sound = Some(SoundSummary::new(&played, &latency, Some(9_500)));
        let text = summary.to_string();
        assert!(text.contains("\nsound              32.02"), "{text}");
        assert!(
            text.contains("sound: 3 packets, 0 made up, 1 late"),
            "{text}"
        );
        assert!(
            text.ends_with("the speaker plays sound 9.5 ms after the device takes it\n"),
            "{text}"
        );
    }
}
