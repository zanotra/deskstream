//! A session's video streams: each one's platform stream, frame sink, sender and the tasks that
//! change it. Streams open one at a time, so each opens knowing what the others take.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use deskstream_proto::CloseCode;
use deskstream_proto::control::{
    Display, DisplayId, Fit, HostMessage, MAX_SESSION_BITRATE, MAX_STREAMS, MIN_STREAM_BITRATE,
    Slot, StreamInfo, Target, VideoFormat,
};
use deskstream_proto::video::{FrameHeader, first_frame};
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};
use tracing::{info, warn};

use crate::error::{NetError, Result};
use crate::fit::adapt_stream;
use crate::frames::{EncodedFrame, FrameSink, HOST_QUEUE, Stop, client_limit};
use crate::host::{PlatformSession, PlatformStream, View};
use crate::switch::{check_target, move_off, show_displays, still_shows};

/// Keyframes are large; a client asking repeatedly gets at most one per interval and stream.
const KEYFRAME_INTERVAL: Duration = Duration::from_millis(250);

/// What a stream's switches and restarts share, one at a time.
#[derive(Clone)]
pub(crate) struct Changing {
    pub stream: Arc<dyn PlatformStream>,
    lock: Arc<Mutex<()>>,
    pub slot: Slot,
    pub sink: FrameSink,
    /// The stream as the client last heard of it.
    pub info: Arc<watch::Sender<StreamInfo>>,
    messages: mpsc::Sender<HostMessage>,
}

impl Changing {
    /// Runs `work` on a blocking thread while holding the stream's lock, so changes to it never
    /// overlap, and a session that ends meanwhile waits for it. None when `work` panicked.
    pub async fn exclusive<T: Send + 'static>(
        &self,
        work: impl FnOnce(&dyn PlatformStream) -> T + Send + 'static,
    ) -> Option<T> {
        let busy = Arc::clone(&self.lock).lock_owned().await;
        let stream = Arc::clone(&self.stream);
        tokio::task::spawn_blocking(move || {
            let done = work(&*stream);
            // The stream first: once `busy` goes, the session may drop the last reference, which
            // must stop the capture on its own blocking thread.
            drop(stream);
            drop(busy);
            done
        })
        .await
        .ok()
    }

    /// Records that the stream is now `info` and tells the client. False once the client is
    /// gone.
    pub async fn changed(&self, info: StreamInfo) -> bool {
        self.info.send_replace(info);
        self.tell(HostMessage::StreamChanged {
            slot: self.slot,
            info,
        })
        .await
    }

    pub async fn tell(&self, message: HostMessage) -> bool {
        self.messages.send(message).await.is_ok()
    }
}

/// One open stream.
struct Open {
    /// Which of its slot's openings it is.
    opening: u32,
    changing: Changing,
    show: watch::Sender<Option<Target>>,
    /// The video the client asked for last, which [`adapt_stream`] restarts the stream in.
    video: watch::Sender<Option<(Vec<VideoFormat>, Fit)>>,
    keyframes: KeyframePacer,
    tasks: Vec<JoinHandle<()>>,
}

/// The stream starting now.
struct Starting {
    slot: Slot,
    opening: u32,
    /// The client closed it meanwhile.
    closed: bool,
    task: JoinHandle<Result<Started, String>>,
}

pub(crate) struct Started {
    stream: Arc<dyn PlatformStream>,
    sink: FrameSink,
    frames: mpsc::Receiver<EncodedFrame>,
    info: StreamInfo,
    fit: Fit,
}

pub(crate) struct Streams {
    platform: Arc<dyn PlatformSession>,
    /// The formats this machine encodes.
    encodable: Vec<VideoFormat>,
    /// The formats both sides could use as the session started, the client's favourite first.
    formats: Vec<VideoFormat>,
    connection: quinn::Connection,
    epoch: Instant,
    displays: watch::Receiver<Vec<Display>>,
    /// The displays made for the session as it started, which the host may not list yet.
    made: Arc<[DisplayId]>,
    makes_displays: bool,
    messages: mpsc::Sender<HostMessage>,
    /// Where each stream says it stopped for good.
    stopped: mpsc::Sender<Stopped>,
    stopped_rx: mpsc::Receiver<Stopped>,
    /// The client's limit on each stream's bitrate.
    max_bitrate: Option<u32>,
    /// The `Open`s each slot has had, as [`first_frame`] counts them.
    openings: [u32; MAX_STREAMS],
    /// Held by a slot's stream while it stops and by the next while it starts, so the platform
    /// never has two of a slot's streams at once.
    slots: [Arc<Mutex<()>>; MAX_STREAMS],
    open: HashMap<Slot, Open>,
    /// Asked for and not started yet, in order.
    waiting: VecDeque<Waiting>,
    starting: Option<Starting>,
    /// Streams being stopped, which the session waits for before it ends.
    closing: JoinSet<()>,
}

struct Waiting {
    slot: Slot,
    opening: u32,
    view: View,
}

/// A stream's capture stopped for good.
pub(crate) struct Stopped {
    slot: Slot,
    opening: u32,
    code: CloseCode,
}

/// What happened to the session's streams, for [`Streams::handle`].
pub(crate) enum Event {
    Started(Slot, Result<Started, String>),
    Stopped(Stopped),
}

/// What [`Streams::new`] needs from the session.
pub(crate) struct Session {
    pub platform: Arc<dyn PlatformSession>,
    pub encodable: Vec<VideoFormat>,
    pub formats: Vec<VideoFormat>,
    pub connection: quinn::Connection,
    pub epoch: Instant,
    pub displays: watch::Receiver<Vec<Display>>,
    /// The displays made for the session as it started.
    pub made: Arc<[DisplayId]>,
    pub makes_displays: bool,
    pub messages: mpsc::Sender<HostMessage>,
    /// The client's limit on each stream's bitrate.
    pub max_bitrate: Option<u32>,
}

impl Streams {
    pub fn new(session: Session) -> Self {
        let (stopped, stopped_rx) = mpsc::channel(MAX_STREAMS);
        Self {
            platform: session.platform,
            encodable: session.encodable,
            formats: session.formats,
            connection: session.connection,
            epoch: session.epoch,
            displays: session.displays,
            made: session.made,
            makes_displays: session.makes_displays,
            messages: session.messages,
            stopped,
            stopped_rx,
            max_bitrate: session.max_bitrate,
            openings: [0; MAX_STREAMS],
            slots: std::array::from_fn(|_| Arc::new(Mutex::new(()))),
            open: HashMap::new(),
            waiting: VecDeque::new(),
            starting: None,
            closing: JoinSet::new(),
        }
    }

    /// Opens stream 0, which the session starts with, showing `target`, and returns it.
    pub async fn open_first(
        &mut self,
        target: Option<Target>,
        fit: Fit,
    ) -> Result<StreamInfo, String> {
        let view = View {
            target,
            fit,
            max_bitrate: self.max_bitrate,
        };
        let started = start(
            Arc::clone(&self.platform),
            0,
            view,
            self.formats.clone(),
            Arc::clone(&self.slots[0]),
        )
        .await?;
        let info = started.info;
        self.join(0, 0, started);
        Ok(info)
    }

    /// The client asked for another stream. A refusal goes back as `Closed`.
    pub async fn ask_open(&mut self, slot: Slot, target: Option<Target>, fit: Fit) {
        let opening = self.openings.get_mut(usize::from(slot)).map(|opening| {
            *opening += 1;
            *opening
        });
        let busy = self.open.contains_key(&slot)
            || self.waiting.iter().any(|waiting| waiting.slot == slot)
            // One closed while starting is stopped as it finishes, before the next starts.
            || self
                .starting
                .as_ref()
                .is_some_and(|starting| starting.slot == slot && !starting.closed);
        let refusal = if opening.is_none() {
            Some(format!(
                "a session has streams 0 to {}, not {slot}",
                MAX_STREAMS - 1
            ))
        } else if busy {
            Some(format!("stream {slot} is open already"))
        } else {
            target.and_then(|target| {
                check_target(
                    &target,
                    &self.displays.borrow(),
                    &self.made,
                    self.makes_displays,
                )
                .err()
            })
        };
        if let Some(reason) = refusal {
            // A slot out of range has no openings, and the client counts it as 0 too.
            self.refuse(slot, opening.unwrap_or_default(), reason).await;
            return;
        }
        let view = View {
            target,
            fit,
            max_bitrate: None,
        };
        self.waiting.push_back(Waiting {
            slot,
            // Checked above.
            opening: opening.unwrap_or_default(),
            view,
        });
        self.start_next().await;
    }

    /// Starts the next stream waiting, when none is starting, with what bitrate the others
    /// leave it.
    async fn start_next(&mut self) {
        while self.starting.is_none() {
            let Some(Waiting {
                slot,
                opening,
                mut view,
            }) = self.waiting.pop_front()
            else {
                return;
            };
            let taken: u64 = self
                .open
                .values()
                .map(|open| u64::from(open.changing.info.borrow().bitrate))
                .sum();
            let left = u64::from(MAX_SESSION_BITRATE).saturating_sub(taken);
            if left < u64::from(MIN_STREAM_BITRATE) {
                let reason = format!(
                    "the session's streams already take {} of its {} Mbps",
                    taken / 1_000_000,
                    MAX_SESSION_BITRATE / 1_000_000
                );
                self.refuse(slot, opening, reason).await;
                continue;
            }
            let left = u32::try_from(left).unwrap_or(u32::MAX);
            view.max_bitrate = Some(self.max_bitrate.map_or(left, |max| max.min(left)));
            let task = tokio::spawn(start(
                Arc::clone(&self.platform),
                slot,
                view,
                self.formats.clone(),
                Arc::clone(&self.slots[usize::from(slot)]),
            ));
            self.starting = Some(Starting {
                slot,
                opening,
                closed: false,
                task,
            });
        }
    }

    /// Waits for the stream starting now to start, or for a capture to stop. Cancel-safe, so the
    /// session can wait on the client beside it; [`Streams::handle`] then takes what happened.
    pub async fn next(&mut self) -> Event {
        let Self {
            starting,
            stopped_rx,
            ..
        } = self;
        let started = async {
            match starting {
                Some(starting) => {
                    let started = (&mut starting.task)
                        .await
                        .unwrap_or_else(|_| Err("the capture crashed while starting".to_owned()));
                    (starting.slot, started)
                }
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            (slot, started) = started => Event::Started(slot, started),
            // Never None: the streams hold a sender.
            Some(stopped) = stopped_rx.recv() => Event::Stopped(stopped),
        }
    }

    /// Takes in what [`Streams::next`] returned. Some when stream 0's capture stopped, which
    /// ends the session.
    pub async fn handle(&mut self, event: Event) -> Option<CloseCode> {
        match event {
            Event::Started(slot, started) => self.finish_start(slot, started).await,
            Event::Stopped(Stopped {
                slot,
                opening,
                code,
            }) => {
                // A stream closed since has nothing more to say.
                if self.open.get(&slot)?.opening != opening {
                    return None;
                }
                if slot == 0 {
                    return Some(code);
                }
                warn!(slot, reason = code.reason(), "a stream's capture stopped");
                self.close(slot);
                let reason = code.reason().to_owned();
                let _ = self
                    .messages
                    .send(HostMessage::Closed {
                        slot,
                        opening,
                        reason,
                    })
                    .await;
            }
        }
        None
    }

    async fn finish_start(&mut self, slot: Slot, started: Result<Started, String>) {
        let Some(starting) = self.starting.take() else {
            return;
        };
        let (closed, opening) = (starting.closed, starting.opening);
        match started {
            Ok(started) if closed => self.stop(slot, started.stream, Vec::new(), None),
            Ok(started) => {
                let info = started.info;
                info!(
                    slot,
                    display = info.display.0,
                    width = info.width,
                    height = info.height,
                    fps = info.fps,
                    "opened a stream"
                );
                self.join(slot, opening, started);
                let _ = self
                    .messages
                    .send(HostMessage::Opened {
                        slot,
                        opening,
                        info,
                    })
                    .await;
            }
            Err(reason) if closed => warn!(slot, %reason, "a stream closed while starting failed"),
            Err(reason) => self.refuse(slot, opening, reason).await,
        }
        self.start_next().await;
    }

    async fn refuse(&self, slot: Slot, opening: u32, reason: String) {
        warn!(slot, %reason, "could not open a stream");
        let _ = self
            .messages
            .send(HostMessage::Closed {
                slot,
                opening,
                reason,
            })
            .await;
    }

    /// Adds a started stream, its slot's `opening`th, to the session and starts its tasks.
    fn join(&mut self, slot: Slot, opening: u32, started: Started) {
        let Started {
            stream,
            sink,
            frames,
            info,
            fit,
        } = started;
        let changing = Changing {
            stream,
            lock: Arc::new(Mutex::new(())),
            slot,
            sink: sink.clone(),
            info: Arc::new(watch::Sender::new(info)),
            messages: self.messages.clone(),
        };
        let (show, shows) = watch::channel(None);
        let (video, wanted) = watch::channel(None);
        let stopped = self.stopped.clone();
        let tasks = vec![
            tokio::spawn({
                let (connection, sink, epoch) = (self.connection.clone(), sink.clone(), self.epoch);
                async move {
                    // A send that fails means the connection closed, which ends the session.
                    let first = first_frame(opening);
                    let _ = send_video(connection, frames, sink, epoch, slot, first).await;
                }
            }),
            tokio::spawn(show_displays(
                changing.clone(),
                shows,
                self.displays.clone(),
                Arc::clone(&self.made),
                self.makes_displays,
            )),
            tokio::spawn(adapt_stream(
                changing.clone(),
                self.encodable.clone(),
                self.formats.clone(),
                fit,
                wanted,
            )),
            tokio::spawn({
                let (changing, displays) = (changing.clone(), self.displays.clone());
                async move {
                    let stop = loop {
                        let stop = sink.stopped().await;
                        let Stop::DisplayGone(gone) = stop else {
                            break stop;
                        };
                        // From the capture of a display the stream has since left.
                        if !still_shows(&changing, gone).await {
                            continue;
                        }
                        // Stream 0 lasts as long as the session, so it moves rather than ends.
                        if slot != 0 || !move_off(&changing, displays.clone(), gone).await {
                            break stop;
                        }
                    };
                    let code = stop.code();
                    let _ = stopped
                        .send(Stopped {
                            slot,
                            opening,
                            code,
                        })
                        .await;
                }
            }),
        ];
        self.open.insert(
            slot,
            Open {
                opening,
                changing,
                show,
                video,
                keyframes: KeyframePacer::default(),
                tasks,
            },
        );
    }

    /// Restarts stream `slot` in the first of `formats` this machine encodes, sized to `fit`, or
    /// says it is not open.
    pub async fn video(&self, slot: Slot, formats: Vec<VideoFormat>, fit: Fit) {
        match self.open.get(&slot) {
            Some(open) => {
                open.video.send_replace(Some((formats, fit)));
            }
            None => {
                let reason = format!("stream {slot} is not open");
                let _ = self
                    .messages
                    .send(HostMessage::VideoRefused { slot, reason })
                    .await;
            }
        }
    }

    /// Moves stream `slot` to `target`, or says it is not open.
    pub async fn show(&self, slot: Slot, target: Target) {
        match self.open.get(&slot) {
            Some(open) => {
                open.show.send_replace(Some(target));
            }
            None => {
                let reason = format!("stream {slot} is not open");
                let _ = self
                    .messages
                    .send(HostMessage::ShowRefused {
                        slot,
                        target,
                        reason,
                    })
                    .await;
            }
        }
    }

    pub fn request_keyframe(&mut self, slot: Slot) {
        if let Some(open) = self.open.get_mut(&slot) {
            open.keyframes.request(&open.changing.sink);
        }
    }

    /// Closes stream `slot`, wherever it is in opening. Stream 0 lasts as long as the session.
    pub fn close(&mut self, slot: Slot) {
        if slot == 0 {
            warn!("the client asked to close stream 0, which lasts as long as the session");
            return;
        }
        self.waiting.retain(|waiting| waiting.slot != slot);
        if let Some(starting) = &mut self.starting
            && starting.slot == slot
        {
            starting.closed = true;
        }
        if let Some(open) = self.open.remove(&slot) {
            info!(slot, "closed a stream");
            open.tasks.iter().for_each(JoinHandle::abort);
            self.stop(
                slot,
                open.changing.stream,
                open.tasks,
                Some(open.changing.lock),
            );
        }
    }

    /// Stops stream `slot` once its tasks have ended and any change to it is done. The session
    /// waits for it before it ends, and the slot's next stream until it is gone.
    fn stop(
        &mut self,
        slot: Slot,
        stream: Arc<dyn PlatformStream>,
        tasks: Vec<JoinHandle<()>>,
        lock: Option<Arc<Mutex<()>>>,
    ) {
        // Taken now, before any later start of the slot can ask for it: only a start holds it
        // otherwise, and the slot's stream has started.
        let held = Arc::clone(&self.slots[usize::from(slot)]).try_lock_owned();
        let slot_lock = Arc::clone(&self.slots[usize::from(slot)]);
        while self.closing.try_join_next().is_some() {}
        self.closing.spawn(async move {
            let _held = match held {
                Ok(held) => held,
                Err(_) => slot_lock.lock_owned().await,
            };
            for task in tasks {
                let _ = task.await;
            }
            if let Some(lock) = lock {
                let _ = lock.lock().await;
            }
            // Stopping a capture may wait on the OS.
            let _ = tokio::task::spawn_blocking(move || drop(stream)).await;
        });
    }

    /// Ends every stream's tasks and returns the streams, for the session to stop before it
    /// stops itself. A stream starting or stopping is waited for.
    pub async fn end(mut self) -> Vec<Arc<dyn PlatformStream>> {
        let mut streams = Vec::new();
        for open in self.open.values() {
            open.tasks.iter().for_each(JoinHandle::abort);
        }
        for (_, open) in self.open.drain() {
            for task in open.tasks {
                let _ = task.await;
            }
            // A restart or a switch cannot be aborted, so it is waited for.
            let _ = open.changing.lock.lock().await;
            streams.push(open.changing.stream);
        }
        if let Some(starting) = self.starting.take()
            && let Ok(Ok(started)) = starting.task.await
        {
            streams.push(started.stream);
        }
        while self.closing.join_next().await.is_some() {}
        streams
    }
}

/// Starts stream `slot` showing `view` on a blocking thread, sending only one of `formats`, once
/// the slot's last stream is gone.
async fn start(
    platform: Arc<dyn PlatformSession>,
    slot: Slot,
    view: View,
    formats: Vec<VideoFormat>,
    slot_lock: Arc<Mutex<()>>,
) -> Result<Started, String> {
    let held = slot_lock.lock_owned().await;
    let fit = view.fit;
    let (sink, frames) = FrameSink::limited(HOST_QUEUE, client_limit(&fit));
    let starting = sink.clone();
    let started = tokio::task::spawn_blocking(move || {
        let _held = held;
        let stream: Arc<dyn PlatformStream> = platform.open(slot, &view, starting)?.into();
        let info = stream.info();
        if !formats.contains(&info.format) {
            // Dropped here, on this blocking thread, which stops its capture.
            return Err(format!(
                "the host started {}, which was not asked for",
                info.format.name()
            ));
        }
        Ok((stream, info))
    })
    .await
    .unwrap_or_else(|_| Err("the capture crashed while starting".to_owned()))?;
    let (stream, info) = started;
    Ok(Started {
        stream,
        sink,
        frames,
        info,
        fit,
    })
}

async fn send_video(
    connection: quinn::Connection,
    mut frames: mpsc::Receiver<EncodedFrame>,
    sink: FrameSink,
    epoch: Instant,
    slot: Slot,
    first: u64,
) -> Result<()> {
    let mut number = first;
    while let Some(frame) = frames.recv().await {
        // Opened first, so waiting for stream credit counts as queueing, not network.
        let mut stream = connection
            .open_uni()
            .await
            .map_err(NetError::from_connection)?;
        let now = Instant::now();
        let header = FrameHeader {
            slot,
            number,
            sent_us: micros(now - epoch),
            encode_us: frame.encode_us,
            queue_us: micros(now - frame.encoded_at) as u32,
            host_dropped: sink.dropped(),
            codec: frame.codec,
            keyframe: frame.keyframe,
        };
        // Queue header and payload together so the first packet carries frame data rather than a
        // 29-byte header on its own.
        let mut chunks = [bytes::Bytes::copy_from_slice(&header.encode()), frame.data];
        stream.write_all_chunks(&mut chunks).await?;
        // Finishing only fails on a stream already reset, which ends the session anyway.
        let _ = stream.finish();
        number += 1;
    }
    Ok(())
}

pub(crate) fn micros(duration: Duration) -> u64 {
    duration.as_micros() as u64
}

/// Spaces out one stream's keyframes.
#[derive(Default)]
struct KeyframePacer {
    last: Option<tokio::time::Instant>,
    deferred: Arc<AtomicBool>,
}

impl KeyframePacer {
    fn request(&mut self, sink: &FrameSink) {
        let now = tokio::time::Instant::now();
        match self.last {
            // Too soon for another, but never dropped: the client may still be waiting when the
            // one it got arrived too late to use.
            Some(at) if now < at + KEYFRAME_INTERVAL => {
                if !self.deferred.swap(true, Ordering::AcqRel) {
                    let due = at + KEYFRAME_INTERVAL;
                    self.last = Some(due);
                    let (sink, deferred) = (sink.clone(), Arc::clone(&self.deferred));
                    tokio::spawn(async move {
                        tokio::time::sleep_until(due).await;
                        deferred.store(false, Ordering::Release);
                        sink.request_keyframe();
                    });
                }
            }
            _ => {
                self.last = Some(now);
                sink.request_keyframe();
            }
        }
    }
}
