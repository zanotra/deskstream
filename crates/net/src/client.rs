//! The client's side of a session: receiving video in order and sound as it comes, and sending
//! input and the microphone.

use deskstream_proto::audio::{ClientAudio, HostAudio, MAX_PACKET_BYTES};
use deskstream_proto::control::{
    ClientHello, ClientMessage, ClientOpening, CursorImage, Datagram, Display, DisplayId,
    ExtensibleClientHello, ExtensibleHostHello, ExtensibleOpening, Fit, HostHello, HostMessage,
    MAX_STREAMS, Os, SessionRequests, Slot, StreamInfo, Target, VideoFormat, VirtualMode,
    decode_json_body, encode_datagram, encode_json_body,
};
use deskstream_proto::input::InputEvent;
use deskstream_proto::share::{MAX_TRANSFERS, Sharing};
use deskstream_proto::video::{FrameHeader, HEADER_LEN, MAX_FRAME_BYTES, first_frame};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use deskstream_proto::{
    CloseCode, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION, local_capabilities, negotiate_protocol,
};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, warn};

use crate::audio::{CLIENT_AUDIO_QUEUE, MicrophoneSender, SoundPacket};
use crate::clock::SessionClock;
use crate::error::{NetError, Result};
use crate::frames::{
    Delivery, FrameQueue, FrameTiming, Frames, Sequencer, VideoFrame, decode_queue,
};
use crate::framing;
use crate::identity::Identity;
use crate::share::{self, Announcements, Clipboard, FilesCommand, ShareLink, ShareStatus};
use crate::store::KnownHost;
use crate::transport;

/// Pings that start a session, close together so the clocks relate within its first moments,
/// and the pace after them.
const FIRST_PINGS: usize = 5;
const FIRST_PING_GAP: Duration = Duration::from_millis(50);
const PING_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone)]
pub struct SessionOptions {
    /// The formats this machine decodes in hardware and shows, most preferred first.
    pub formats: Vec<VideoFormat>,
    /// Stream 0's window.
    pub fit: Fit,
    pub audio: ClientAudio,
    /// What this client lets the session share to begin with.
    pub sharing: Sharing,
    /// This machine's clipboard, or None when it has none to share.
    pub clipboard: Option<Arc<dyn Clipboard>>,
    /// What stream 0 shows, or None for the first display made from `make`, else the host's
    /// main one.
    pub show: Option<Target>,
    /// Displays for the host to make as the session starts.
    pub make: Vec<VirtualMode>,
    /// The most bits per second each stream may take, or None for what the host chooses.
    pub max_bitrate: Option<u32>,
    pub requests: SessionRequests,
}

/// A running session. Dropping it leaves the session running until [`ClientSession::close`] or
/// the host ends it.
pub struct ClientSession {
    pub host_name: String,
    pub host_os: Os,
    /// Stream 0, which lasts as long as the session.
    pub stream: watch::Receiver<StreamInfo>,
    /// The host's displays, in the order it numbers them.
    pub displays: watch::Receiver<Vec<Display>>,
    /// Why the host last could not do what was asked of stream 0: show a display, or stream the
    /// video asked for.
    pub refused: watch::Receiver<Option<String>>,
    /// The name of the display stream 0 showed when it last went away, and the host moved the
    /// stream to its main display.
    pub moved: watch::Receiver<Option<String>>,
    /// The display the host last did not remove when asked, and why.
    pub remove_refused: watch::Receiver<Option<(DisplayId, String)>>,
    /// Whether the host can make a display for the session, [`Target::Virtual`].
    pub makes_displays: bool,
    /// The displays made for [`SessionOptions::make`], in its order: None for each the host
    /// could not make.
    pub made: Vec<Option<DisplayId>>,
    /// The host's pointer to draw over the video, or None to show none: either it is hidden,
    /// or the host draws it into the video itself and never sends one.
    pub cursor: watch::Receiver<Option<CursorImage>>,
    /// The client's clock for this session, related to the host's.
    pub clock: Arc<SessionClock>,
    /// Bytes of video received so far in every stream, including frames later skipped.
    pub video_bytes: Arc<AtomicU64>,
    /// Input over stream 0.
    pub input: InputSender,
    /// What the host agreed to do with sound.
    pub audio: HostAudio,
    /// Where the microphone goes, when the host takes it.
    pub microphone: Option<MicrophoneSender>,
    pub sharing: SharingControl,
    routes: Routes,
    /// The `Open`s sent for each slot, as [`first_frame`] counts them.
    openings: Mutex<[u32; MAX_STREAMS]>,
    connection: quinn::Connection,
}

/// A stream other than 0, from [`ClientSession::open`]. Dropping it closes it, and its frames
/// end.
pub struct ClientStream {
    pub slot: Slot,
    pub info: watch::Receiver<StreamInfo>,
    /// Why the host last could not do what was asked of this stream: show a display, or stream
    /// the video asked for.
    pub refused: watch::Receiver<Option<String>>,
    /// Why the host ended the stream, once it has; its frames end then too.
    pub closed: watch::Receiver<Option<String>>,
    /// Input over this stream: positions land on the display it shows.
    pub input: InputSender,
    /// Which of its slot's openings it is.
    opening: u32,
    routes: Routes,
}

impl Drop for ClientStream {
    fn drop(&mut self) {
        let mut routes = lock(&self.routes);
        // Gone when the host closed it, and then perhaps the slot's next opening's.
        if routes
            .get(&self.slot)
            .is_none_or(|route| route.opening != self.opening)
        {
            return;
        }
        routes.remove(&self.slot);
        // Fails only once the session is over.
        let _ = self.input.tx.send(Outgoing::Close(self.slot));
    }
}

/// Where each open stream's frames and news go, by slot.
type Routes = Arc<Mutex<HashMap<Slot, Route>>>;

struct Route {
    sequencer: Sequencer,
    frames: FrameQueue,
    /// Which of its slot's openings it is, as the host counts them too.
    opening: u32,
    /// Until the host answers the `Open`.
    answer: Option<oneshot::Sender<std::result::Result<watch::Receiver<StreamInfo>, String>>>,
    info: Option<watch::Sender<StreamInfo>>,
    refused: watch::Sender<Option<String>>,
    moved: watch::Sender<Option<String>>,
    closed: watch::Sender<Option<String>>,
}

impl Route {
    /// A route for its slot's `opening`th stream.
    fn new(frames: FrameQueue, opening: u32) -> Self {
        Self {
            sequencer: Sequencer::new(first_frame(opening)),
            frames,
            opening,
            answer: None,
            info: None,
            refused: watch::Sender::new(None),
            moved: watch::Sender::new(None),
            closed: watch::Sender::new(None),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    // Plain data, still usable after a panic elsewhere.
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What the session shares: this side's say in it, and what has been shared.
#[derive(Clone)]
pub struct SharingControl {
    mine: Arc<watch::Sender<Sharing>>,
    status: watch::Receiver<ShareStatus>,
    files: mpsc::UnboundedSender<FilesCommand>,
}

impl SharingControl {
    /// Sets what this client lets the session share from now on.
    pub fn set(&self, sharing: Sharing) {
        // A file being sent stops at any change, so only a real one notifies.
        self.mine
            .send_if_modified(|current| std::mem::replace(current, sharing) != sharing);
    }

    pub fn status(&self) -> ShareStatus {
        *self.status.borrow()
    }

    /// The status, to wait for changes.
    pub fn watch(&self) -> watch::Receiver<ShareStatus> {
        self.status.clone()
    }

    /// Sends files and folders on this machine for the host to keep. How it goes shows in the
    /// status.
    pub fn send_files(&self, paths: Vec<PathBuf>) {
        // Fails only once the session ended, which says enough.
        let _ = self.files.send(FilesCommand::Send(paths));
    }

    /// Stops files on the way either way.
    pub fn cancel_files(&self) {
        let _ = self.files.send(FilesCommand::Cancel);
    }
}

/// What the host sends a session.
pub struct Incoming {
    /// Video frames in order, starting with a keyframe.
    pub frames: Frames,
    /// The host's sound as it arrives, in any order. Nothing comes when the host sends no sound,
    /// and a player that falls behind loses packets rather than delaying the ones after them.
    pub sound: mpsc::Receiver<SoundPacket>,
}

impl ClientSession {
    pub fn close(&self) {
        self.connection
            .close(quinn::VarInt::from_u32(CloseCode::Normal as u32), b"");
    }

    /// Waits for the session to end and says why.
    pub async fn closed(&self) -> NetError {
        NetError::from_connection(self.connection.closed().await)
    }

    /// Opens stream `slot` showing `target`, or the host's main display, for a window that
    /// `fit` describes, and waits for the host to start it. The error is the host's reason.
    pub async fn open(
        &self,
        slot: Slot,
        target: Option<Target>,
        fit: Fit,
    ) -> std::result::Result<(ClientStream, Frames), String> {
        let (frames_tx, frames) = decode_queue();
        let (answer, answered) = oneshot::channel();
        let (opening, refused, closed) = {
            let mut routes = lock(&self.routes);
            if routes.contains_key(&slot) {
                return Err(format!("stream {slot} is open already"));
            }
            let opening = lock(&self.openings)
                .get_mut(usize::from(slot))
                .map_or(0, |opening| {
                    *opening += 1;
                    *opening
                });
            let mut route = Route::new(frames_tx, opening);
            route.answer = Some(answer);
            let receivers = (opening, route.refused.subscribe(), route.closed.subscribe());
            routes.insert(slot, route);
            receivers
        };
        let input = self.input.for_slot(slot);
        let _ = input.tx.send(Outgoing::Open { slot, target, fit });
        let opened = answered
            .await
            .map_err(|_| "the session ended".to_owned())
            .and_then(|answer| answer);
        let info = match opened {
            Ok(info) => info,
            Err(reason) => {
                let mut routes = lock(&self.routes);
                if routes
                    .get(&slot)
                    .is_some_and(|route| route.opening == opening)
                {
                    routes.remove(&slot);
                }
                return Err(reason);
            }
        };
        Ok((
            ClientStream {
                slot,
                info,
                refused,
                closed,
                input,
                opening,
                routes: Arc::clone(&self.routes),
            },
            frames,
        ))
    }
}

enum Outgoing {
    Input(Slot, InputEvent),
    RequestKeyframe(Slot),
    PointerMove {
        slot: Slot,
        x: u16,
        y: u16,
    },
    Ping {
        client_us: u64,
    },
    Sound {
        on: bool,
    },
    Sharing(Sharing),
    Show(Slot, Target),
    Open {
        slot: Slot,
        target: Option<Target>,
        fit: Fit,
    },
    Close(Slot),
    Video(Slot, Vec<VideoFormat>, Fit),
    Remove(DisplayId),
}

/// Sends input to the host over one stream. Callable from any thread without blocking.
#[derive(Clone)]
pub struct InputSender {
    tx: mpsc::UnboundedSender<Outgoing>,
    slot: Slot,
}

impl InputSender {
    /// The same sender over stream `slot`.
    pub fn for_slot(&self, slot: Slot) -> Self {
        Self {
            tx: self.tx.clone(),
            slot,
        }
    }

    pub fn send(&self, event: InputEvent) {
        let slot = self.slot;
        let outgoing = match event {
            InputEvent::PointerMove { x, y } => Outgoing::PointerMove { slot, x, y },
            event => Outgoing::Input(slot, event),
        };
        // Fails only after the session ended, when input has nowhere to go.
        let _ = self.tx.send(outgoing);
    }

    /// Asks the host for a keyframe, after the decoder lost its place.
    pub fn request_keyframe(&self) {
        let _ = self.tx.send(Outgoing::RequestKeyframe(self.slot));
    }

    /// Asks the host to stop or resume sending its sound.
    pub fn set_sound(&self, on: bool) {
        let _ = self.tx.send(Outgoing::Sound { on });
    }

    /// Asks the host to show another of its displays in this stream, or one made for the
    /// session.
    pub fn show(&self, target: Target) {
        let _ = self.tx.send(Outgoing::Show(self.slot, target));
    }

    /// Asks the host to stream this stream in the first of `formats` it can, most preferred
    /// first, sized to `fit`.
    pub fn video(&self, formats: Vec<VideoFormat>, fit: Fit) {
        let _ = self.tx.send(Outgoing::Video(self.slot, formats, fit));
    }

    /// Asks the host to remove `display`, one it made for this client. Whichever stream shows
    /// it, this goes for the session.
    pub fn remove(&self, display: DisplayId) {
        let _ = self.tx.send(Outgoing::Remove(display));
    }
}

/// A connection to a paired host, before any session starts on it.
pub struct Connected {
    connection: quinn::Connection,
    identity: Identity,
    host: KnownHost,
}

/// Connects to a paired host. Splitting this from [`Connected::start`] lets the client get its
/// decoders ready while the handshake runs.
pub async fn connect(identity: &Identity, host: &KnownHost) -> Result<Connected> {
    let connection = transport::connect(identity, &host.address, Some(host.fingerprint)).await?;
    Ok(Connected {
        connection,
        identity: identity.clone(),
        host: host.clone(),
    })
}

struct AcceptedHello {
    host_name: String,
    host_os: Os,
    stream: StreamInfo,
    audio: HostAudio,
    displays: Vec<Display>,
    makes_displays: bool,
    made: Vec<Option<DisplayId>>,
    theirs: Sharing,
}

async fn start_extensible(
    connection: &quinn::Connection,
    options: &SessionOptions,
) -> Result<Option<(quinn::SendStream, quinn::RecvStream, AcceptedHello)>> {
    let (mut send, mut recv) = connection
        .open_bi()
        .await
        .map_err(NetError::from_connection)?;
    // Input events, keyframe requests and clock pings preempt any background transfers.
    let _ = send.set_priority(transport::CONTROL_PRIORITY);
    let payload = encode_json_body(&ExtensibleOpening::Session(ExtensibleClientHello {
        min_protocol: MIN_PROTOCOL_VERSION,
        max_protocol: PROTOCOL_VERSION,
        formats: options.formats.clone(),
        fit: options.fit,
        audio: options.audio,
        sharing: options.sharing,
        show: options.show,
        make: options.make.clone(),
        max_bitrate: options.max_bitrate,
        requests: options.requests,
        capabilities: local_capabilities(),
    }))?;
    framing::send(&mut send, &ClientOpening::Extensible(payload)).await?;
    let body = match framing::recv_body(&mut recv).await {
        Ok(Some(body)) => body,
        Ok(None) => return Ok(None),
        Err(error) if framing::should_fallback_to_legacy(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    let reply: ExtensibleHostHello = decode_json_body(&body)?;
    let accepted = match reply {
        ExtensibleHostHello::Accepted {
            host_name,
            os,
            stream,
            audio,
            displays,
            sharing,
            makes_displays,
            made,
            ..
        } => AcceptedHello {
            host_name: crate::names::clean_name(&host_name),
            host_os: os,
            stream,
            audio,
            displays: crate::names::clean_displays(displays),
            makes_displays,
            made,
            theirs: sharing,
        },
        ExtensibleHostHello::Refused {
            protocol,
            max_protocol,
            reason,
            ..
        } => {
            if protocol == 0 {
                return Err(NetError::VersionMismatch {
                    host: Some(max_protocol),
                });
            }
            return Err(NetError::SessionRefused(crate::names::clean_reason(
                &reason,
            )));
        }
    };
    Ok(Some((send, recv, accepted)))
}

async fn start_legacy(
    connection: &quinn::Connection,
    options: &SessionOptions,
) -> Result<(quinn::SendStream, quinn::RecvStream, AcceptedHello)> {
    let (mut send, mut recv) = connection
        .open_bi()
        .await
        .map_err(NetError::from_connection)?;
    let _ = send.set_priority(transport::CONTROL_PRIORITY);
    let hello = ClientHello {
        protocol: MIN_PROTOCOL_VERSION,
        formats: options.formats.clone(),
        fit: options.fit,
        audio: options.audio,
        sharing: options.sharing,
        show: options.show,
        make: options.make.clone(),
        max_bitrate: options.max_bitrate,
        requests: options.requests,
    };
    framing::send(&mut send, &ClientOpening::Session(hello)).await?;
    let reply = match framing::recv::<HostHello>(&mut recv).await {
        Ok(Some(reply)) => reply,
        Ok(None) => {
            return Err(NetError::Protocol(
                "host ended the session before accepting it",
            ));
        }
        // A host that refuses an unpaired client closes the connection with the reason.
        Err(error) => return Err(error),
    };
    let accepted = match reply {
        HostHello::Accepted {
            host_name,
            os,
            stream,
            audio,
            displays,
            sharing,
            makes_displays,
            made,
            ..
        } => AcceptedHello {
            host_name: crate::names::clean_name(&host_name),
            host_os: os,
            stream,
            audio,
            displays: crate::names::clean_displays(displays),
            makes_displays,
            made,
            theirs: sharing,
        },
        HostHello::Refused { protocol, reason } => {
            if negotiate_protocol(MIN_PROTOCOL_VERSION, PROTOCOL_VERSION, protocol, protocol)
                .is_none()
            {
                return Err(NetError::VersionMismatch {
                    host: Some(protocol),
                });
            }
            return Err(NetError::SessionRefused(crate::names::clean_reason(
                &reason,
            )));
        }
    };
    Ok((send, recv, accepted))
}

impl Connected {
    /// Starts a session, negotiating via the extensible JSON handshake first and falling back to
    /// legacy protocol 19 if an older host rejects the extensible opening.
    pub async fn start(self, options: SessionOptions) -> Result<(ClientSession, Incoming)> {
        let (connection, send, recv, accepted) =
            match start_extensible(&self.connection, &options).await? {
                Some((send, recv, accepted)) => (self.connection, send, recv, accepted),
                None => {
                    self.connection
                        .close(quinn::VarInt::from_u32(CloseCode::Normal as u32), b"");
                    let connection = transport::connect(
                        &self.identity,
                        &self.host.address,
                        Some(self.host.fingerprint),
                    )
                    .await?;
                    let (send, recv, accepted) = start_legacy(&connection, &options).await?;
                    (connection, send, recv, accepted)
                }
            };
        let AcceptedHello {
            host_name,
            host_os,
            stream,
            audio,
            displays,
            makes_displays,
            made,
            theirs,
        } = accepted;
        let audio = audio.within(options.audio);

        let (stream_tx, stream_rx) = watch::channel(stream);
        let (displays_tx, displays_rx) = watch::channel(displays);
        let (cursor_tx, cursor_rx) = watch::channel(None);
        let (remove_refused_tx, remove_refused_rx) = watch::channel(None);
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let input = InputSender {
            tx: input_tx,
            slot: 0,
        };
        let (frames_tx, frames_rx) = decode_queue();
        let mut first = Route::new(frames_tx, 0);
        first.info = Some(stream_tx);
        let refused_rx = first.refused.subscribe();
        let moved_rx = first.moved.subscribe();
        let routes: Routes = Arc::new(Mutex::new(HashMap::from([(0, first)])));
        let (sound_tx, sound_rx) = mpsc::channel(CLIENT_AUDIO_QUEUE);
        let clock = Arc::new(SessionClock::new());
        let video_bytes = Arc::new(AtomicU64::new(0));

        connection.set_max_concurrent_bi_streams(quinn::VarInt::from_u32(MAX_TRANSFERS));
        let (mine, mine_rx) = watch::channel(options.sharing);
        let (theirs_tx, theirs_rx) = watch::channel(theirs);
        let (share_status, share_status_rx) = watch::channel(ShareStatus::default());
        let (files, files_rx) = mpsc::unbounded_channel();
        tokio::spawn(share::run(ShareLink {
            connection: connection.clone(),
            clipboard: options.clipboard,
            mine: mine_rx.clone(),
            theirs: theirs_rx,
            sends_current: true,
            status: share_status,
            // A client keeps no files a host sends it.
            received: None,
            commands: files_rx,
        }));
        tokio::spawn(write_control(
            connection.clone(),
            send,
            input_rx,
            Announcements::new(mine_rx, options.sharing),
        ));
        tokio::spawn(read_control(
            recv,
            Control {
                routes: Arc::clone(&routes),
                displays: displays_tx,
                cursor: cursor_tx,
                remove_refused: remove_refused_tx,
                sharing: theirs_tx,
                clock: Arc::clone(&clock),
            },
        ));
        tokio::spawn(receive_video(
            connection.clone(),
            Arc::clone(&routes),
            input.clone(),
            Arc::clone(&clock),
            Arc::clone(&video_bytes),
        ));
        tokio::spawn(ping(input.clone(), Arc::clone(&clock)));
        if audio.sound {
            tokio::spawn(receive_sound(
                connection.clone(),
                sound_tx,
                Arc::clone(&clock),
            ));
        }
        let microphone = audio
            .microphone
            .then(|| MicrophoneSender::new(connection.clone(), Arc::clone(&clock)));

        Ok((
            ClientSession {
                host_name,
                host_os,
                stream: stream_rx,
                displays: displays_rx,
                refused: refused_rx,
                moved: moved_rx,
                remove_refused: remove_refused_rx,
                makes_displays,
                made,
                cursor: cursor_rx,
                clock,
                video_bytes,
                input,
                audio,
                microphone,
                sharing: SharingControl {
                    mine: Arc::new(mine),
                    status: share_status_rx,
                    files,
                },
                routes,
                openings: Mutex::new([0; MAX_STREAMS]),
                connection,
            },
            Incoming {
                frames: frames_rx,
                sound: sound_rx,
            },
        ))
    }
}

/// Hands the host's sound on as it arrives, stamped on the client's clock.
async fn receive_sound(
    connection: quinn::Connection,
    out: mpsc::Sender<SoundPacket>,
    clock: Arc<SessionClock>,
) {
    while let Ok(bytes) = connection.read_datagram().await {
        // Anything else from the host is ignored: a datagram can be lost anyway.
        let Ok(Datagram::Audio(packet)) = deskstream_proto::control::decode_datagram(&bytes) else {
            continue;
        };
        if packet.data.len() > MAX_PACKET_BYTES {
            continue;
        }
        let sound = SoundPacket {
            seq: packet.seq,
            captured_us: clock.from_host(packet.captured_us),
            data: packet.data.into(),
        };
        match out.try_send(sound) {
            Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
            Err(mpsc::error::TrySendError::Closed(_)) => return,
        }
    }
}

/// Keeps the clocks related for as long as the session runs.
async fn ping(input: InputSender, clock: Arc<SessionClock>) {
    for sent in 0.. {
        let ping = Outgoing::Ping {
            client_us: clock.now_us(),
        };
        if input.tx.send(ping).is_err() {
            return;
        }
        let gap = if sent < FIRST_PINGS {
            FIRST_PING_GAP
        } else {
            PING_INTERVAL
        };
        tokio::time::sleep(gap).await;
    }
}

/// The client's side of the control stream: input, keyframe requests, pings and the sound's
/// mute from `outgoing`, and what the client lets the session share when that differs from
/// what it last said, which the hello said first.
async fn write_control(
    connection: quinn::Connection,
    mut send: quinn::SendStream,
    mut outgoing: mpsc::UnboundedReceiver<Outgoing>,
    mut sharing: Announcements,
) {
    let mut datagrams = connection.max_datagram_size().is_some();
    let mut seq = 0u32;
    loop {
        let mut next = tokio::select! {
            now = sharing.next() => Outgoing::Sharing(now),
            next = outgoing.recv() => match next {
                Some(next) => next,
                None => break,
            },
        };
        // Pointer moves queued behind each other are superseded by the last one.
        while let Outgoing::PointerMove { .. } = next {
            match outgoing.try_recv() {
                Ok(newer @ Outgoing::PointerMove { .. }) => next = newer,
                Ok(other) => {
                    send_one(&connection, &mut send, &mut datagrams, &mut seq, next).await;
                    next = other;
                    break;
                }
                Err(_) => break,
            }
        }
        if !send_one(&connection, &mut send, &mut datagrams, &mut seq, next).await {
            return;
        }
    }
    // The application dropped every sender: say we are done.
    let _ = send.finish();
}

async fn send_one(
    connection: &quinn::Connection,
    send: &mut quinn::SendStream,
    datagrams: &mut bool,
    seq: &mut u32,
    outgoing: Outgoing,
) -> bool {
    let message = match outgoing {
        Outgoing::PointerMove { slot, x, y } if *datagrams => {
            *seq = seq.wrapping_add(1);
            let datagram = Datagram::PointerMove {
                seq: *seq,
                slot,
                x,
                y,
            };
            match connection.send_datagram(encode_datagram(&datagram).into()) {
                Ok(()) => return true,
                // One move lost; the next replaces it.
                Err(quinn::SendDatagramError::TooLarge) => return true,
                Err(quinn::SendDatagramError::ConnectionLost(_)) => return false,
                Err(error) => {
                    warn!(%error, "pointer moves fall back to the control stream");
                    *datagrams = false;
                    ClientMessage::Input {
                        slot,
                        event: InputEvent::PointerMove { x, y },
                        pointer_seq: *seq,
                    }
                }
            }
        }
        Outgoing::PointerMove { slot, x, y } => ClientMessage::Input {
            slot,
            event: InputEvent::PointerMove { x, y },
            pointer_seq: *seq,
        },
        Outgoing::Input(slot, event) => ClientMessage::Input {
            slot,
            event,
            pointer_seq: *seq,
        },
        Outgoing::RequestKeyframe(slot) => ClientMessage::RequestKeyframe { slot },
        Outgoing::Ping { client_us } => ClientMessage::Ping { client_us },
        Outgoing::Sound { on } => ClientMessage::Sound { on },
        Outgoing::Sharing(sharing) => ClientMessage::Sharing(sharing),
        Outgoing::Show(slot, target) => ClientMessage::Show { slot, target },
        Outgoing::Open { slot, target, fit } => ClientMessage::Open { slot, target, fit },
        Outgoing::Close(slot) => ClientMessage::Close { slot },
        Outgoing::Video(slot, formats, fit) => ClientMessage::Video { slot, formats, fit },
        Outgoing::Remove(display) => ClientMessage::Remove(display),
    };
    match framing::send(send, &message).await {
        Ok(()) => true,
        Err(error) => {
            debug!(%error, "control stream closed");
            false
        }
    }
}

/// Where what the host says on the control stream goes.
struct Control {
    routes: Routes,
    displays: watch::Sender<Vec<Display>>,
    cursor: watch::Sender<Option<CursorImage>>,
    remove_refused: watch::Sender<Option<(DisplayId, String)>>,
    sharing: watch::Sender<Sharing>,
    clock: Arc<SessionClock>,
}

async fn read_control(mut recv: quinn::RecvStream, control: Control) {
    let Control {
        routes,
        displays,
        cursor,
        remove_refused,
        sharing,
        clock,
    } = control;
    loop {
        match framing::recv::<HostMessage>(&mut recv).await {
            Ok(Some(HostMessage::StreamChanged { slot, info })) => {
                if let Some(route) = lock(&routes).get(&slot)
                    && let Some(stream) = &route.info
                {
                    stream.send_replace(info);
                }
            }
            Ok(Some(HostMessage::StreamMoved { slot, info, gone })) => {
                let gone = crate::names::clean_name(&gone);
                warn!(slot, %gone, display = info.display.0, "the host moved the stream off a display that went away");
                if let Some(route) = lock(&routes).get(&slot) {
                    if let Some(stream) = &route.info {
                        stream.send_replace(info);
                    }
                    route.moved.send_replace(Some(gone));
                }
            }
            Ok(Some(HostMessage::Displays(listed))) => {
                displays.send_replace(crate::names::clean_displays(listed));
            }
            Ok(Some(HostMessage::ShowRefused {
                slot,
                target,
                reason,
            })) => {
                let reason = crate::names::clean_reason(&reason);
                warn!(slot, ?target, %reason, "the host could not show the display");
                if let Some(route) = lock(&routes).get(&slot) {
                    route.refused.send_replace(Some(reason));
                }
            }
            Ok(Some(HostMessage::VideoRefused { slot, reason })) => {
                let reason = crate::names::clean_reason(&reason);
                warn!(slot, %reason, "the host could not stream the video asked for");
                if let Some(route) = lock(&routes).get(&slot) {
                    route.refused.send_replace(Some(reason));
                }
            }
            Ok(Some(HostMessage::RemoveRefused {
                display: id,
                reason,
            })) => {
                let reason = crate::names::clean_reason(&reason);
                warn!(display = id.0, %reason, "the host did not remove the display");
                remove_refused.send_replace(Some((id, reason)));
            }
            Ok(Some(HostMessage::Opened {
                slot,
                opening,
                info,
            })) => {
                let mut routes = lock(&routes);
                if let Some(route) = routes.get_mut(&slot)
                    && route.opening == opening
                    && let Some(answer) = route.answer.take()
                {
                    // Here rather than once the opener wakes, so news of the stream that comes
                    // meanwhile reaches it.
                    let (info_tx, info) = watch::channel(info);
                    route.info = Some(info_tx);
                    let _ = answer.send(Ok(info));
                }
            }
            Ok(Some(HostMessage::Closed {
                slot,
                opening,
                reason,
            })) => {
                let reason = crate::names::clean_reason(&reason);
                let route = {
                    let mut routes = lock(&routes);
                    // Stream 0 lasts as long as the session, and a stream closed before the
                    // slot's latest opening has no route left.
                    let current = routes
                        .get(&slot)
                        .is_some_and(|route| slot != 0 && route.opening == opening);
                    current.then(|| routes.remove(&slot)).flatten()
                };
                if let Some(mut route) = route {
                    match route.answer.take() {
                        Some(answer) => {
                            let _ = answer.send(Err(reason));
                        }
                        None => {
                            warn!(slot, %reason, "the host closed a stream");
                            route.closed.send_replace(Some(reason));
                        }
                    }
                }
            }
            Ok(Some(HostMessage::Cursor(image))) => {
                if image.as_ref().is_some_and(|image| !image.is_valid()) {
                    warn!("the host sent a pointer image that does not add up; keeping the last");
                    continue;
                }
                cursor.send_replace(image);
            }
            Ok(Some(HostMessage::Pong { client_us, host_us })) => {
                clock.record(client_us, host_us, clock.now_us());
            }
            Ok(Some(HostMessage::Sharing(allowed))) => {
                sharing.send_if_modified(|current| std::mem::replace(current, allowed) != allowed);
            }
            Ok(None) => break,
            Err(error) => {
                debug!(%error, "control stream from the host ended");
                break;
            }
        }
    }
    // Nothing more will answer an open; dropping its answer tells it so.
    for route in lock(&routes).values_mut() {
        route.answer = None;
    }
}

/// A frame stream that ended, whole or not.
enum Finished {
    Frame(Slot, VideoFrame),
    /// Lost in a stream, or in every stream when it ended before saying which.
    Lost(Option<Slot>),
}

async fn receive_video(
    connection: quinn::Connection,
    routes: Routes,
    input: InputSender,
    clock: Arc<SessionClock>,
    video_bytes: Arc<AtomicU64>,
) {
    let (finished_tx, mut finished_rx) = mpsc::channel::<Finished>(64);
    let accept = {
        let connection = connection.clone();
        tokio::spawn(async move {
            while let Ok(mut stream) = connection.accept_uni().await {
                let finished = finished_tx.clone();
                let clock = Arc::clone(&clock);
                let video_bytes = Arc::clone(&video_bytes);
                let connection = connection.clone();
                tokio::spawn(async move {
                    let outcome = match read_frame(&mut stream, &clock).await {
                        Ok((slot, frame)) => {
                            let bytes = (HEADER_LEN + frame.data.len()) as u64;
                            video_bytes.fetch_add(bytes, Ordering::Relaxed);
                            Finished::Frame(slot, frame)
                        }
                        Err((slot, error)) => {
                            // A frame cut off by the session ending is no loss worth reporting.
                            if connection.close_reason().is_none() {
                                warn!(%error, "lost a video frame");
                            }
                            Finished::Lost(slot)
                        }
                    };
                    // Fails only once the session is over.
                    let _ = finished.send(outcome).await;
                });
            }
        })
    };
    while let Some(finished) = finished_rx.recv().await {
        let mut wanted = Vec::new();
        {
            let mut routes = lock(&routes);
            // Stream 0's frames have nowhere to go once the application stops reading them.
            if routes.get(&0).is_none_or(|route| route.frames.is_closed()) {
                break;
            }
            match finished {
                Finished::Frame(slot, frame) => {
                    // A stream closed meanwhile, or never opened, takes nothing.
                    if let Some(route) = routes.get_mut(&slot)
                        && route.sequencer.accept(frame, &route.frames) == Delivery::NeedKeyframe
                    {
                        wanted.push(slot);
                    }
                }
                Finished::Lost(slot) => {
                    for (each, route) in routes.iter_mut() {
                        if slot.is_none_or(|slot| slot == *each)
                            && route.sequencer.lost() == Delivery::NeedKeyframe
                        {
                            wanted.push(*each);
                        }
                    }
                }
            }
        }
        for slot in wanted {
            input.for_slot(slot).request_keyframe();
        }
    }
    accept.abort();
}

/// Reads one frame and the stream it belongs to. A failure says which stream when it got that
/// far.
async fn read_frame(
    stream: &mut quinn::RecvStream,
    clock: &SessionClock,
) -> std::result::Result<(Slot, VideoFrame), (Option<Slot>, NetError)> {
    let ended = || {
        (
            None,
            NetError::Protocol("video stream ended inside its header"),
        )
    };
    let mut header = [0u8; HEADER_LEN];
    let first = stream
        .read(&mut header)
        .await
        .map_err(|_| ended())?
        .ok_or_else(ended)?;
    let first_byte_us = clock.now_us();
    stream
        .read_exact(&mut header[first..])
        .await
        .map_err(|_| ended())?;
    let header = FrameHeader::decode(&header).map_err(|_| {
        (
            None,
            NetError::Protocol("video stream has a malformed header"),
        )
    })?;
    let data = stream
        .read_to_end(MAX_FRAME_BYTES)
        .await
        .map_err(|error| (Some(header.slot), error.into()))?;
    let frame = VideoFrame {
        number: header.number,
        codec: header.codec,
        keyframe: header.keyframe,
        data: data.into(),
        timing: FrameTiming {
            sent_us: header.sent_us,
            encode_us: header.encode_us,
            queue_us: header.queue_us,
            host_dropped: header.host_dropped,
            first_byte_us,
            received_us: clock.now_us(),
        },
        // The sequencer counts these.
        dropped_behind: 0,
    };
    Ok((header.slot, frame))
}
