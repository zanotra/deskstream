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
use crate::transport;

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
    fps: f64,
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
    /// `bitrate` is what it takes when nothing holds it back, at `fps`.
    pub fn share(&self, slot: Slot, sink: &FrameSink, bitrate: u64, fps: u32) {
        let mut state = self.state();
        let stream = Stream {
            sink: sink.clone(),
            bitrate: bitrate as f64,
            fps: f64::from(fps),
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

    /// Waits until the client has all of the first frame.
    pub async fn first_arrived(&self) {
        loop {
            let mut acknowledged = std::pin::pin!(self.acknowledged.notified());
            acknowledged.as_mut().enable();
            {
                let pipe = &self.state().pipe;
                if pipe.written() > 0 && pipe.has_delivered(1) {
                    return;
                }
            }
            acknowledged.await;
        }
    }

    /// Puts a frame about to be written to `stream` in its place behind the older ones, and counts
    /// it until the client has all of it. A task of its own waits for that, so a video stream that
    /// closes halfway through the write, or after it, leaves no frame counted for good. The task
    /// ends with the connection at the latest.
    pub fn follow(
        self: &Arc<Self>,
        stream: &quinn::SendStream,
        slot: Slot,
        bytes: usize,
        keyframe: bool,
    ) {
        let now = Instant::now();
        let number = self.state().pipe.write(now, slot, bytes, keyframe);
        // Fails only for a stream already closed, which sends nothing.
        let _ = stream.set_priority(transport::video_priority(number));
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
                let stream = stream.as_ref()?;
                Some(Load {
                    full: stream.bitrate,
                    needs: pipe.frame(slot) * 8.0 * stream.fps,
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

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};
    use std::time::Duration;

    use tokio::net::UdpSocket;

    use super::*;
    use crate::identity::Identity;

    const FRAME: usize = 100_000;

    /// Carries packets between one client and `host`, except the first past `lost` bytes from the
    /// host. Returns where the client connects.
    async fn losing(host: SocketAddr, lost: usize) -> SocketAddr {
        let near = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let far = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        far.connect(host).await.unwrap();
        let address = near.local_addr().unwrap();
        // Ends with the test's runtime. A socket error here only loses a packet, as links do.
        tokio::spawn(async move {
            let (mut up, mut down) = ([0; 65_536], [0; 65_536]);
            let (mut client, mut seen) = (None, 0);
            loop {
                tokio::select! {
                    Ok((len, from)) = near.recv_from(&mut up) => {
                        client = Some(from);
                        let _ = far.send(&up[..len]).await;
                    }
                    Ok(len) = far.recv(&mut down) => {
                        let before = seen;
                        seen += len;
                        if !(before..seen).contains(&lost) {
                            let _ = near.send_to(&down[..len], client.unwrap()).await;
                        }
                    }
                }
            }
        });
        address
    }

    #[tokio::test]
    async fn a_lost_piece_of_a_frame_goes_ahead_of_newer_frames() {
        let host = Identity::generate().unwrap();
        let client = Identity::generate().unwrap();
        let endpoint =
            transport::host_endpoint(&host, SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let address = losing(endpoint.local_addr().unwrap(), FRAME / 2).await;
        let address = address.to_string();
        let (connected, accepted) = tokio::join!(
            transport::connect(&client, &address, Some(host.fingerprint())),
            async { endpoint.accept().await.unwrap().await.unwrap() }
        );
        let (connected, accepted) = (connected.unwrap(), accepted);
        let link = Link::new(accepted.clone());
        for number in 0..40u8 {
            let mut stream = accepted.open_uni().await.unwrap();
            link.follow(&stream, 0, FRAME, number == 0);
            stream.write_all(&vec![number; FRAME]).await.unwrap();
            stream.finish().unwrap();
        }
        let (arrived, mut arrivals) = tokio::sync::mpsc::unbounded_channel();
        for _ in 0..40 {
            let mut stream = connected.accept_uni().await.unwrap();
            let arrived = arrived.clone();
            tokio::spawn(async move {
                let frame = stream.read_to_end(FRAME).await.unwrap();
                let _ = arrived.send(frame[0]);
            });
        }
        let mut before = 0;
        while tokio::time::timeout(Duration::from_secs(10), arrivals.recv())
            .await
            .unwrap()
            .unwrap()
            != 0
        {
            before += 1;
        }
        // Those already on their way when the loss showed arrive first.
        assert!(
            before < 20,
            "{before} newer frames arrived before the first"
        );
    }
}
