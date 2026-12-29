//! A session's video streams: each one's platform stream, frame sink, sender and controller.
//! Streams open one at a time, so each opens knowing what the others take.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use deskstream_proto::CloseCode;
use deskstream_proto::control::{
    Display, DisplayId, Fit, HostMessage, MAX_SESSION_BITRATE, MAX_STREAMS, MIN_STREAM_BITRATE,
    Slot, StreamInfo, Target, VideoFormat,
};
use deskstream_proto::video::{FrameHeader, HEADER_LEN, first_frame};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant as Deadline, sleep_until};
use tracing::{info, warn};

use crate::error::{NetError, Result};
use crate::fit::Video;
use crate::frames::{EncodedFrames, FrameSink, HOST_QUEUE, Stop};
use crate::host::{PlatformSession, PlatformStream, View};
use crate::link::Link;
use crate::switch::{Displays, check_target};

/// Keyframes are large; a client asking repeatedly gets at most one per interval and stream.
const KEYFRAME_INTERVAL: Duration = Duration::from_millis(250);

/// Only this task changes the platform stream and publishes its results. It returns
/// the capture to the session for teardown after the last blocking call completes.
pub(crate) struct Controller {
    stream: Arc<dyn PlatformStream>,
    pub slot: Slot,
    pub sink: FrameSink,
    info: watch::Sender<StreamInfo>,
    messages: mpsc::Sender<HostMessage>,
    pub video: Video,
    pub displays: Displays,
    link: Arc<Link>,
    paused: bool,
}

struct Requests {
    show: watch::Receiver<Option<Target>>,
    video: watch::Receiver<Option<(Vec<VideoFormat>, Fit)>>,
    keyframe: watch::Receiver<()>,
    paused: watch::Receiver<bool>,
}

impl Controller {
    async fn run(
        mut self,
        requests: Requests,
        opening: u32,
        stopped: mpsc::Sender<Stopped>,
    ) -> Arc<dyn PlatformStream> {
        if let Some(stop) = self.drive(requests).await {
            let event = Stopped {
                slot: self.slot,
                opening,
                code: stop.code(),
            };
            // A closed stream no longer needs a stop report.
            tokio::select! {
                _ = stopped.send(event) => {}
                () = self.info.closed() => {}
            }
        }
        self.stream
    }

    async fn drive(&mut self, mut requests: Requests) -> Option<Stop> {
        let control = self.sink.control();
        let mut keyframes = KeyframePacer::default();
        while !self.info.is_closed() {
            // Restarting a lost display can stop capture for good. Leave requests
            // pending until a switch or the move to the main display succeeds.
            let can_restart = !self.displays.is_lost();
            tokio::select! {
                () = self.info.closed() => break,
                stop = control.stopped() => match stop {
                    Stop::DisplayGone(gone) if self.current().display != gone => continue,
                    Stop::DisplayGone(gone) if self.slot == 0 => self.displays.lost(gone),
                    stop => return Some(stop),
                },
                () = self.displays.caught_up() => {
                    if let Some(stop) = self.move_off().await {
                        return Some(stop);
                    }
                }
                Ok(()) = requests.show.changed() => {
                    let target = *requests.show.borrow_and_update();
                    if let Some(target) = target {
                        self.show(target).await;
                    }
                }
                () = control.main_wanted() => {
                    if let Some(id) = self.displays.main() {
                        self.show(Target::Display(id)).await;
                    }
                }
                Ok(()) = requests.video.changed(), if can_restart => {
                    let asked = requests.video.borrow_and_update().clone();
                    if let Some((formats, fit)) = asked {
                        self.want(&formats, fit).await;
                    }
                }
                () = control.refit_wanted(), if can_restart => self.refit().await,
                bytes = self.sink.oversized(), if can_restart && self.video.retry.is_none() => {
                    self.shrink(bytes).await;
                }
                () = due(self.video.retry) => {
                    self.video.retry = None;
                    self.sink.request_fresh_keyframe();
                }
                Ok(()) = requests.paused.changed() => {
                    if *requests.paused.borrow_and_update() {
                        keyframes.due = None;
                        self.set_paused(true).await;
                    } else if self.paused {
                        keyframes.request();
                    }
                }
                // A paused stream starts over with one anyway.
                Ok(()) = requests.keyframe.changed() => if !self.paused {
                    keyframes.request();
                },
                () = due(keyframes.due) => {
                    keyframes.sent();
                    if self.paused {
                        // Resuming makes the keyframe, so clients that pause and resume quickly
                        // get no more of them, and restart the capture no more often.
                        self.set_paused(false).await;
                    } else {
                        self.sink.request_keyframe();
                    }
                }
            };
        }
        None
    }

    pub fn current(&self) -> StreamInfo {
        *self.info.borrow()
    }

    /// Stops the capture or starts it again. One that cannot start reports that as one that
    /// stopped. What the link carries of a stream that sends nothing goes to the others by itself.
    async fn set_paused(&mut self, paused: bool) {
        if self.paused == paused || self.info.is_closed() {
            return;
        }
        self.paused = paused;
        if paused {
            self.sink.pause();
        } else {
            self.sink.resume();
        }
        let stream = Arc::clone(&self.stream);
        let done = tokio::task::spawn_blocking(move || stream.set_paused(paused)).await;
        info!(
            slot = self.slot,
            paused, "the client paused or resumed a stream"
        );
        if done.is_err() {
            warn!(
                slot = self.slot,
                paused, "the capture crashed while pausing or resuming"
            );
            self.sink.capture_stopped();
        }
    }

    /// A successful platform call always publishes before the next change can start. `divisor` is
    /// the bitrate divisor `work` leaves the stream with.
    pub async fn change(
        &mut self,
        gone: Option<String>,
        divisor: u32,
        work: impl FnOnce(&dyn PlatformStream) -> Result<StreamInfo, String> + Send + 'static,
    ) -> Result<(), String> {
        // A close can race a ready request or arrive between format attempts.
        if self.info.is_closed() {
            return Ok(());
        }
        let stream = Arc::clone(&self.stream);
        let begun = self.sink.streams_begun();
        let info = tokio::task::spawn_blocking(move || work(&*stream))
            .await
            .map_err(|_| format!("stream {} change did not finish", self.slot))??;
        self.video.divisor = divisor;
        let bitrate = u64::from(info.bitrate) * u64::from(divisor);
        self.link.share(self.slot, &self.sink, bitrate, info.fps);
        // Only a stream begun anew brings the keyframe the retry would ask for. A platform can
        // also find nothing to change, or change the rate of the encoder it runs.
        if self.sink.streams_begun() != begun {
            self.video.retry = None;
        }
        let previous = self.info.send_replace(info);
        if previous.display != info.display {
            self.displays.moved();
        }
        let slot = self.slot;
        let message = match gone {
            Some(gone) => HostMessage::StreamMoved { slot, info, gone },
            None if previous == info => return Ok(()),
            None => HostMessage::StreamChanged { slot, info },
        };
        info!(
            slot,
            display = info.display.0,
            format = info.format.name(),
            width = info.width,
            height = info.height,
            fps = info.fps,
            "the stream changed"
        );
        self.tell(message).await;
        Ok(())
    }

    pub async fn tell(&self, message: HostMessage) {
        // Closing the stream must also interrupt a blocked control send.
        tokio::select! {
            biased;
            () = self.info.closed() => {}
            _ = self.messages.send(message) => {}
        }
    }
}

async fn due(deadline: Option<Deadline>) {
    match deadline {
        Some(at) => sleep_until(at).await,
        None => std::future::pending().await,
    }
}

struct Open {
    opening: u32,
    info: watch::Receiver<StreamInfo>,
    show: watch::Sender<Option<Target>>,
    video: watch::Sender<Option<(Vec<VideoFormat>, Fit)>>,
    keyframe: watch::Sender<()>,
    paused: watch::Sender<bool>,
    sender: JoinHandle<()>,
    controller: JoinHandle<Arc<dyn PlatformStream>>,
}

impl Open {
    fn stop(self, slot: Slot) -> impl Future<Output = Option<Arc<dyn PlatformStream>>> {
        self.sender.abort();
        // Dropping the info receiver tells the controller to finish its current change.
        drop(self.info);
        async move {
            if let Err(error) = self.sender.await
                && !error.is_cancelled()
            {
                warn!(slot, %error, "video sender failed");
            }
            match self.controller.await {
                Ok(stream) => Some(stream),
                Err(error) => {
                    warn!(slot, %error, "stream controller failed");
                    None
                }
            }
        }
    }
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
    frames: EncodedFrames,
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
    link: Arc<Link>,
    epoch: Instant,
    displays: watch::Receiver<Vec<Display>>,
    /// The displays made for the hello so far, which the host may not list yet.
    made: watch::Sender<Vec<DisplayId>>,
    makes_displays: bool,
    messages: mpsc::Sender<HostMessage>,
    /// Where each stream says it stopped for good.
    stopped: mpsc::Sender<Stopped>,
    stopped_rx: mpsc::Receiver<Stopped>,
    /// The client's limit on each stream's bitrate.
    max_bitrate: Option<u32>,
    /// The `Open`s each slot has had, as [`first_frame`] counts them.
    openings: [u32; MAX_STREAMS],
    open: HashMap<Slot, Open>,
    /// Asked for and not started yet, in order.
    waiting: VecDeque<Waiting>,
    starting: Option<Starting>,
    /// Streams being stopped, which the session waits for before it ends.
    closing: [Option<JoinHandle<()>>; MAX_STREAMS],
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
    /// The displays made for the hello so far.
    pub made: Vec<DisplayId>,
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
            link: Link::new(session.connection.clone()),
            connection: session.connection,
            epoch: session.epoch,
            displays: session.displays,
            made: watch::Sender::new(session.made),
            makes_displays: session.makes_displays,
            messages: session.messages,
            stopped,
            stopped_rx,
            max_bitrate: session.max_bitrate,
            openings: [0; MAX_STREAMS],
            open: HashMap::new(),
            waiting: VecDeque::new(),
            starting: None,
            closing: std::array::from_fn(|_| None),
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
            None,
        )
        .await?;
        let info = started.info;
        self.join(0, 0, started);
        Ok(info)
    }

    /// Another display was made for the hello, which streams can show from here on.
    pub fn add_made(&self, id: DisplayId) {
        self.made.send_modify(|made| made.push(id));
    }

    /// Returns once the client has the session's first picture.
    pub fn first_picture(&self) -> impl Future<Output = ()> + use<> {
        let link = Arc::clone(&self.link);
        async move { link.first_arrived().await }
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
                    &self.made.borrow(),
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
                .map(|open| u64::from(open.info.borrow().bitrate))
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
                self.closing[usize::from(slot)].take(),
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
            Ok(started) if closed => {
                self.closing[usize::from(slot)] =
                    Some(tokio::task::spawn_blocking(move || drop(started.stream)));
            }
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
                let _ = self
                    .messages
                    .send(HostMessage::Opened {
                        slot,
                        opening,
                        info,
                    })
                    .await;
                self.join(slot, opening, started);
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
        let (updates, info) = watch::channel(info);
        let (show, shows) = watch::channel(None);
        let (video, wanted) = watch::channel(None);
        let (keyframe, keys) = watch::channel(());
        let (paused, pauses) = watch::channel(false);
        let requests = Requests {
            show: shows,
            video: wanted,
            keyframe: keys,
            paused: pauses,
        };
        let (connection, sending, epoch) = (self.connection.clone(), sink.clone(), self.epoch);
        let link = Arc::clone(&self.link);
        let sender = tokio::spawn(async move {
            // A send that fails means the connection closed, which ends the session.
            let _ = send_video(
                connection,
                link,
                frames,
                sending,
                epoch,
                slot,
                first_frame(opening),
            )
            .await;
        });
        let began = *info.borrow();
        self.link
            .share(slot, &sink, began.bitrate.into(), began.fps);
        let controller = Controller {
            stream,
            slot,
            sink,
            info: updates,
            messages: self.messages.clone(),
            video: Video::new(self.encodable.clone(), &self.formats, fit),
            displays: Displays::new(
                self.displays.clone(),
                self.made.subscribe(),
                self.makes_displays,
            ),
            link: Arc::clone(&self.link),
            paused: false,
        };
        let controller = tokio::spawn(controller.run(requests, opening, self.stopped.clone()));
        self.open.insert(
            slot,
            Open {
                opening,
                info,
                show,
                video,
                keyframe,
                paused,
                sender,
                controller,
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

    pub fn request_keyframe(&self, slot: Slot) {
        if let Some(open) = self.open.get(&slot) {
            open.keyframe.send_replace(());
        }
    }

    /// Pauses or resumes stream `slot`. One not open has ended, which the client hears anyway.
    pub fn pause(&self, slot: Slot, paused: bool) {
        if let Some(open) = self.open.get(&slot) {
            open.paused
                .send_if_modified(|current| std::mem::replace(current, paused) != paused);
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
            self.link.leave(slot);
            let stopping = open.stop(slot);
            self.closing[usize::from(slot)] = Some(tokio::spawn(async move {
                if let Some(stream) = stopping.await {
                    await_close(tokio::task::spawn_blocking(move || drop(stream))).await;
                }
            }));
        }
    }

    /// Stops all the controllers before the session drops their captures on its blocking thread.
    pub async fn end(mut self) -> Vec<Arc<dyn PlatformStream>> {
        let mut streams = Vec::new();
        let stopping: Vec<_> = self
            .open
            .drain()
            .map(|(slot, open)| open.stop(slot))
            .collect();
        for stop in stopping {
            streams.extend(stop.await);
        }
        if let Some(starting) = self.starting.take()
            && let Ok(Ok(started)) = starting.task.await
        {
            streams.push(started.stream);
        }
        for closing in self.closing.into_iter().flatten() {
            await_close(closing).await;
        }
        streams
    }
}

async fn await_close(closing: JoinHandle<()>) {
    if let Err(error) = closing.await {
        warn!(%error, "could not stop stream");
    }
}

/// Starts stream `slot` showing `view` on a blocking thread, sending only one of `formats`, once
/// the slot's last stream is gone.
async fn start(
    platform: Arc<dyn PlatformSession>,
    slot: Slot,
    view: View,
    formats: Vec<VideoFormat>,
    closing: Option<JoinHandle<()>>,
) -> Result<Started, String> {
    if let Some(closing) = closing {
        await_close(closing).await;
    }
    let fit = view.fit;
    let (sink, frames) = FrameSink::limited(HOST_QUEUE, Some(fit));
    let starting = sink.clone();
    let started = tokio::task::spawn_blocking(move || {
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
    link: Arc<Link>,
    mut frames: EncodedFrames,
    sink: FrameSink,
    epoch: Instant,
    slot: Slot,
    first: u64,
) -> Result<()> {
    let mut number = first;
    // Quinn copies borrowed writes into owned chunks. Split many headers from
    // one allocation and queue each with its payload in the same write.
    let mut headers = bytes::BytesMut::new();
    // The frame stays in the queue through both waits, so they count as queueing, not network,
    // and a newer keyframe can take its place.
    loop {
        frames.ready().await;
        link.room(|| frames.starts_over()).await?;
        // Paused while it waited.
        if !frames.is_ready() {
            continue;
        }
        let mut stream = connection
            .open_uni()
            .await
            .map_err(NetError::from_connection)?;
        // Always some: only this task takes frames, and a keyframe replaces them in one step.
        let Some(frame) = frames.try_recv() else {
            continue;
        };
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
        if headers.capacity() < HEADER_LEN {
            headers.reserve(128 * HEADER_LEN);
        }
        headers.extend_from_slice(&header.encode());
        link.follow(&stream, slot, frame.data.len(), frame.keyframe);
        let mut chunks = [headers.split_to(HEADER_LEN).freeze(), frame.data];
        stream.write_all_chunks(&mut chunks).await?;
        // Finishing only fails on a stream already reset, which ends the session anyway.
        let _ = stream.finish();
        number += 1;
    }
}

pub(crate) fn micros(duration: Duration) -> u64 {
    duration.as_micros() as u64
}

/// Spaces out one stream's keyframes.
#[derive(Default)]
struct KeyframePacer {
    last: Option<Deadline>,
    /// When the next one asked for goes out.
    due: Option<Deadline>,
}

impl KeyframePacer {
    fn request(&mut self) {
        let now = Deadline::now();
        let next = self.last.map_or(now, |last| last + KEYFRAME_INTERVAL);
        self.due = Some(next.max(now));
    }

    fn sent(&mut self) {
        self.due = None;
        self.last = Some(Deadline::now());
    }
}
