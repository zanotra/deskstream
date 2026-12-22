//! What a session's streams share: the connection to the client. QUIC takes whole frames into
//! its own buffer long before the network carries them, so only the client's acknowledgements
//! say how far behind the link is. This holds frames back once it is too far behind.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;

use tokio::sync::Notify;

use crate::error::{NetError, Result};
use crate::pipe::Pipe;

pub(crate) struct Link {
    connection: quinn::Connection,
    pipe: Mutex<Pipe>,
    /// Wakes every stream waiting for the frames before its next one.
    acknowledged: Notify,
}

impl Link {
    pub fn new(connection: quinn::Connection) -> Arc<Self> {
        let pipe = Pipe::new(Instant::now(), connection.rtt());
        Arc::new(Self {
            connection,
            pipe: Mutex::new(pipe),
            acknowledged: Notify::new(),
        })
    }

    fn pipe(&self) -> MutexGuard<'_, Pipe> {
        self.pipe.lock().unwrap_or_else(PoisonError::into_inner)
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
                let pipe = self.pipe();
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
    pub fn follow(self: &Arc<Self>, stream: &quinn::SendStream, bytes: usize, keyframe: bool) {
        let number = self.pipe().write(Instant::now(), bytes, keyframe);
        let link = Arc::clone(self);
        let stopped = stream.stopped();
        tokio::spawn(async move {
            // A client that refuses the frame, or is gone, leaves nothing to wait for either.
            let _ = stopped.await;
            let trip = link.connection.rtt();
            link.pipe().acknowledge(Instant::now(), trip, number);
            link.acknowledged.notify_waiters();
        });
    }
}
