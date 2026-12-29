//! Where each frame's time goes, from capture on the host to the picture on the client's screen, and
//! how the host's sound plays, for the stats overlay and the summary a session ends with.

use std::collections::VecDeque;
use std::fmt;
use std::time::{Duration, Instant};

use deskstream_audio::PlayoutStats;
use deskstream_net::FrameTiming;
use hdrhistogram::Histogram;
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
    /// Waiting for the display, with VSync: for it to take another picture, then until just before
    /// its next refresh. Next to nothing without.
    Refresh,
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
    pub const ALL: [Self; 11] = [
        Self::Encode,
        Self::Queue,
        Self::Network,
        Self::Transfer,
        Self::Wait,
        Self::Decode,
        Self::Refresh,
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
            Self::Refresh => "refresh wait",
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

/// "This PC" or "This Mac", to start a warning with.
fn this_computer() -> String {
    let mut name = crate::this_computer().to_owned();
    name[..1].make_ascii_uppercase();
    name
}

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
    /// When drawing it began.
    pub drawn_from_us: u64,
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
            after(self.drawn_from_us as i64, self.decoded_us as i64),
            after(self.presented_us as i64, self.drawn_from_us as i64),
            captured.and_then(|captured| after(self.presented_us as i64, captured)),
            None,
            None,
        ]
    }
}

/// How far back the overlay looks.
const RECENT_US: u64 = 1_000_000;
/// A round trip past this is more than a local network takes, even over Wi-Fi.
const SLOW_ROUND_TRIP_US: u64 = 40_000;
/// Frames lost in a second, past which a warning says so. A lone loss goes unseen.
const LOST_FRAMES: u64 = 3;
/// How long a warning stays after its trouble ends, so it does not flicker.
const WARNING_HOLD_US: u64 = 3_000_000;

/// Running counts as of a frame's arrival.
#[derive(Clone, Copy, Debug, Default)]
struct Totals {
    video_bytes: u64,
    /// Frames the network never delivered, or that the host could not send in time.
    network_lost: u64,
    /// Frames that arrived but this PC did not show.
    client_lost: u64,
}
/// The longest time a stage records; anything longer counts as this.
const LONGEST_US: u64 = 60_000_000;

/// Times on the client's session clock, in microseconds. Rates count from its origin, so the
/// video that arrived while the GPU was starting counts too.
pub struct Stats {
    histograms: Vec<Histogram<u32>>,
    /// GPU execution time for decode and draw, in microseconds, when the platform measures it.
    gpu_us: Histogram<u32>,
    present_call_us: Histogram<u32>,
    /// Shown frames in the last second, with their stages.
    recent: VecDeque<(u64, Stages)>,
    /// GPU execution times completed in the last second, as `(at_us, duration_us)`.
    recent_gpu: VecDeque<(u64, u64)>,
    /// When frames reached the decoder in the last second, with the totals by then, and the
    /// last arrival before that second as the baseline its counts start from.
    recent_arrivals: VecDeque<(u64, Totals)>,
    shown: u64,
    keyframes: u64,
    /// Frame numbers that never reached the decoder.
    skipped: u64,
    /// Frames that reached the decoder but were not shown.
    not_shown: u64,
    /// Of those, the ones skipped because of visibility or display pacing.
    display_skipped: u64,
    /// Of the skipped frames, those this PC dropped because its decoder fell behind.
    dropped_behind: u64,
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
    /// The device ready for a session: what it decodes measured and, on a Mac, its shaders
    /// compiled.
    pub prepared_ms: Option<f64>,
    /// The host accepting the session, once its capture started.
    pub accepted_ms: Option<f64>,
    /// The window's swap chain or layers and the decoder, ready for the first frame.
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
            prepared_ms: None,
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
            Histogram::new_with_bounds(1, LONGEST_US, 2)
                .unwrap_or_else(|error| unreachable!("constant bounds are valid: {error}"))
        };
        Self {
            histograms: Stage::ALL.iter().map(|_| histogram()).collect(),
            gpu_us: histogram(),
            present_call_us: histogram(),
            recent: VecDeque::new(),
            recent_gpu: VecDeque::new(),
            recent_arrivals: VecDeque::new(),
            shown: 0,
            keyframes: 0,
            skipped: 0,
            not_shown: 0,
            display_skipped: 0,
            dropped_behind: 0,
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
        self.recent_arrivals.push_back((
            at_us,
            Totals {
                video_bytes,
                network_lost: self.skipped.saturating_sub(self.dropped_behind)
                    + u64::from(self.host_dropped),
                client_lost: self.not_shown - self.display_skipped + self.dropped_behind,
            },
        ));
        while self
            .recent_arrivals
            .get(1)
            .is_some_and(|(next_us, _)| next_us + RECENT_US < at_us)
        {
            self.recent_arrivals.pop_front();
        }
    }

    /// Takes the frames dropped before the decoder because it fell behind, as the frame about to
    /// arrive counts them: all are among the numbers it skips, and count against this PC rather
    /// than the network.
    pub fn dropped_behind(&mut self, total: u64) {
        self.dropped_behind = total;
    }

    /// Counts a frame that reached the decoder but will not be shown: one before a keyframe the
    /// decoder needs, or one it failed.
    pub fn not_shown(&mut self) {
        self.not_shown += 1;
    }

    /// A minimized window or a replacement during VSync counts toward the total
    /// without triggering a decoder performance warning.
    pub fn display_skipped(&mut self) {
        self.not_shown += 1;
        self.display_skipped += 1;
    }

    pub fn shown(&mut self, frame: &Shown, present_call: Duration) {
        self.present_call_us
            .saturating_record(present_call.as_micros().min(u128::from(LONGEST_US)) as u64);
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

    /// Records one completed GPU decode+draw duration, in microseconds, observed at `at_us`.
    pub fn gpu_time(&mut self, at_us: u64, duration_us: u64) {
        self.gpu_us
            .saturating_record(duration_us.clamp(1, LONGEST_US));
        self.recent_gpu.push_back((at_us, duration_us));
        forget_before(&mut self.recent_gpu, at_us);
    }

    /// Converts raw GPU timestamp ticks into microseconds and records the sample when valid.
    /// Drops disjoint intervals, zero frequencies, and backwards timestamps.
    pub fn record_gpu_ticks(
        &mut self,
        at_us: u64,
        start: u64,
        end: u64,
        frequency: u64,
        disjoint: bool,
    ) -> Option<u64> {
        let duration_us = gpu_elapsed_us(start, end, frequency, disjoint)?;
        self.gpu_time(at_us, duration_us);
        Some(duration_us)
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

    pub fn has_recent_arrivals(&self, now_us: u64) -> bool {
        self.recent_arrivals
            .back()
            .is_some_and(|(at, _)| now_us <= at + RECENT_US)
    }

    /// Totals at the latest arrival, and at the last one before the second up to `now_us`.
    fn recent_totals(&self, now_us: u64) -> (Totals, Totals) {
        let latest = self
            .recent_arrivals
            .back()
            .map_or_else(Totals::default, |(_, totals)| *totals);
        let before = self
            .recent_arrivals
            .iter()
            .rev()
            .find(|(at_us, _)| at_us + RECENT_US < now_us)
            .map_or_else(Totals::default, |(_, totals)| *totals);
        (latest, before)
    }

    /// The last second for the overlay: its rates, each stage's median, and the frames dropped
    /// so far.
    pub fn reading(&self, now_us: u64) -> Reading {
        let recent = self.recent_stages(now_us);
        // Bytes received in the last second, idle time included: everything after the last
        // arrival before it, or after the session started.
        let (latest, before) = self.recent_totals(now_us);
        Reading {
            fps: recent.len(),
            megabits: megabits(
                latest.video_bytes - before.video_bytes,
                now_us.min(RECENT_US),
            ),
            stages: Stage::ALL
                .iter()
                .enumerate()
                .map(|(index, stage)| (*stage, median(&recent, index).map(ms)))
                .collect(),
            gpu_ms: (!self.gpu_us.is_empty())
                .then(|| recent_median(&self.recent_gpu, now_us).map(ms)),
            estimated: self.estimated(),
            dropped: (u64::from(self.host_dropped), self.dropped_by_client()),
        }
    }

    /// What is going wrong in the last second, in words for the picture: the network losing
    /// frames or slow to answer, or this PC not keeping up with a stream of `fps`.
    pub fn trouble(&self, now_us: u64, round_trip_us: Option<u64>, fps: u32) -> Option<String> {
        // The first second is the decoder and the network settling in.
        if now_us < 2 * RECENT_US {
            return None;
        }
        let (latest, before) = self.recent_totals(now_us);
        let network_lost = latest.network_lost - before.network_lost;
        if network_lost >= LOST_FRAMES {
            return Some(format!(
                "Network trouble: {network_lost} frames lost in the last second"
            ));
        }
        if let Some(us) = round_trip_us.filter(|us| *us >= SLOW_ROUND_TRIP_US) {
            return Some(format!("Network trouble: round trip {:.0} ms", ms(us)));
        }
        let client_lost = latest.client_lost - before.client_lost;
        if client_lost >= LOST_FRAMES {
            return Some(format!(
                "{} is falling behind: {client_lost} frames not shown in the last second",
                this_computer()
            ));
        }
        // Decoding and drawing each frame for longer than a frame lasts backs frames up.
        let recent = self.recent_stages(now_us);
        let busy = [Stage::Decode, Stage::Present]
            .iter()
            .map(|stage| median(&recent, *stage as usize))
            .sum::<Option<u64>>();
        if let Some(busy) = busy
            && fps > 0
            && busy > 1_000_000 / u64::from(fps)
        {
            return Some(format!(
                "{} is falling behind: {:.1} ms to decode and draw each frame",
                this_computer(),
                ms(busy)
            ));
        }
        None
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
            present_call: (!self.present_call_us.is_empty())
                .then(|| StageSummary::new("present call", &self.present_call_us)),
            gpu: (!self.gpu_us.is_empty()).then(|| StageSummary::new("gpu", &self.gpu_us)),
            sound: None,
        }
    }

    /// Frames the client never showed, whether skipped before decoding or after.
    fn dropped_by_client(&self) -> u64 {
        self.skipped + self.not_shown
    }
}

/// Converts a GPU timestamp interval into microseconds. Returns None when the interval was
/// disjoint, the clock frequency is zero, or `end` precedes `start`.
pub fn gpu_elapsed_us(start: u64, end: u64, frequency: u64, disjoint: bool) -> Option<u64> {
    if disjoint || frequency == 0 {
        return None;
    }
    let ticks = end.checked_sub(start)?;
    let us = (u128::from(ticks) * 1_000_000) / u128::from(frequency);
    u64::try_from(us).ok()
}

fn median(stages: &[&Stages], index: usize) -> Option<u64> {
    let mut values: Vec<u64> = stages.iter().filter_map(|stages| stages[index]).collect();
    values.sort_unstable();
    values.get(values.len() / 2).copied()
}

fn recent_median(entries: &VecDeque<(u64, u64)>, now_us: u64) -> Option<u64> {
    let mut values: Vec<u64> = entries
        .iter()
        .filter(|(at_us, _)| at_us + RECENT_US >= now_us)
        .map(|(_, value)| *value)
        .collect();
    values.sort_unstable();
    values.get(values.len() / 2).copied()
}

/// The last second of a session, for the overlay.
#[derive(PartialEq)]
pub struct Reading {
    pub fps: usize,
    pub megabits: f64,
    /// Each stage's median, in milliseconds, in `Stage::ALL`'s order.
    pub stages: Vec<(Stage, Option<f64>)>,
    /// Median GPU decode and draw time in the last second, in milliseconds, once measured.
    /// `None` when the platform has not reported GPU timestamps; `Some(None)` during an idle
    /// second after samples were recorded.
    pub gpu_ms: Option<Option<f64>>,
    /// The screen's stages are estimated from its refreshes.
    pub estimated: bool,
    /// Frames dropped on the host and here.
    pub dropped: (u64, u64),
}

impl Reading {
    pub fn stage(&self, stage: Stage) -> Option<f64> {
        self.stages[stage as usize].1
    }
}

/// What the session's sound is doing, for the overlay.
#[derive(Clone, Copy, Debug, PartialEq)]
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

/// A warning held for a while after its trouble ends, so a brief recovery does not make it
/// flicker, while it names the latest trouble.
#[derive(Default)]
pub struct Warning {
    shown: Option<(String, u64)>,
}

impl Warning {
    /// Takes what [`Stats::trouble`] found at `now_us` and says what to show.
    pub fn update(&mut self, now_us: u64, trouble: Option<String>) -> Option<&str> {
        match trouble {
            Some(text) => self.shown = Some((text, now_us)),
            None => {
                if self
                    .shown
                    .as_ref()
                    .is_some_and(|(_, at_us)| now_us >= at_us + WARNING_HOLD_US)
                {
                    self.shown = None;
                }
            }
        }
        self.shown.as_ref().map(|(text, _)| text.as_str())
    }

    pub fn showing(&self) -> bool {
        self.shown.is_some()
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
    pub startup: Startup,
    pub display_hz: Option<f64>,
    pub stages: Vec<StageSummary>,
    /// Time inside nextDrawable on macOS or Present on Windows, included in draw+present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub present_call: Option<StageSummary>,
    /// GPU execution time for decode and draw; omitted when no GPU timestamps were recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu: Option<StageSummary>,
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
    fn new(stage: &'static str, histogram: &Histogram<u32>) -> Self {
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
        latency: &Histogram<u32>,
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
            ("device prepared", startup.prepared_ms),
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
        if let Some(call) = &self.present_call {
            call.row(f)?;
        }
        if let Some(gpu) = &self.gpu {
            gpu.row(f)?;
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
            drawn_from_us: base + 2_500,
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
                Some(100),
                Some(900),
                Some(7_200 + 3_400),
                None,
                None
            ]
        );
        let (_, unrelated) = shown(1, None);
        let stages = unrelated.stages();
        assert_eq!(
            (
                stages[Stage::Network as usize],
                stages[Stage::Total as usize]
            ),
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
        assert_eq!(stages[Stage::Total as usize], Some(3_400 + 200 - 2_000));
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
                stats.shown(&frame, Duration::from_micros(500));
            }
        }
        let summary = stats.summary(500_000, 7 * 50_000, Some(600));
        assert_eq!(summary.frames_shown, 3);
        let call = summary.present_call.as_ref().unwrap();
        assert_eq!(call.samples, 3);
        assert!((call.p50_ms - 0.5).abs() < 0.01);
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
        let total = &summary.stages[Stage::Total as usize];
        assert_eq!((total.stage, total.samples), ("total", 3));
        assert!((total.p50_ms - 10.6).abs() < 0.05, "{total:?}");
        assert!(summary.to_string().contains("total"));
    }

    #[test]
    fn the_display_stages_count_from_present_and_from_the_macs_screen() {
        let mut stats = Stats::new(Startup::new(Instant::now()));
        let (_, frame) = shown(1, Some(0));
        stats.shown(&frame, Duration::from_micros(500));
        stats.displayed(&frame, frame.presented_us + 900, ScreenTime::Reported);
        let summary = stats.summary(1_000_000, 0, None);
        let display = &summary.stages[Stage::Display as usize];
        let glass = &summary.stages[Stage::Glass as usize];
        assert_eq!((display.stage, display.samples), ("display", 1));
        assert!((display.p50_ms - 0.9).abs() < 0.005, "{display:?}");
        assert!((glass.p50_ms - 11.5).abs() < 0.05, "{glass:?}");
        let display = stats.reading(frame.presented_us).stage(Stage::Display);
        assert!(
            display.is_some_and(|ms| (ms - 0.9).abs() < 0.05),
            "{display:?}"
        );
    }

    #[test]
    fn estimated_screen_times_are_marked_until_a_reported_one_replaces_them() {
        let mut stats = Stats::new(Startup::new(Instant::now()));
        let (_, first) = shown(1, Some(0));
        stats.shown(&first, Duration::from_micros(500));
        stats.displayed(&first, first.presented_us + 2_000, ScreenTime::Estimated);
        let summary = stats.summary(1_000_000, 0, None);
        let display = &summary.stages[Stage::Display as usize];
        assert!(display.estimated && summary.stages[Stage::Glass as usize].estimated);
        assert!(!summary.stages[Stage::Total as usize].estimated);
        let json = serde_json::to_string(&summary).unwrap();
        assert_eq!(json.matches(r#""estimated":true"#).count(), 2, "{json}");
        assert!(!json.contains(r#""estimated":false"#), "{json}");
        let text = summary.to_string();
        assert!(text.contains("\ndisplay*            2.01"), "{text}");
        assert!(text.contains("\nglass to glass*"), "{text}");
        assert!(text.contains(ESTIMATED_NOTE), "{text}");
        let reading = stats.reading(first.presented_us);
        assert!(reading.estimated);
        let display = reading.stage(Stage::Display);
        assert!(
            display.is_some_and(|ms| (ms - 2.0).abs() < 0.05),
            "{display:?}"
        );

        let (_, second) = shown(2, Some(0));
        stats.shown(&second, Duration::from_micros(500));
        stats.displayed(&second, second.presented_us + 900, ScreenTime::Reported);
        let (_, third) = shown(3, Some(0));
        stats.shown(&third, Duration::from_micros(500));
        stats.displayed(&third, third.presented_us + 2_000, ScreenTime::Estimated);
        let summary = stats.summary(1_000_000, 0, None);
        let display = &summary.stages[Stage::Display as usize];
        assert!(!display.estimated, "{display:?}");
        assert_eq!(display.samples, 1, "only the reported time counts");
        assert!((display.p50_ms - 0.9).abs() < 0.005, "{display:?}");
        let reading = stats.reading(third.presented_us);
        assert!(!reading.estimated);
        let display = reading.stage(Stage::Display);
        assert!(
            display.is_some_and(|ms| (ms - 0.9).abs() < 0.05),
            "{display:?}"
        );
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
        assert!(stats.has_recent_arrivals(3_020_000));
        assert!(!stats.has_recent_arrivals(3_020_001));
        let rate = |stats: &Stats, now_us| format!("{:.1}", stats.reading(now_us).megabits);
        assert_eq!(rate(&stats, 2_500_000), "0.8");
        assert_eq!(rate(&stats, 3_500_000), "0.0");
        stats.arrived(2, false, &timing, 3_600_000, 150_000);
        assert_eq!(rate(&stats, 3_700_000), "0.4");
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
            stats.shown(&frame, Duration::from_micros(500));
            frames.push(frame);
        }
        let now = 119 * 16_667 + 3_400;
        let reading = stats.reading(now);
        assert_eq!(
            (reading.fps, format!("{:.1}", reading.megabits)),
            (60, "24.0".to_owned())
        );
        let total = reading.stage(Stage::Total);
        assert!(
            total.is_some_and(|ms| (ms - 10.6).abs() < 0.05),
            "{total:?}"
        );
        assert_eq!(stats.recent_total_us(now), Some(10_600));
        assert_eq!(stats.recent_total_us(now + 2 * RECENT_US), None);
        // Once the display reports, sound waits for the screen rather than for presenting.
        for frame in &frames {
            stats.displayed(frame, frame.presented_us + 5_000, ScreenTime::Reported);
        }
        assert_eq!(stats.recent_total_us(now), Some(15_600));
    }

    #[test]
    fn the_summary_reports_sound_when_there_was_some() {
        let mut latency = Histogram::new_with_bounds(1, LONGEST_US, 2).unwrap();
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
        assert!(text.contains("\nsound              32.13"), "{text}");
        assert!(
            text.contains("sound: 3 packets, 0 made up, 1 late"),
            "{text}"
        );
        assert!(
            text.ends_with("the speaker plays sound 9.5 ms after the device takes it\n"),
            "{text}"
        );
    }

    /// A steady 60 fps second after `start_us`, with `lost` frame numbers skipped by the network
    /// and `not_shown` frames the PC did not show.
    fn second(stats: &mut Stats, start: u64, lost: u64, not_shown: u64) {
        for index in 0..60 {
            let number = start + index;
            let (_, mut frame) = shown(number, Some(0));
            frame.timing.received_us = number * 16_667 + 1_500;
            if index < lost {
                continue;
            }
            stats.arrived(number, false, &frame.timing, frame.timing.received_us, 0);
            if index < lost + not_shown {
                stats.not_shown();
                continue;
            }
            stats.shown(&frame, Duration::from_micros(500));
        }
    }

    #[test]
    fn warnings_name_network_and_performance_trouble() {
        let mut stats = Stats::new(Startup::new(Instant::now()));
        second(&mut stats, 0, 0, 0);
        second(&mut stats, 60, 0, 0);
        second(&mut stats, 120, 0, 0);
        let now = 180 * 16_667;
        assert_eq!(stats.trouble(now, Some(800), 60), None);
        assert_eq!(
            stats.trouble(now, Some(55_000), 60).as_deref(),
            Some("Network trouble: round trip 55 ms")
        );
        // Decoding and drawing take 1.7 ms of a 1.6 ms frame at 620 fps. The 0.1 ms between them,
        // waiting for the display, is no work.
        assert!(stats.trouble(now, Some(800), 620).is_some_and(|text| {
            text.starts_with(&format!("{} is falling behind: 1.7 ms", this_computer()))
        }),);
        second(&mut stats, 180, 4, 0);
        let now = 240 * 16_667;
        assert_eq!(
            stats.trouble(now, None, 60).as_deref(),
            Some("Network trouble: 4 frames lost in the last second")
        );
        second(&mut stats, 240, 0, 5);
        let now = 300 * 16_667;
        assert_eq!(
            stats.trouble(now, None, 60).as_deref(),
            Some(format!(
                "{} is falling behind: 5 frames not shown in the last second",
                this_computer()
            ))
            .as_deref()
        );
        second(&mut stats, 300, 1, 1);
        assert_eq!(
            stats.trouble(360 * 16_667, None, 60),
            None,
            "a lone loss goes unseen"
        );
        // Frames skipped because the decoder's queue was full are this PC's.
        stats.dropped_behind(4);
        second(&mut stats, 360, 4, 0);
        assert_eq!(
            stats.trouble(420 * 16_667, None, 60).as_deref(),
            Some(format!(
                "{} is falling behind: 4 frames not shown in the last second",
                this_computer()
            ))
            .as_deref()
        );
        // A minimized window has nowhere to draw the frames still arriving.
        for number in 420..480 {
            let (_, mut frame) = shown(number, Some(0));
            frame.timing.received_us = number * 16_667 + 1_500;
            stats.arrived(number, false, &frame.timing, frame.timing.received_us, 0);
            stats.display_skipped();
        }
        assert_eq!(stats.trouble(481 * 16_667, None, 60), None);
    }

    #[test]
    fn nothing_is_trouble_while_a_session_settles_in() {
        let mut stats = Stats::new(Startup::new(Instant::now()));
        second(&mut stats, 0, 10, 0);
        assert_eq!(stats.trouble(60 * 16_667, Some(90_000), 60), None);
    }

    #[test]
    fn a_warning_stays_a_while_after_its_trouble() {
        let mut warning = Warning::default();
        assert_eq!(warning.update(0, None), None);
        assert_eq!(warning.update(1_000_000, Some("slow".into())), Some("slow"));
        assert_eq!(warning.update(2_000_000, None), Some("slow"));
        assert_eq!(
            warning.update(3_000_000, Some("slower".into())),
            Some("slower")
        );
        assert_eq!(warning.update(5_999_999, None), Some("slower"));
        assert!(warning.showing());
        assert_eq!(warning.update(6_000_000, None), None);
        assert!(!warning.showing());
    }

    #[test]
    fn gpu_elapsed_us_rejects_disjoint_zero_and_backwards_intervals() {
        assert_eq!(gpu_elapsed_us(1_000, 2_500, 1_000_000, false), Some(1_500));
        assert_eq!(gpu_elapsed_us(1_000, 1_000, 1_000_000, false), Some(0));
        assert_eq!(gpu_elapsed_us(1_000, 2_500, 1_000_000, true), None);
        assert_eq!(gpu_elapsed_us(1_000, 2_500, 0, false), None);
        assert_eq!(gpu_elapsed_us(2_500, 1_000, 1_000_000, false), None);
        // Large 64-bit hardware counter deltas do not overflow the microsecond scaling.
        let freq = 1_000_000_000u64;
        let start = u64::MAX - 5_000_000;
        let end = start + 2_250_000;
        assert_eq!(gpu_elapsed_us(start, end, freq, false), Some(2_250));
    }

    #[test]
    fn gpu_timing_omitted_when_empty_and_summarized_when_recorded() {
        let mut stats = Stats::new(Startup::new(Instant::now()));
        let empty = stats.summary(1_000_000, 0, None);
        assert!(empty.gpu.is_none());
        assert!(!empty.to_string().contains("\ngpu "));
        let empty_json = serde_json::to_string(&empty).unwrap();
        assert!(!empty_json.contains(r#""gpu""#), "{empty_json}");
        assert_eq!(stats.reading(1_000_000).gpu_ms, None);

        // Disjoint and zero-frequency samples are ignored and leave GPU stats empty.
        assert_eq!(
            stats.record_gpu_ticks(1_000_000, 0, 5_000, 1_000_000, true),
            None
        );
        assert_eq!(stats.record_gpu_ticks(1_000_000, 0, 5_000, 0, false), None);
        assert!(stats.summary(1_000_000, 0, None).gpu.is_none());

        // Record 100 samples from 1.01 ms to 2.00 ms (at 1 GHz GPU clock).
        let freq = 1_000_000_000u64;
        for i in 1..=100u64 {
            let at_us = 1_000_000 + i * 10_000;
            let ticks = (1_000 + i * 10) * 1_000;
            assert_eq!(
                stats.record_gpu_ticks(at_us, 10_000, 10_000 + ticks, freq, false),
                Some(1_000 + i * 10)
            );
        }

        let summary = stats.summary(2_000_000, 0, None);
        let gpu = summary.gpu.as_ref().expect("gpu summary should exist");
        assert_eq!((gpu.stage, gpu.samples), ("gpu", 100));
        assert!((gpu.p50_ms - 1.50).abs() < 0.02, "{gpu:?}");
        assert!((gpu.p95_ms - 1.95).abs() < 0.02, "{gpu:?}");
        assert!((gpu.p99_ms - 1.99).abs() < 0.02, "{gpu:?}");
        assert!((gpu.max_ms - 2.00).abs() < 0.02, "{gpu:?}");

        let text = summary.to_string();
        assert!(text.contains("\ngpu "), "{text}");
        let json = serde_json::to_string(&summary).unwrap();
        assert!(
            json.contains(r#""gpu":{"stage":"gpu","samples":100"#),
            "{json}"
        );

        // Live overlay reading reports the last second's median, and keeps the row as None
        // (rendered as "-") once the stream goes idle.
        let active = stats.reading(2_000_000).gpu_ms;
        assert!(
            matches!(active, Some(Some(ms)) if (ms - 1.51).abs() < 0.05),
            "{active:?}"
        );
        assert_eq!(stats.reading(4_000_000).gpu_ms, Some(None));
    }
}
