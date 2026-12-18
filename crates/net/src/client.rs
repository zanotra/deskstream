//! The client's side of a session: receiving video in order and sound as it comes, and sending
//! input and the microphone.

use macstream_proto::audio::{ClientAudio, HostAudio, MAX_PACKET_BYTES};
use macstream_proto::control::{
    ClientHello, ClientMessage, ClientOpening, CursorImage, Datagram, Display, DisplayId,
    HostHello, HostMessage, Os, SessionRequests, StreamInfo, Target, VideoFormat, VirtualMode,
    encode_datagram,
};
use macstream_proto::input::InputEvent;
use macstream_proto::share::{MAX_TRANSFERS, Sharing};
use macstream_proto::video::{FrameHeader, HEADER_LEN, MAX_FRAME_BYTES};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use macstream_proto::{CloseCode, PROTOCOL_VERSION};
use tokio::sync::{mpsc, watch};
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
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
    pub audio: ClientAudio,
    /// The most bytes one encoded frame of a `max_width` by `max_height` stream may take for
    /// this machine's decoder, or None when it has no such limit.
    pub max_frame_bytes: Option<u32>,
    /// What this client lets the session share to begin with.
    pub sharing: Sharing,
    /// This machine's clipboard, or None when it has none to share.
    pub clipboard: Option<Arc<dyn Clipboard>>,
    /// What to show, or None for the first display made from `make`, else the host's main one.
    pub show: Option<Target>,
    /// Displays for the host to make as the session starts.
    pub make: Vec<VirtualMode>,
    /// The most bits per second the video may take, or None for what the host chooses.
    pub max_bitrate: Option<u32>,
    pub requests: SessionRequests,
}

/// A running session. Dropping it leaves the session running until [`ClientSession::close`] or
/// the host ends it.
pub struct ClientSession {
    pub host_name: String,
    pub host_os: Os,
    pub stream: watch::Receiver<StreamInfo>,
    /// The host's displays, in the order it numbers them.
    pub displays: watch::Receiver<Vec<Display>>,
    /// Why the host last could not do what was asked of it: show a display, or stream in the
    /// formats asked for.
    pub refused: watch::Receiver<Option<String>>,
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
    /// Bytes of video received so far, including frames later skipped.
    pub video_bytes: Arc<AtomicU64>,
    pub input: InputSender,
    /// What the host agreed to do with sound.
    pub audio: HostAudio,
    /// Where the microphone goes, when the host takes it.
    pub microphone: Option<MicrophoneSender>,
    pub sharing: SharingControl,
    connection: quinn::Connection,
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
}

enum Outgoing {
    Input(InputEvent),
    RequestKeyframe,
    PointerMove { x: u16, y: u16 },
    Ping { client_us: u64 },
    Sound { on: bool },
    Sharing(Sharing),
    Show(Target),
    Formats(Vec<VideoFormat>),
}

/// Sends input to the host. Callable from any thread without blocking.
#[derive(Clone)]
pub struct InputSender {
    tx: mpsc::UnboundedSender<Outgoing>,
}

impl InputSender {
    pub fn send(&self, event: InputEvent) {
        let outgoing = match event {
            InputEvent::PointerMove { x, y } => Outgoing::PointerMove { x, y },
            event => Outgoing::Input(event),
        };
        // Fails only after the session ended, when input has nowhere to go.
        let _ = self.tx.send(outgoing);
    }

    /// Asks the host for a keyframe, after the decoder lost its place.
    pub fn request_keyframe(&self) {
        let _ = self.tx.send(Outgoing::RequestKeyframe);
    }

    /// Asks the host to stop or resume sending its sound.
    pub fn set_sound(&self, on: bool) {
        let _ = self.tx.send(Outgoing::Sound { on });
    }

    /// Asks the host to show another of its displays, or one made for the session.
    pub fn show(&self, target: Target) {
        let _ = self.tx.send(Outgoing::Show(target));
    }

    /// Asks the host to stream in the first of `formats` it can, most preferred first.
    pub fn formats(&self, formats: Vec<VideoFormat>) {
        let _ = self.tx.send(Outgoing::Formats(formats));
    }
}

/// A connection to a paired host, before any session starts on it.
pub struct Connected {
    connection: quinn::Connection,
}

/// Connects to a paired host. Splitting this from [`Connected::start`] lets the client get its
/// decoders ready while the handshake runs.
pub async fn connect(identity: &Identity, host: &KnownHost) -> Result<Connected> {
    let connection = transport::connect(identity, &host.address, Some(host.fingerprint)).await?;
    Ok(Connected { connection })
}

impl Connected {
    /// Starts a session.
    pub async fn start(self, options: SessionOptions) -> Result<(ClientSession, Incoming)> {
        let connection = self.connection;
        let (mut send, mut recv) = connection
            .open_bi()
            .await
            .map_err(NetError::from_connection)?;
        let hello = ClientHello {
            protocol: PROTOCOL_VERSION,
            formats: options.formats,
            max_width: options.max_width,
            max_height: options.max_height,
            max_fps: options.max_fps,
            audio: options.audio,
            max_frame_bytes: options.max_frame_bytes,
            sharing: options.sharing,
            show: options.show,
            make: options.make,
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
        let (host_name, host_os, stream, audio, displays, makes_displays, made, theirs) =
            match reply {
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
                } => (
                    crate::names::clean_name(&host_name),
                    os,
                    stream,
                    audio,
                    crate::names::clean_displays(displays),
                    makes_displays,
                    made,
                    sharing,
                ),
                HostHello::Refused { reason, .. } => {
                    return Err(NetError::SessionRefused(crate::names::clean_reason(
                        &reason,
                    )));
                }
            };
        let audio = audio.within(options.audio);

        let (stream_tx, stream_rx) = watch::channel(stream);
        let (displays_tx, displays_rx) = watch::channel(displays);
        let (refused_tx, refused_rx) = watch::channel(None);
        let (cursor_tx, cursor_rx) = watch::channel(None);
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let input = InputSender { tx: input_tx };
        let (frames_tx, frames_rx) = decode_queue();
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
                stream: stream_tx,
                displays: displays_tx,
                refused: refused_tx,
                cursor: cursor_tx,
                sharing: theirs_tx,
                clock: Arc::clone(&clock),
            },
        ));
        tokio::spawn(receive_video(
            connection.clone(),
            frames_tx,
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
        let Ok(Datagram::Audio(packet)) = macstream_proto::control::decode_datagram(&bytes) else {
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
        Outgoing::PointerMove { x, y } if *datagrams => {
            *seq = seq.wrapping_add(1);
            let datagram = Datagram::PointerMove { seq: *seq, x, y };
            match connection.send_datagram(encode_datagram(&datagram).into()) {
                Ok(()) => return true,
                // One move lost; the next replaces it.
                Err(quinn::SendDatagramError::TooLarge) => return true,
                Err(quinn::SendDatagramError::ConnectionLost(_)) => return false,
                Err(error) => {
                    warn!(%error, "pointer moves fall back to the control stream");
                    *datagrams = false;
                    ClientMessage::Input {
                        event: InputEvent::PointerMove { x, y },
                        pointer_seq: *seq,
                    }
                }
            }
        }
        Outgoing::PointerMove { x, y } => ClientMessage::Input {
            event: InputEvent::PointerMove { x, y },
            pointer_seq: *seq,
        },
        Outgoing::Input(event) => ClientMessage::Input {
            event,
            pointer_seq: *seq,
        },
        Outgoing::RequestKeyframe => ClientMessage::RequestKeyframe,
        Outgoing::Ping { client_us } => ClientMessage::Ping { client_us },
        Outgoing::Sound { on } => ClientMessage::Sound { on },
        Outgoing::Sharing(sharing) => ClientMessage::Sharing(sharing),
        Outgoing::Show(target) => ClientMessage::Show(target),
        Outgoing::Formats(formats) => ClientMessage::Formats(formats),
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
    stream: watch::Sender<StreamInfo>,
    displays: watch::Sender<Vec<Display>>,
    refused: watch::Sender<Option<String>>,
    cursor: watch::Sender<Option<CursorImage>>,
    sharing: watch::Sender<Sharing>,
    clock: Arc<SessionClock>,
}

async fn read_control(mut recv: quinn::RecvStream, control: Control) {
    let Control {
        stream,
        displays,
        refused,
        cursor,
        sharing,
        clock,
    } = control;
    loop {
        match framing::recv::<HostMessage>(&mut recv).await {
            Ok(Some(HostMessage::StreamChanged(info))) => {
                let _ = stream.send(info);
            }
            Ok(Some(HostMessage::Displays(listed))) => {
                displays.send_replace(crate::names::clean_displays(listed));
            }
            Ok(Some(HostMessage::ShowRefused { target, reason })) => {
                let reason = crate::names::clean_reason(&reason);
                warn!(?target, %reason, "the host could not show the display");
                refused.send_replace(Some(reason));
            }
            Ok(Some(HostMessage::FormatsRefused { reason })) => {
                let reason = crate::names::clean_reason(&reason);
                warn!(%reason, "the host could not stream the formats asked for");
                refused.send_replace(Some(reason));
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
            Ok(None) => return,
            Err(error) => {
                debug!(%error, "control stream from the host ended");
                return;
            }
        }
    }
}

/// A frame stream that ended, whole or not.
enum Finished {
    Frame(VideoFrame),
    Lost,
}

async fn receive_video(
    connection: quinn::Connection,
    out: FrameQueue,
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
                        Ok(frame) => {
                            let bytes = (HEADER_LEN + frame.data.len()) as u64;
                            video_bytes.fetch_add(bytes, Ordering::Relaxed);
                            Finished::Frame(frame)
                        }
                        Err(error) => {
                            // A frame cut off by the session ending is no loss worth reporting.
                            if connection.close_reason().is_none() {
                                warn!(%error, "lost a video frame");
                            }
                            Finished::Lost
                        }
                    };
                    // Fails only once the session is over.
                    let _ = finished.send(outcome).await;
                });
            }
        })
    };
    let mut sequencer = Sequencer::new();
    while let Some(finished) = finished_rx.recv().await {
        if out.is_closed() {
            break;
        }
        let delivery = match finished {
            Finished::Frame(frame) => sequencer.accept(frame, &out),
            Finished::Lost => sequencer.lost(),
        };
        if delivery == Delivery::NeedKeyframe {
            input.request_keyframe();
        }
    }
    accept.abort();
}

async fn read_frame(stream: &mut quinn::RecvStream, clock: &SessionClock) -> Result<VideoFrame> {
    let ended = || NetError::Protocol("video stream ended inside its header");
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
    let header = FrameHeader::decode(&header)
        .map_err(|_| NetError::Protocol("video stream has a malformed header"))?;
    let data = stream.read_to_end(MAX_FRAME_BYTES).await?;
    Ok(VideoFrame {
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
    })
}
