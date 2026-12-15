//! Keeping video moving without letting it queue. Every encoded frame depends on the one before
//! it until the next keyframe, so a frame may only be skipped together with everything up to a
//! keyframe. [`FrameSink`] applies that at the host when the network falls behind the encoder,
//! and [`Sequencer`] at the client when frames finish out of order or the decoder falls behind.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Instant;

use bytes::Bytes;
use macstream_proto::control::Codec;
use tokio::sync::{Notify, mpsc};

/// One encoded picture from the host's encoder, in Annex B form with parameter sets ahead of
/// every keyframe.
#[derive(Clone, Debug)]
pub struct EncodedFrame {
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
    /// The capture stopped for good; holds its signal until the session waits for it.
    stopped: Notify,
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
        let (tx, rx) = mpsc::channel(capacity);
        // A session starts broken: the client can only begin decoding at a keyframe.
        let state = Arc::new(SinkState {
            broken: AtomicBool::new(true),
            keyframe_wanted: AtomicBool::new(true),
            dropped: AtomicU32::new(0),
            stopped: Notify::new(),
        });
        (Self { tx, state }, rx)
    }

    /// Queues a frame, or drops it when the network has not taken the previous ones yet. A drop
    /// asks the encoder for a keyframe and discards later frames until it arrives.
    pub fn push(&self, frame: EncodedFrame) {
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

    /// Reports that the capture stopped and will send nothing more, which ends the session.
    pub fn capture_stopped(&self) {
        self.state.stopped.notify_one();
    }

    pub(crate) async fn stopped(&self) {
        self.state.stopped.notified().await;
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

/// Puts frames back in order and hands them to the decoder. Frames travel on separate streams,
/// so a large keyframe can finish after the small frame that follows it.
pub(crate) struct Sequencer {
    next: u64,
    pending: BTreeMap<u64, VideoFrame>,
    pending_bytes: usize,
    /// A frame was lost or the decoder's queue overflowed: skip to the next keyframe.
    skipping: bool,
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
    pub fn new() -> Self {
        Self {
            next: 0,
            pending: BTreeMap::new(),
            pending_bytes: 0,
            skipping: false,
        }
    }

    /// Accepts a finished frame and forwards every frame now in sequence.
    pub fn accept(&mut self, frame: VideoFrame, out: &mpsc::Sender<VideoFrame>) -> Delivery {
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
        while let Some(frame) = self.pending.remove(&self.next) {
            self.next += 1;
            self.pending_bytes -= frame.data.len();
            if frame.keyframe {
                self.skipping = false;
            } else if self.skipping {
                continue;
            }
            if let Err(mpsc::error::TrySendError::Full(_)) = out.try_send(frame) {
                self.skipping = true;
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
        self.skipping = true;
        Delivery::NeedKeyframe
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(keyframe: bool) -> EncodedFrame {
        EncodedFrame {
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
        }
    }

    fn numbers(rx: &mut mpsc::Receiver<VideoFrame>) -> Vec<u64> {
        let mut out = Vec::new();
        while let Ok(frame) = rx.try_recv() {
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
        let (tx, mut rx) = mpsc::channel(8);
        let mut sequencer = Sequencer::new();
        sequencer.accept(frame(1, false), &tx);
        assert!(numbers(&mut rx).is_empty());
        sequencer.accept(frame(0, true), &tx);
        sequencer.accept(frame(2, false), &tx);
        assert_eq!(numbers(&mut rx), [0, 1, 2]);
    }

    #[test]
    fn keyframe_skips_frames_still_in_flight() {
        let (tx, mut rx) = mpsc::channel(8);
        let mut sequencer = Sequencer::new();
        sequencer.accept(frame(0, true), &tx);
        sequencer.accept(frame(2, false), &tx);
        sequencer.accept(frame(3, true), &tx);
        sequencer.accept(frame(1, false), &tx);
        sequencer.accept(frame(4, false), &tx);
        assert_eq!(numbers(&mut rx), [0, 3, 4]);
    }

    #[test]
    fn overflowing_decoder_skips_to_the_next_keyframe() {
        let (tx, mut rx) = mpsc::channel(2);
        let mut sequencer = Sequencer::new();
        sequencer.accept(frame(0, true), &tx);
        sequencer.accept(frame(1, false), &tx);
        assert!(matches!(
            sequencer.accept(frame(2, false), &tx),
            Delivery::NeedKeyframe
        ));
        assert_eq!(numbers(&mut rx), [0, 1]);
        sequencer.accept(frame(3, false), &tx);
        sequencer.accept(frame(4, true), &tx);
        assert_eq!(numbers(&mut rx), [4]);
    }

    #[test]
    fn a_frame_that_never_comes_skips_to_the_next_keyframe() {
        let (tx, mut rx) = mpsc::channel(64);
        let mut sequencer = Sequencer::new();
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
        let (tx, mut rx) = mpsc::channel(8);
        let mut sequencer = Sequencer::new();
        sequencer.accept(frame(0, true), &tx);
        assert_eq!(sequencer.lost(), Delivery::NeedKeyframe);
        sequencer.accept(frame(2, false), &tx);
        sequencer.accept(frame(1, false), &tx);
        sequencer.accept(frame(3, true), &tx);
        assert_eq!(numbers(&mut rx), [0, 3]);
    }
}
