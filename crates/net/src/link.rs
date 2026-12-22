//! What a session's streams share: the connection to the client. QUIC takes whole frames into
//! its own buffer long before the network carries them, so only the client's acknowledgements
//! say how far behind the link is. This holds frames back once it is too far behind, and the
//! streams' bitrates to what it carries.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use deskstream_proto::control::{MAX_STREAMS, Slot};
use tokio::sync::Notify;
use tracing::info;

use crate::error::{NetError, Result};
use crate::frames::FrameSink;
use crate::pipe::Pipe;
use crate::rate::{Load, Rate};

pub(crate) struct Link {
    connection: quinn::Connection,
    state: Mutex<State>,
    /// Wakes every stream waiting for the frames before its next one.
    acknowledged: Notify,
}

struct State {
    pipe: Pipe,
    rate: Rate,
    streams: [Option<Stream>; MAX_STREAMS],
}

struct Stream {
    sink: FrameSink,
    /// The bits a second it takes when nothing holds it back.
    bitrate: f64,
}

impl Stream {
    fn hold_to(&self, part: f64) {
        // The encoder rounds its own bitrate down, so a limit equal to it could fall just short.
        let limit = if part < 1.0 {
            (self.bitrate * part) as u32
        } else {
            u32::MAX
        };
        self.sink.limit_bitrate(limit);
    }
}

impl Link {
    pub fn new(connection: quinn::Connection) -> Arc<Self> {
        let pipe = Pipe::new(Instant::now(), connection.rtt());
        Arc::new(Self {
            connection,
            state: Mutex::new(State {
                pipe,
                rate: Rate::new(),
                streams: [const { None }; MAX_STREAMS],
            }),
            acknowledged: Notify::new(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Holds stream `slot`, whose frames `sink` takes, to its part of the link from here on.
    /// `bitrate` is what it takes when nothing holds it back.
    pub fn share(&self, slot: Slot, sink: &FrameSink, bitrate: u64) {
        let mut state = self.state();
        let stream = Stream {
            sink: sink.clone(),
            bitrate: bitrate as f64,
        };
        stream.hold_to(state.rate.part());
        state.streams[usize::from(slot)] = Some(stream);
    }

    pub fn leave(&self, slot: Slot) {
        self.state().streams[usize::from(slot)] = None;
    }

    /// Waits until the link is not too far behind for another frame. Once it was, a frame that
    /// `starts_over` waits until all it was behind on has arrived: nothing depends on what came
    /// before a keyframe, so sending it any sooner would only have it wait in the network.
    pub async fn room(&self, starts_over: impl Fn() -> bool) -> Result<()> {
        let mut behind = None;
        loop {
            let mut acknowledged = std::pin::pin!(self.acknowledged.notified());
            acknowledged.as_mut().enable();
            {
                let pipe = &self.state().pipe;
                let late = pipe.is_late(Instant::now());
                if late && behind.is_none() {
                    behind = Some(pipe.written());
                }
                let open = match behind {
                    Some(written) if starts_over() => pipe.has_delivered(written),
                    _ => !late,
                };
                if open {
                    return Ok(());
                }
            }
            tokio::select! {
                () = acknowledged => {}
                error = self.connection.closed() => return Err(NetError::from_connection(error)),
            }
        }
    }

    /// Counts a frame about to be written to `stream` until the client has all of it. A task of its
    /// own waits for that, so a video stream that closes halfway through the write, or after it,
    /// leaves no frame counted for good. The task ends with the connection at the latest.
    pub fn follow(
        self: &Arc<Self>,
        stream: &quinn::SendStream,
        slot: Slot,
        bytes: usize,
        keyframe: bool,
    ) {
        let now = Instant::now();
        let number = self.state().pipe.write(now, slot, bytes, keyframe);
        let link = Arc::clone(self);
        let stopped = stream.stopped();
        tokio::spawn(async move {
            // A client that refuses the frame, or is gone, leaves nothing to wait for either.
            let _ = stopped.await;
            link.arrived(number);
            link.acknowledged.notify_waiters();
        });
    }

    fn arrived(&self, number: u64) {
        let trip = self.connection.rtt();
        let now = Instant::now();
        let mut state = self.state();
        let State {
            pipe,
            rate,
            streams,
        } = &mut *state;
        let Some(arrival) = pipe.acknowledge(now, trip, number) else {
            return;
        };
        let loads: Vec<Load> = (0..)
            .zip(streams.iter())
            .filter_map(|(slot, stream)| {
                Some(Load {
                    full: stream.as_ref()?.bitrate,
                    carried: pipe.carried(now, slot),
                })
            })
            .collect();
        let before = rate.part();
        rate.arrived(now, arrival, &loads);
        let part = rate.part();
        if part == before {
            return;
        }
        for stream in streams.iter().flatten() {
            stream.hold_to(part);
        }
        if part < before {
            info!(
                link_mbps = arrival.speed / 1e6,
                percent = part * 100.0,
                "the link carries less than the video; lowering the bitrate"
            );
        } else if part == 1.0 {
            info!("the link carries the video at its full bitrate again");
        }
    }
}
