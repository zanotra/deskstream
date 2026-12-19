//! Keeping video moving without letting it queue. Every encoded frame depends on the one before
//! it until the next keyframe, so a frame may only be skipped together with everything up to a
//! keyframe. [`FrameSink`] applies that at the host when the network falls behind the encoder,
//! and [`Sequencer`] at the client when frames finish out of order or the decoder falls behind.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use bytes::Bytes;
use deskstream_proto::CloseCode;
use deskstream_proto::control::{Codec, DisplayId, Fit};
use tokio::sync::{Notify, mpsc};

/// One encoded picture from the host's encoder, in Annex B form with parameter sets ahead of
/// every keyframe.
#[derive(Clone, Debug)]
pub struct EncodedFrame {
    pub codec: Codec,
    pub data: Bytes,
    pub keyframe: bool,
    /// From the frame's presentation time to the encoder handing it over; negative when
    /// encoding finished before it.
    pub encode_us: i32,
    /// When the encoder handed the frame over.
    pub encoded_at: Instant,
}

/// Frames waiting to go out. Two is enough to cover one frame on the wire and one being encoded;
/// anything more is latency.
pub const HOST_QUEUE: usize = 2;

#[derive(Debug)]
struct SinkState {
    /// A frame was dropped, so nothing but a keyframe can be decoded until one is sent.
    broken: AtomicBool,
    keyframe_wanted: AtomicBool,
    dropped: AtomicU32,
    /// Wakes the session for either of the two below.
    stopped: Notify,
    /// The capture stopped for good. Kept apart from `display_gone`, which may be a late report
    /// about a display the stream has left, so that one cannot hide it.
    capture_ended: AtomicBool,
    /// The display the capture showed went away.
    display_gone: Mutex<Option<DisplayId>>,
    /// The platform wants the stream on the main display.
    main_wanted: Notify,
    /// The platform wants the stream restarted as it is, to apply a changed limit.
    refit_wanted: Notify,
    limits: Mutex<Limits>,
    /// What [`Limits`] leave one frame, `usize::MAX` for no limit.
    frame_limit: AtomicUsize,
    /// The size of the last frame too large for the client, 0 once the session has seen it.
    oversized: AtomicUsize,
    oversized_signal: Notify,
}

/// Why a stream's capture stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    Capture,
    DisplayGone(DisplayId),
}

impl Stop {
    pub fn code(self) -> CloseCode {
        match self {
            Self::Capture => CloseCode::CaptureStopped,
            Self::DisplayGone(_) => CloseCode::DisplayGone,
        }
    }
}

/// What decides how large a frame the client's decoder takes.
#[derive(Debug)]
struct Limits {
    /// The decoder's limit as bytes for a picture of so many pixels.
    client: Option<(u64, u64)>,
    /// The picture size the encoder last reported.
    size: Option<(u32, u32)>,
}

impl Limits {
    fn frame_limit(&self) -> usize {
        match (self.client, self.size) {
            (Some((bytes, pixels)), Some((width, height))) => {
                let share = bytes * u64::from(width) * u64::from(height) / pixels;
                usize::try_from(share).unwrap_or(usize::MAX)
            }
            _ => usize::MAX,
        }
    }
}

/// The decoder limit `fit` gives, as [`FrameSink::limited`] takes it.
pub(crate) fn client_limit(fit: &Fit) -> Option<(u32, u64)> {
    fit.max_frame_bytes
        .map(|bytes| (bytes, u64::from(fit.max_width) * u64::from(fit.max_height)))
}

fn per_pixels((bytes, pixels): (u32, u64)) -> (u64, u64) {
    (u64::from(bytes), pixels.max(1))
}

/// Where the host's encoder delivers frames. Cheap to clone and safe to call from the encoder's
/// own callback thread.
#[derive(Clone, Debug)]
pub struct FrameSink {
    tx: mpsc::Sender<EncodedFrame>,
    state: Arc<SinkState>,
}

impl FrameSink {
    /// A sink holding up to `capacity` frames. Sessions use [`HOST_QUEUE`]; a larger one suits a
    /// test that collects a whole clip.
    pub fn new(capacity: usize) -> (Self, mpsc::Receiver<EncodedFrame>) {
        Self::limited(capacity, None)
    }

    /// A sink that keeps frames from the client that its decoder would refuse: at most `bytes`
    /// for a picture of `pixels`, and proportionally fewer for a smaller one.
    pub(crate) fn limited(
        capacity: usize,
        client_limit: Option<(u32, u64)>,
    ) -> (Self, mpsc::Receiver<EncodedFrame>) {
        let (tx, rx) = mpsc::channel(capacity);
        // A session starts broken: the client can only begin decoding at a keyframe.
        let state = Arc::new(SinkState {
            broken: AtomicBool::new(true),
            keyframe_wanted: AtomicBool::new(true),
            dropped: AtomicU32::new(0),
            stopped: Notify::new(),
            capture_ended: AtomicBool::new(false),
            display_gone: Mutex::new(None),
            main_wanted: Notify::new(),
            refit_wanted: Notify::new(),
            limits: Mutex::new(Limits {
                client: client_limit.map(per_pixels),
                size: None,
            }),
            frame_limit: AtomicUsize::new(usize::MAX),
            oversized: AtomicUsize::new(0),
            oversized_signal: Notify::new(),
        });
        (Self { tx, state }, rx)
    }

    /// Starts a stream of `width` by `height` pictures, whose size decides how large a frame the
    /// client's decoder takes. Call it before an encoder hands over its first frame, and again
    /// before a replacement does: frames too large from before say nothing about the new one,
    /// and its first frame is a keyframe.
    pub fn begin_stream(&self, width: u32, height: u32) {
        self.update_limits(|limits| limits.size = Some((width, height)));
        self.state.oversized.store(0, Ordering::Release);
        self.request_keyframe();
    }

    /// Replaces the client's decoder limit, as [`FrameSink::limited`] takes it, for the stream
    /// there is now and every one after.
    pub(crate) fn set_client_limit(&self, client_limit: Option<(u32, u64)>) {
        self.update_limits(|limits| limits.client = client_limit.map(per_pixels));
    }

    fn update_limits(&self, change: impl FnOnce(&mut Limits)) {
        let mut limits = self
            .state
            .limits
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        change(&mut limits);
        // Under the lock, so the stored limit is always the latest change's.
        self.state
            .frame_limit
            .store(limits.frame_limit(), Ordering::Release);
    }

    /// The most bytes a frame may take for the client to decode it.
    pub(crate) fn frame_limit(&self) -> usize {
        self.state.frame_limit.load(Ordering::Acquire)
    }

    /// Queues a frame, or drops it when the network has not taken the previous ones yet. A drop
    /// asks the encoder for a keyframe and discards later frames until it arrives. A frame too
    /// large for the client's decoder is dropped too, but asks for nothing: another at the same
    /// settings would be as large, so the session changes them first.
    pub fn push(&self, frame: EncodedFrame) {
        if frame.data.len() > self.frame_limit() {
            self.state.dropped.fetch_add(1, Ordering::Relaxed);
            self.state.broken.store(true, Ordering::Release);
            self.state
                .oversized
                .store(frame.data.len(), Ordering::Release);
            self.state.oversized_signal.notify_one();
            return;
        }
        if frame.keyframe {
            self.state.broken.store(false, Ordering::Release);
        } else if self.state.broken.load(Ordering::Acquire) {
            self.state.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        if let Err(mpsc::error::TrySendError::Full(_)) = self.tx.try_send(frame) {
            self.lost();
        }
    }

    /// Reports a frame the encoder failed to produce. The ones after it refer to it, so they are
    /// dropped until the keyframe this asks for.
    pub fn lost(&self) {
        self.state.dropped.fetch_add(1, Ordering::Relaxed);
        self.state.broken.store(true, Ordering::Release);
        self.request_keyframe();
    }

    /// Whether the encoder should make its next frame a keyframe. Clears the request.
    pub fn take_keyframe_request(&self) -> bool {
        self.state.keyframe_wanted.swap(false, Ordering::AcqRel)
    }

    pub fn request_keyframe(&self) {
        self.state.keyframe_wanted.store(true, Ordering::Release);
    }

    /// Reports that the capture stopped and will send nothing more, which ends the stream, and
    /// the session with stream 0.
    pub fn capture_stopped(&self) {
        self.state.capture_ended.store(true, Ordering::Release);
        self.state.stopped.notify_one();
    }

    /// Reports that display `id`, which the capture showed, went away. Stream 0 moves to the
    /// host's main display, and the session ends only when it cannot; another stream closes.
    pub fn display_gone(&self, id: DisplayId) {
        *self.gone() = Some(id);
        self.state.stopped.notify_one();
    }

    fn gone(&self) -> std::sync::MutexGuard<'_, Option<DisplayId>> {
        // Plain data, still usable after a panic elsewhere.
        self.state
            .display_gone
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks for the stream to move to the host's main display, as a client's `Show` would, and
    /// tells the client.
    pub fn show_main(&self) {
        self.state.main_wanted.notify_one();
    }

    /// Waits for [`FrameSink::show_main`].
    pub(crate) async fn main_wanted(&self) {
        self.state.main_wanted.notified().await;
    }

    /// Asks for the stream to restart in its format and bitrate, for the platform to apply a
    /// limit that changed, such as a frame rate shared with the session's other streams, and
    /// tells the client what changed.
    pub fn refit(&self) {
        self.state.refit_wanted.notify_one();
    }

    /// Waits for [`FrameSink::refit`].
    pub(crate) async fn refit_wanted(&self) {
        self.state.refit_wanted.notified().await;
    }

    /// Waits for the capture to stop or its display to go, and says which.
    pub(crate) async fn stopped(&self) -> Stop {
        loop {
            self.state.stopped.notified().await;
            if self.state.capture_ended.load(Ordering::Acquire) {
                return Stop::Capture;
            }
            // Empty when an earlier wake already took the report this one signals.
            if let Some(id) = self.gone().take() {
                return Stop::DisplayGone(id);
            }
        }
    }

    /// Waits for a frame too large for the client and returns its size.
    pub(crate) async fn oversized(&self) -> usize {
        loop {
            let bytes = self.state.oversized.swap(0, Ordering::AcqRel);
            if bytes != 0 {
                return bytes;
            }
            self.state.oversized_signal.notified().await;
        }
    }

    /// Frames dropped so far, whether the network fell behind or the encoder failed them.
    pub(crate) fn dropped(&self) -> u32 {
        self.state.dropped.load(Ordering::Relaxed)
    }

    /// True once the session ended and nothing reads the frames any more.
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// A frame the client received whole.
#[derive(Clone, Debug)]
pub struct VideoFrame {
    pub number: u64,
    pub codec: Codec,
    pub keyframe: bool,
    pub data: Bytes,
    pub timing: FrameTiming,
    /// Frames before this one that this machine dropped because its decoder fell behind,
    /// rather than lost on the way: one that did not fit and those after it until a keyframe.
    pub dropped_behind: u64,
}

/// When a frame passed each point on its way, for measuring where latency goes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FrameTiming {
    /// When the host started sending it, on the host's session clock. `SessionClock` relates
    /// it to the client's.
    pub sent_us: u64,
    /// From the frame's presentation time to the encoder handing it over, on the host;
    /// negative when encoding finished first.
    pub encode_us: i32,
    /// From the encoder to the host starting to send it.
    pub queue_us: u32,
    /// Frames the host had dropped so far in the session.
    pub host_dropped: u32,
    /// When its first and last bytes arrived, on the client's `SessionClock`.
    pub first_byte_us: u64,
    pub received_us: u64,
}

/// Frames waiting for the decoder once it runs. More only adds latency; when the decoder falls
/// this far behind, the client skips to a keyframe instead.
pub(crate) const DECODE_QUEUE: usize = 3;
/// Frames that may wait while the decoder starts. The host streams from the moment the session
/// opens, often before the client's GPU is ready, and skipping those frames would cost a keyframe,
/// which the host sends at most every 250 ms. Decoding the backlog takes far less.
pub(crate) const STARTUP_QUEUE: usize = 120;
/// Bytes the queue may hold, so a host cannot fill the client's memory with large frames while
/// its decoder starts. A startup backlog is a few megabytes.
const QUEUE_BYTES: usize = 64 << 20;

/// The decoder's queue: the sending half and the [`Frames`] the decoder reads.
pub(crate) fn decode_queue() -> (FrameQueue, Frames) {
    let (tx, rx) = mpsc::channel(STARTUP_QUEUE);
    let shared = Arc::new(Queued::default());
    (
        FrameQueue {
            tx,
            shared: Arc::clone(&shared),
        },
        Frames { rx, shared },
    )
}

#[derive(Default)]
struct Queued {
    /// The decoder has emptied the queue once, so it is running and the short limit applies.
    caught_up: AtomicBool,
    bytes: AtomicUsize,
}

pub(crate) struct FrameQueue {
    tx: mpsc::Sender<VideoFrame>,
    shared: Arc<Queued>,
}

impl FrameQueue {
    /// Queues a frame; false when the decoder is too far behind to take it, or gone.
    fn push(&self, frame: VideoFrame) -> bool {
        let limit = if self.shared.caught_up.load(Ordering::Acquire) {
            DECODE_QUEUE
        } else {
            STARTUP_QUEUE
        };
        let queued = self.tx.max_capacity() - self.tx.capacity();
        let bytes = frame.data.len();
        if queued >= limit || self.shared.bytes.load(Ordering::Acquire) + bytes > QUEUE_BYTES {
            return false;
        }
        // Counted before sending, so the decoder never takes away bytes not yet added.
        self.shared.bytes.fetch_add(bytes, Ordering::AcqRel);
        if self.tx.try_send(frame).is_err() {
            self.shared.bytes.fetch_sub(bytes, Ordering::AcqRel);
            return false;
        }
        true
    }

    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

/// A session's frames, in order and starting with a keyframe.
pub struct Frames {
    rx: mpsc::Receiver<VideoFrame>,
    shared: Arc<Queued>,
}

impl Frames {
    /// The next frame, or None once the session is over.
    pub async fn recv(&mut self) -> Option<VideoFrame> {
        let frame = self.rx.recv().await;
        if let Some(frame) = &frame {
            self.shared
                .bytes
                .fetch_sub(frame.data.len(), Ordering::AcqRel);
        }
        if self.rx.is_empty() {
            self.shared.caught_up.store(true, Ordering::Release);
        }
        frame
    }

    /// Whether a later frame is already waiting, so showing the current one would only delay it.
    pub fn newer_waiting(&self) -> bool {
        !self.rx.is_empty()
    }
}

/// Puts frames back in order and hands them to the decoder. Frames travel on separate streams,
/// so a large keyframe can finish after the small frame that follows it.
pub(crate) struct Sequencer {
    next: u64,
    pending: BTreeMap<u64, VideoFrame>,
    pending_bytes: usize,
    /// A frame was lost or the decoder's queue overflowed: skip to the next keyframe.
    skipping: Option<Skip>,
    /// Frames dropped so far because the decoder was too far behind to take them.
    dropped_behind: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Skip {
    Lost,
    Behind,
}

/// Frames held for an earlier one. On a working connection frames finish within a round trip of
/// each other, so this many waiting means the earlier one is not coming.
const MAX_PENDING: usize = 32;
const MAX_PENDING_BYTES: usize = 64 << 20;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Delivery {
    Delivered,
    /// Frames were skipped; the caller should ask the host for a keyframe.
    NeedKeyframe,
}

impl Sequencer {
    /// Waits for frame `first`, and takes none before it.
    pub fn new(first: u64) -> Self {
        Self {
            next: first,
            pending: BTreeMap::new(),
            pending_bytes: 0,
            skipping: None,
            dropped_behind: 0,
        }
    }

    /// Accepts a finished frame and forwards every frame now in sequence.
    pub fn accept(&mut self, frame: VideoFrame, out: &FrameQueue) -> Delivery {
        if frame.number < self.next {
            return Delivery::Delivered;
        }
        // A keyframe makes everything before it unnecessary, so don't wait for stragglers.
        if frame.keyframe && frame.number > self.next {
            self.pending = self.pending.split_off(&frame.number);
            self.pending_bytes = self.pending.values().map(|frame| frame.data.len()).sum();
            self.next = frame.number;
        }
        self.pending_bytes += frame.data.len();
        self.pending.insert(frame.number, frame);
        let mut result = Delivery::Delivered;
        while let Some(mut frame) = self.pending.remove(&self.next) {
            self.next += 1;
            self.pending_bytes -= frame.data.len();
            if frame.keyframe {
                self.skipping = None;
            } else if let Some(skip) = self.skipping {
                if skip == Skip::Behind {
                    self.dropped_behind += 1;
                }
                continue;
            }
            frame.dropped_behind = self.dropped_behind;
            if !out.push(frame) {
                self.dropped_behind += 1;
                self.skipping = Some(Skip::Behind);
                result = Delivery::NeedKeyframe;
            }
        }
        if self.pending.len() > MAX_PENDING || self.pending_bytes > MAX_PENDING_BYTES {
            return self.lost();
        }
        result
    }

    /// A frame will never arrive, so nothing decodes until the next keyframe.
    pub fn lost(&mut self) -> Delivery {
        self.pending.clear();
        self.pending_bytes = 0;
        self.skipping = Some(Skip::Lost);
        Delivery::NeedKeyframe
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_late_display_report_does_not_hide_the_capture_stopping() {
        let (sink, _frames) = FrameSink::new(HOST_QUEUE);
        sink.display_gone(DisplayId(7));
        sink.capture_stopped();
        assert_eq!(sink.stopped().await, Stop::Capture);
    }

    fn encoded(keyframe: bool) -> EncodedFrame {
        EncodedFrame {
            codec: Codec::Hevc,
            data: Bytes::new(),
            keyframe,
            encode_us: 0,
            encoded_at: Instant::now(),
        }
    }

    fn frame(number: u64, keyframe: bool) -> VideoFrame {
        VideoFrame {
            number,
            codec: Codec::Hevc,
            keyframe,
            data: Bytes::new(),
            timing: FrameTiming::default(),
            dropped_behind: 0,
        }
    }

    /// Takes what the decoder would, without counting as the decoder catching up.
    fn numbers(frames: &mut Frames) -> Vec<u64> {
        let mut out = Vec::new();
        while let Ok(frame) = frames.rx.try_recv() {
            out.push(frame.number);
        }
        out
    }

    #[test]
    fn sink_waits_for_a_keyframe_then_recovers_from_a_full_queue() {
        let (sink, mut rx) = FrameSink::new(2);
        assert!(
            sink.take_keyframe_request(),
            "a new session asks for a keyframe"
        );
        sink.push(encoded(false));
        assert!(rx.try_recv().is_err(), "nothing before the first keyframe");

        sink.push(encoded(true));
        sink.push(encoded(false));
        sink.push(encoded(false)); // queue full: dropped
        assert!(sink.take_keyframe_request());
        sink.push(encoded(false)); // still broken: dropped
        assert_eq!(rx.try_recv().map(|f| f.keyframe).ok(), Some(true));
        assert_eq!(rx.try_recv().map(|f| f.keyframe).ok(), Some(false));
        assert!(rx.try_recv().is_err());

        sink.push(encoded(true));
        sink.push(encoded(false));
        assert_eq!(rx.try_recv().map(|f| f.keyframe).ok(), Some(true));
        assert_eq!(rx.try_recv().map(|f| f.keyframe).ok(), Some(false));
        assert_eq!(
            sink.dropped(),
            3,
            "one before the keyframe, one too many, one broken"
        );
    }

    #[test]
    fn a_failed_restart_holds_the_stream_to_its_own_limit_again() {
        let (sink, _rx) = FrameSink::limited(2, Some((1_000, 100)));
        sink.begin_stream(10, 10);
        assert_eq!(sink.frame_limit(), 1_000);
        // A restart at another fit that fails: the platform begins the old stream again.
        sink.set_client_limit(Some((1_000, 400)));
        sink.begin_stream(10, 10);
        sink.set_client_limit(Some((1_000, 100)));
        assert_eq!(sink.frame_limit(), 1_000);
    }

    #[test]
    fn a_lost_frame_drops_its_dependents_until_a_keyframe() {
        let (sink, mut rx) = FrameSink::new(8);
        sink.take_keyframe_request();
        sink.push(encoded(true));
        sink.push(encoded(false));
        sink.lost();
        assert!(sink.take_keyframe_request());
        sink.push(encoded(false));
        sink.push(encoded(true));
        let keyframes: Vec<bool> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|frame| frame.keyframe)
            .collect();
        assert_eq!(keyframes, [true, false, true]);
    }

    #[test]
    fn sequencer_reorders_frames() {
        let (tx, mut rx) = decode_queue();
        let mut sequencer = Sequencer::new(0);
        sequencer.accept(frame(1, false), &tx);
        assert!(numbers(&mut rx).is_empty());
        sequencer.accept(frame(0, true), &tx);
        sequencer.accept(frame(2, false), &tx);
        assert_eq!(numbers(&mut rx), [0, 1, 2]);
    }

    #[test]
    fn keyframe_skips_frames_still_in_flight() {
        let (tx, mut rx) = decode_queue();
        let mut sequencer = Sequencer::new(0);
        sequencer.accept(frame(0, true), &tx);
        sequencer.accept(frame(2, false), &tx);
        sequencer.accept(frame(3, true), &tx);
        sequencer.accept(frame(1, false), &tx);
        sequencer.accept(frame(4, false), &tx);
        assert_eq!(numbers(&mut rx), [0, 3, 4]);
    }

    #[test]
    fn overflowing_decoder_skips_to_the_next_keyframe() {
        let (tx, mut rx) = decode_queue();
        rx.shared.caught_up.store(true, Ordering::Release);
        let mut sequencer = Sequencer::new(0);
        for number in 0..DECODE_QUEUE as u64 {
            sequencer.accept(frame(number, number == 0), &tx);
        }
        let next = DECODE_QUEUE as u64;
        assert!(matches!(
            sequencer.accept(frame(next, false), &tx),
            Delivery::NeedKeyframe
        ));
        assert_eq!(numbers(&mut rx), [0, 1, 2]);
        sequencer.accept(frame(next + 1, false), &tx);
        sequencer.accept(frame(next + 2, true), &tx);
        let after = rx.rx.try_recv().unwrap();
        assert_eq!(after.number, next + 2);
        assert_eq!(after.dropped_behind, 2, "dropped here, not lost on the way");
    }

    #[tokio::test]
    async fn frames_wait_for_a_decoder_that_is_still_starting() {
        let (tx, mut rx) = decode_queue();
        let mut sequencer = Sequencer::new(0);
        let backlog = DECODE_QUEUE as u64 * 4;
        for number in 0..backlog {
            assert_eq!(
                sequencer.accept(frame(number, number == 0), &tx),
                Delivery::Delivered
            );
        }
        // The decoder starts and works through the backlog, knowing newer frames wait.
        for number in 0..backlog {
            assert_eq!(rx.recv().await.map(|frame| frame.number), Some(number));
            assert_eq!(rx.newer_waiting(), number + 1 < backlog);
        }
        // Caught up, so a decoder falling behind now skips to a keyframe.
        for number in backlog..backlog + DECODE_QUEUE as u64 {
            sequencer.accept(frame(number, false), &tx);
        }
        assert_eq!(
            sequencer.accept(frame(backlog + 3, false), &tx),
            Delivery::NeedKeyframe
        );
    }

    #[test]
    fn a_decoder_that_never_starts_still_bounds_the_queue() {
        let (tx, mut rx) = decode_queue();
        let mut sequencer = Sequencer::new(0);
        let mut asked = false;
        for number in 0..=STARTUP_QUEUE as u64 {
            asked |= sequencer.accept(frame(number, number == 0), &tx) == Delivery::NeedKeyframe;
        }
        assert!(asked);
        assert_eq!(numbers(&mut rx).len(), STARTUP_QUEUE);
    }

    #[tokio::test]
    async fn large_frames_are_bounded_by_bytes_while_the_decoder_starts() {
        let (tx, mut rx) = decode_queue();
        let mut sequencer = Sequencer::new(0);
        let quarter = Bytes::from(vec![0; QUEUE_BYTES / 4]);
        let sized = |number: u64| VideoFrame {
            data: quarter.clone(),
            ..frame(number, number == 0)
        };
        for number in 0..4 {
            assert_eq!(sequencer.accept(sized(number), &tx), Delivery::Delivered);
        }
        assert_eq!(sequencer.accept(sized(4), &tx), Delivery::NeedKeyframe);
        // Taking a frame frees its bytes.
        assert_eq!(rx.recv().await.map(|frame| frame.number), Some(0));
        assert_eq!(rx.shared.bytes.load(Ordering::Acquire), 3 * QUEUE_BYTES / 4);
    }

    #[test]
    fn a_frame_that_never_comes_skips_to_the_next_keyframe() {
        let (tx, mut rx) = decode_queue();
        let mut sequencer = Sequencer::new(0);
        sequencer.accept(frame(0, true), &tx);
        // Frame 1 is lost: everything after it waits, up to the limit.
        let mut asked = false;
        for number in 2..(3 + MAX_PENDING as u64) {
            asked |= sequencer.accept(frame(number, false), &tx) == Delivery::NeedKeyframe;
        }
        assert!(asked, "too many frames waiting asks for a keyframe");
        assert_eq!(numbers(&mut rx), [0]);
        let next = 3 + MAX_PENDING as u64;
        sequencer.accept(frame(next, true), &tx);
        sequencer.accept(frame(next + 1, false), &tx);
        assert_eq!(numbers(&mut rx), [next, next + 1]);
    }

    #[test]
    fn a_failed_stream_skips_to_the_next_keyframe() {
        let (tx, mut rx) = decode_queue();
        let mut sequencer = Sequencer::new(0);
        sequencer.accept(frame(0, true), &tx);
        assert_eq!(sequencer.lost(), Delivery::NeedKeyframe);
        sequencer.accept(frame(2, false), &tx);
        sequencer.accept(frame(1, false), &tx);
        sequencer.accept(frame(3, true), &tx);
        assert_eq!(numbers(&mut rx), [0, 3]);
    }
}
