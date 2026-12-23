//! Keeping video moving without letting it queue. Every encoded frame depends on the one before
//! it until the next keyframe, so a frame may only be skipped together with everything up to a
//! keyframe. [`FrameSink`] applies that at the host when the network falls behind the encoder,
//! and [`Sequencer`] at the client when frames finish out of order or the decoder falls behind.

use std::collections::{BTreeMap, VecDeque};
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
/// anything more is latency, so the next one asks the encoder for a keyframe to start over from.
pub const HOST_QUEUE: usize = 2;
/// Frames the encoder may hand over between that request and the keyframe. They are kept rather
/// than dropped: when the screen goes still no keyframe comes, and the last of them is the
/// picture the client has to end up with.
const KEYFRAME_LAG: usize = 3;

/// Whether a stream's frames go out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flow {
    Running,
    Paused,
    /// Running again, but only from the next keyframe on. What waited since before the pause
    /// goes when that comes, since it would only show an older picture first.
    Resuming,
}

#[derive(Debug)]
struct Waiting {
    frames: VecDeque<EncodedFrame>,
    flow: Flow,
}

/// Encoded frames on their way from the encoder's thread to the stream's sender.
#[derive(Debug)]
struct Queue {
    waiting: Mutex<Waiting>,
    /// Wakes the sender for a frame.
    changed: Notify,
    /// The sender is gone, so nothing reads the frames any more.
    closed: AtomicBool,
    capacity: usize,
}

impl Queue {
    fn waiting(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The frames a [`FrameSink`] took, for the one task that sends them.
#[derive(Debug)]
pub struct EncodedFrames(Arc<Queue>);

impl EncodedFrames {
    /// Waits for a frame to be ready without taking it, so one that has to wait can still be
    /// replaced by a newer keyframe.
    pub(crate) async fn ready(&self) {
        while !self.is_ready() {
            self.0.changed.notified().await;
        }
    }

    pub(crate) fn is_ready(&self) -> bool {
        let waiting = self.0.waiting();
        waiting.flow == Flow::Running && !waiting.frames.is_empty()
    }

    /// The next frame, if one is ready.
    pub fn try_recv(&mut self) -> Option<EncodedFrame> {
        self.0.waiting().frames.pop_front()
    }

    /// Whether the next frame needs none before it.
    pub(crate) fn starts_over(&self) -> bool {
        let waiting = self.0.waiting();
        waiting.frames.front().is_some_and(|frame| frame.keyframe)
    }
}

impl Drop for EncodedFrames {
    fn drop(&mut self) {
        self.0.closed.store(true, Ordering::Release);
        self.0.waiting().frames.clear();
    }
}

#[derive(Debug)]
struct SinkState {
    /// A frame was dropped, so nothing but a keyframe can be decoded until one is sent.
    broken: AtomicBool,
    keyframe_wanted: AtomicBool,
    /// Streams begun so far, each of which starts with a keyframe.
    begun: AtomicU32,
    dropped: AtomicU32,
    limits: Mutex<Limits>,
    /// What [`Limits`] leave one frame, `usize::MAX` for no limit.
    frame_limit: AtomicUsize,
    /// The most bits a second the link has for the stream, `u32::MAX` for no limit.
    bitrate_limit: AtomicU32,
    /// The size of the last frame too large for the client, 0 once the session has seen it.
    oversized: AtomicUsize,
    oversized_signal: Notify,
}

/// Platform requests for one stream, without a sender for its frame queue.
#[derive(Clone, Debug)]
pub struct StreamControl(Arc<Signals>);

#[derive(Debug, Default)]
struct Signals {
    /// Wakes the session for either of the two below.
    stopped: Notify,
    /// The capture stopped for good. Kept apart from `display_gone`, which may be a late report
    /// about a display the stream has left, so that one cannot hide it.
    capture_ended: AtomicBool,
    /// The display the capture showed went away.
    display_gone: Mutex<Option<DisplayId>>,
    /// The platform wants the stream on the main display.
    main_wanted: Notify,
    /// The platform wants to apply a changed limit to the stream.
    refit_wanted: Notify,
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

#[derive(Debug)]
struct Limits {
    current: Option<Fit>,
    /// Only the first begin_stream during a restart uses this fit. If capture
    /// fails, the platform begins the old stream again before returning.
    restarting: Option<Fit>,
}

impl Limits {
    fn begin(&mut self, width: u32, height: u32) -> usize {
        let Some(fit) = self.restarting.take().or(self.current) else {
            return usize::MAX;
        };
        let Some(bytes) = fit.max_frame_bytes else {
            return usize::MAX;
        };
        let pixels = u64::from(fit.max_width) * u64::from(fit.max_height);
        let share = u64::from(bytes) * u64::from(width) * u64::from(height) / pixels.max(1);
        usize::try_from(share).unwrap_or(usize::MAX)
    }
}

/// Where the host's encoder delivers frames. Cheap to clone and safe to call from the encoder's
/// own callback thread.
#[derive(Clone, Debug)]
pub struct FrameSink {
    queue: Arc<Queue>,
    state: Arc<SinkState>,
    control: StreamControl,
}

impl FrameSink {
    /// A sink holding up to `capacity` frames. Sessions use [`HOST_QUEUE`]; a larger one suits a
    /// test that collects a whole clip.
    pub fn new(capacity: usize) -> (Self, EncodedFrames) {
        Self::limited(capacity, None)
    }

    /// The decoder's byte limit scales with the encoder's picture size.
    pub(crate) fn limited(capacity: usize, fit: Option<Fit>) -> (Self, EncodedFrames) {
        let queue = Arc::new(Queue {
            waiting: Mutex::new(Waiting {
                frames: VecDeque::with_capacity(capacity + KEYFRAME_LAG),
                flow: Flow::Running,
            }),
            changed: Notify::new(),
            closed: AtomicBool::new(false),
            capacity,
        });
        let frames = EncodedFrames(Arc::clone(&queue));
        // A session starts broken: the client can only begin decoding at a keyframe.
        let state = Arc::new(SinkState {
            broken: AtomicBool::new(true),
            keyframe_wanted: AtomicBool::new(true),
            begun: AtomicU32::new(0),
            dropped: AtomicU32::new(0),
            limits: Mutex::new(Limits {
                current: fit,
                restarting: None,
            }),
            frame_limit: AtomicUsize::new(usize::MAX),
            bitrate_limit: AtomicU32::new(u32::MAX),
            oversized: AtomicUsize::new(0),
            oversized_signal: Notify::new(),
        });
        (
            Self {
                queue,
                state,
                control: StreamControl(Arc::default()),
            },
            frames,
        )
    }

    /// Starts a stream of `width` by `height` pictures, whose size decides how large a frame the
    /// client's decoder takes. Call it before an encoder hands over its first frame, and again
    /// before a replacement does: frames too large from before say nothing about the new one,
    /// and its first frame is a keyframe.
    pub fn begin_stream(&self, width: u32, height: u32) {
        let limit = self.limits().begin(width, height);
        self.state.frame_limit.store(limit, Ordering::Release);
        self.state.begun.fetch_add(1, Ordering::AcqRel);
        self.request_fresh_keyframe();
    }

    /// How often [`FrameSink::begin_stream`] was called.
    pub(crate) fn streams_begun(&self) -> u32 {
        self.state.begun.load(Ordering::Acquire)
    }

    /// Only frames from the new encoder or after the retry should drive adaptation.
    /// Clear old reports before the encoder can observe the request.
    pub(crate) fn request_fresh_keyframe(&self) {
        self.state.oversized.store(0, Ordering::Release);
        self.request_keyframe();
    }

    /// A replacement encoder can deliver frames before restart returns. Keep its
    /// limit only on success, even if the platform unwinds after begin_stream.
    pub(crate) fn restart_with_limit<T, E>(
        &self,
        fit: &Fit,
        restart: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        struct Restart<'a> {
            sink: &'a FrameSink,
            before: usize,
            committed: Option<Fit>,
        }
        impl Drop for Restart<'_> {
            fn drop(&mut self) {
                let mut limits = self.sink.limits();
                limits.restarting = None;
                if let Some(fit) = self.committed {
                    limits.current = Some(fit);
                } else {
                    self.sink
                        .state
                        .frame_limit
                        .store(self.before, Ordering::Release);
                }
            }
        }

        let mut change = Restart {
            sink: self,
            before: self.frame_limit(),
            committed: None,
        };
        self.limits().restarting = Some(*fit);
        let restarted = restart()?;
        change.committed = Some(*fit);
        Ok(restarted)
    }

    fn limits(&self) -> std::sync::MutexGuard<'_, Limits> {
        self.state
            .limits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The most bytes a frame may take for the client to decode it.
    pub(crate) fn frame_limit(&self) -> usize {
        self.state.frame_limit.load(Ordering::Acquire)
    }

    /// Queues a frame. When the network has not taken the previous ones yet, this asks the
    /// encoder for a keyframe, which replaces every frame still waiting. Only an encoder that
    /// answers too late has frames dropped until it does. A frame too large for the client's
    /// decoder is dropped too, but asks for nothing: another at the same settings would be as
    /// large, so the session changes them first. While paused it takes nothing, and that counts
    /// as no loss.
    pub fn push(&self, frame: EncodedFrame) {
        let queue = &self.queue;
        let mut waiting = queue.waiting();
        if queue.closed.load(Ordering::Acquire) || waiting.flow == Flow::Paused {
            return;
        }
        if frame.data.len() > self.frame_limit() {
            self.state.dropped.fetch_add(1, Ordering::Relaxed);
            self.state.broken.store(true, Ordering::Release);
            self.state
                .oversized
                .store(frame.data.len(), Ordering::Release);
            self.state.oversized_signal.notify_one();
            return;
        }
        if !frame.keyframe && self.state.broken.load(Ordering::Acquire) {
            self.state.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        }
        let resumed = std::mem::replace(&mut waiting.flow, Flow::Running) == Flow::Resuming;
        let frames = &mut waiting.frames;
        let behind = frames.len() >= queue.capacity;
        if frame.keyframe {
            self.state.broken.store(false, Ordering::Release);
            if resumed {
                frames.clear();
            } else if behind {
                let replaced = u32::try_from(frames.len()).unwrap_or(u32::MAX);
                self.state.dropped.fetch_add(replaced, Ordering::Relaxed);
                frames.clear();
            }
        } else if frames.len() >= queue.capacity + KEYFRAME_LAG {
            self.lost();
            return;
        } else if frames.len() == queue.capacity {
            self.request_keyframe();
        }
        frames.push_back(frame);
        drop(waiting);
        queue.changed.notify_one();
    }

    /// Takes no more frames, and sends none of those waiting, until [`FrameSink::resume`].
    pub(crate) fn pause(&self) {
        let mut waiting = self.queue.waiting();
        waiting.flow = Flow::Paused;
        self.state.broken.store(true, Ordering::Release);
    }

    /// Takes frames again, from the keyframe this asks for on.
    pub(crate) fn resume(&self) {
        self.queue.waiting().flow = Flow::Resuming;
        self.request_fresh_keyframe();
    }

    /// Reports a frame the encoder failed to produce. The ones after it refer to it, so they are
    /// dropped until the keyframe this asks for.
    pub fn lost(&self) {
        self.state.dropped.fetch_add(1, Ordering::Relaxed);
        self.state.broken.store(true, Ordering::Release);
        self.request_keyframe();
    }

    /// Reports a frame the encoder left out to stay within its bitrate. The ones after it refer to
    /// the one before it, so nothing is missing for them.
    pub fn skipped(&self) {
        self.state.dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether the encoder should make its next frame a keyframe. Clears the request.
    pub fn take_keyframe_request(&self) -> bool {
        self.state.keyframe_wanted.swap(false, Ordering::AcqRel)
    }

    pub fn request_keyframe(&self) {
        self.state.keyframe_wanted.store(true, Ordering::Release);
    }

    /// The bits a second an encoder set up for `configured` should spend on its next frame. Below
    /// that while the network carries less than the session's streams make, and changing while
    /// the encoder runs.
    pub fn bitrate(&self, configured: u32) -> u32 {
        configured.min(self.state.bitrate_limit.load(Ordering::Relaxed))
    }

    /// Holds [`FrameSink::bitrate`] to `limit` from here on.
    pub fn limit_bitrate(&self, limit: u32) {
        self.state.bitrate_limit.store(limit, Ordering::Relaxed);
    }

    pub fn control(&self) -> StreamControl {
        self.control.clone()
    }

    /// Reports that the capture stopped and will send nothing more, which ends the stream, and
    /// the session with stream 0.
    pub fn capture_stopped(&self) {
        self.control.0.capture_ended.store(true, Ordering::Release);
        self.control.0.stopped.notify_one();
    }

    /// The capture lost its display.
    pub fn display_gone(&self, id: DisplayId) {
        self.control.display_gone(id);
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
        self.queue.closed.load(Ordering::Acquire)
    }
}

impl StreamControl {
    /// Reports that display `id`, which the capture showed, went away. Stream 0 moves to the
    /// host's main display, and the session ends only when it cannot; another stream closes.
    pub fn display_gone(&self, id: DisplayId) {
        *self.gone() = Some(id);
        self.0.stopped.notify_one();
    }

    fn gone(&self) -> std::sync::MutexGuard<'_, Option<DisplayId>> {
        // Plain data, still usable after a panic elsewhere.
        self.0
            .display_gone
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks for the stream to move to the host's main display, as a client's `Show` would, and
    /// tells the client.
    pub fn show_main(&self) {
        self.0.main_wanted.notify_one();
    }

    /// Waits for [`StreamControl::show_main`].
    pub(crate) async fn main_wanted(&self) {
        self.0.main_wanted.notified().await;
    }

    /// Asks for [`PlatformStream::restart`](crate::host::PlatformStream::restart) as the stream
    /// is, for the platform to apply a limit that changed, such as a frame rate shared with the
    /// session's other streams, and tells the client what changed.
    pub fn refit(&self) {
        self.0.refit_wanted.notify_one();
    }

    /// Waits for [`StreamControl::refit`].
    pub(crate) async fn refit_wanted(&self) {
        self.0.refit_wanted.notified().await;
    }

    /// Waits for the capture to stop or its display to go, and says which.
    pub(crate) async fn stopped(&self) -> Stop {
        loop {
            self.0.stopped.notified().await;
            if self.0.capture_ended.load(Ordering::Acquire) {
                return Stop::Capture;
            }
            // Empty when an earlier wake already took the report this one signals.
            if let Some(id) = self.gone().take() {
                return Stop::DisplayGone(id);
            }
        }
    }
}

/// A frame the client received whole.
#[derive(Clone, Debug)]
pub struct VideoFrame {
    pub number: u64,
    pub codec: Codec,
    pub keyframe: bool,
    /// The decoder owns this allocation. Both queues charge its full capacity.
    pub data: Vec<u8>,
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
const QUEUE_BYTES: usize = 24 << 20;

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
        let bytes = frame.data.capacity();
        // A single legal keyframe can exceed the normal queue budget.
        let held = self.shared.bytes.load(Ordering::Acquire);
        if queued >= limit || (held != 0 && held + bytes > QUEUE_BYTES) {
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
                .fetch_sub(frame.data.capacity(), Ordering::AcqRel);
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
const MAX_PENDING_BYTES: usize = 24 << 20;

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
            self.pending_bytes = self
                .pending
                .values()
                .map(|frame| frame.data.capacity())
                .sum();
            self.next = frame.number;
        }
        self.pending_bytes += frame.data.capacity();
        self.pending.insert(frame.number, frame);
        let mut result = Delivery::Delivered;
        while let Some(mut frame) = self.pending.remove(&self.next) {
            self.next += 1;
            self.pending_bytes -= frame.data.capacity();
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
        assert_eq!(sink.control().stopped().await, Stop::Capture);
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
            data: Vec::new(),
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

    /// Whether each frame waiting in `frames` is a keyframe, taking them all.
    fn keyframes(frames: &mut EncodedFrames) -> Vec<bool> {
        std::iter::from_fn(|| frames.try_recv())
            .map(|frame| frame.keyframe)
            .collect()
    }

    #[test]
    fn a_keyframe_replaces_the_frames_the_network_did_not_take() {
        let (sink, mut frames) = FrameSink::new(2);
        assert!(
            sink.take_keyframe_request(),
            "a new session asks for a keyframe"
        );
        sink.push(encoded(false));
        assert!(
            frames.try_recv().is_none(),
            "nothing before the first keyframe"
        );

        sink.push(encoded(true));
        sink.push(encoded(false));
        assert!(!sink.take_keyframe_request());
        sink.push(encoded(false)); // one too many
        assert!(sink.take_keyframe_request());
        sink.push(encoded(false)); // in the encoder already
        assert_eq!(sink.dropped(), 1, "only the one before the keyframe");
        sink.push(encoded(true));
        sink.push(encoded(false));
        assert_eq!(keyframes(&mut frames), [true, false]);
        assert_eq!(sink.dropped(), 5);

        sink.push(encoded(false));
        sink.push(encoded(true));
        assert_eq!(
            keyframes(&mut frames),
            [false, true],
            "a keyframe replaces nothing while the network keeps up"
        );
    }

    #[test]
    fn a_screen_going_still_while_the_network_is_behind_keeps_its_last_picture() {
        let (sink, mut frames) = FrameSink::new(2);
        sink.push(encoded(true));
        for _ in 0..1 + KEYFRAME_LAG {
            sink.push(encoded(false));
        }
        // No picture follows for the encoder to make the keyframe of.
        assert_eq!(sink.dropped(), 0);
        assert_eq!(keyframes(&mut frames), [true, false, false, false, false]);
    }

    #[test]
    fn an_encoder_that_ignores_the_request_cannot_grow_the_queue() {
        let (sink, mut frames) = FrameSink::new(2);
        sink.push(encoded(true));
        for _ in 0..50 {
            sink.push(encoded(false));
        }
        assert_eq!(keyframes(&mut frames).len(), 2 + KEYFRAME_LAG);
        assert_eq!(sink.dropped(), 46);
        sink.push(encoded(false));
        assert!(keyframes(&mut frames).is_empty(), "nothing follows a gap");
        sink.push(encoded(true));
        assert_eq!(keyframes(&mut frames), [true]);
    }

    #[tokio::test]
    async fn a_paused_sink_starts_over_from_the_next_keyframe() {
        let (sink, mut frames) = FrameSink::new(2);
        sink.push(encoded(true));
        sink.take_keyframe_request();
        sink.pause();
        for keyframe in [false, true, false] {
            sink.push(encoded(keyframe));
        }
        assert!(!frames.is_ready(), "what waited is held back");

        sink.resume();
        assert!(sink.take_keyframe_request());
        assert!(
            !frames.is_ready(),
            "nor does it go first as the stream resumes"
        );
        sink.push(encoded(true));
        sink.push(encoded(false));
        frames.ready().await;
        assert_eq!(keyframes(&mut frames), [true, false]);
        assert_eq!(sink.dropped(), 0, "a pause loses nothing");
    }

    #[test]
    fn a_sink_is_closed_once_nothing_reads_its_frames() {
        let (sink, frames) = FrameSink::new(2);
        assert!(!sink.is_closed());
        drop(frames);
        assert!(sink.is_closed());
    }

    #[test]
    fn a_failed_restart_holds_the_stream_to_its_own_limit_again() {
        let original = Fit {
            max_width: 10,
            max_height: 10,
            max_fps: 60,
            max_frame_bytes: Some(1_000),
        };
        let (sink, _rx) = FrameSink::limited(2, Some(original));
        sink.begin_stream(10, 10);
        assert_eq!(sink.frame_limit(), 1_000);
        let fit = Fit {
            max_width: 20,
            max_height: 20,
            ..original
        };
        let result = sink.restart_with_limit(&fit, || {
            assert_eq!(sink.frame_limit(), 1_000, "old encoder is still draining");
            sink.begin_stream(10, 10);
            assert_eq!(sink.frame_limit(), 250);
            sink.begin_stream(10, 10);
            assert_eq!(
                sink.frame_limit(),
                1_000,
                "old capture resumed before the error"
            );
            Err::<(), _>("restart failed")
        });
        assert!(result.is_err());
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
        assert_eq!(keyframes(&mut rx), [true, false, true]);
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
        let sized = |number: u64| VideoFrame {
            data: Vec::with_capacity(QUEUE_BYTES / 4),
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
    fn one_maximum_keyframe_fits_but_cannot_queue_another_frame() {
        let (tx, _rx) = decode_queue();
        let key = VideoFrame {
            data: vec![0; deskstream_proto::video::MAX_FRAME_BYTES],
            ..frame(0, true)
        };
        assert!(tx.push(key));
        assert!(!tx.push(frame(1, false)));
    }

    #[test]
    fn pending_frames_are_bounded_by_bytes_before_the_count_limit() {
        let (tx, _rx) = decode_queue();
        let mut sequencer = Sequencer::new(0);
        for number in 1..=3 {
            let result = sequencer.accept(
                VideoFrame {
                    data: Vec::with_capacity(MAX_PENDING_BYTES / 2),
                    ..frame(number, false)
                },
                &tx,
            );
            assert_eq!(
                result,
                if number < 3 {
                    Delivery::Delivered
                } else {
                    Delivery::NeedKeyframe
                }
            );
        }
        assert_eq!(sequencer.pending_bytes, 0);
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
