//! The host's side of the protocol: accepting connections, pairing, and running one session at a
//! time against whatever captures, encodes and injects input on this machine.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use deskstream_proto::audio::{AudioPacket, ClientAudio, HostAudio, MAX_PACKET_BYTES};
use deskstream_proto::control::{
    ClientHello, ClientMessage, ClientOpening, CursorImage, Datagram, Display, DisplayId,
    ExtensibleHostHello, ExtensibleOpening, ExtensiblePresence, Fit, HostHello, HostMessage,
    Machine, Os, PairRefusal, Presence, Slot, StreamInfo, Streaming, Target, VideoFormat,
    VirtualMode, decode_json_body,
};
use deskstream_proto::input::InputEvent;
use deskstream_proto::share::{MAX_TRANSFERS, Sharing};
use deskstream_proto::{
    CloseCode, MIN_PROTOCOL_VERSION, PROTOCOL_VERSION, local_capabilities, negotiate_protocol,
};
use tokio::runtime::Handle;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tracing::{debug, info, warn};

use crate::audio::{AudioSink, EncodedAudio, MicrophonePacket, send_audio};
use crate::cursor::CursorSink;
use crate::error::{NetError, Result};
use crate::frames::FrameSink;
use crate::framing;
use crate::identity::Fingerprint;
use crate::pairing::{self, PAIRING_WINDOW, PairedPeer, PairingGate, PairingSlot, Ticket};
use crate::pin::Pin;
use crate::share::{
    self, Announcements, Clipboard, FilesCommand, ReceivedFiles, ShareLink, ShareStatus,
};
use crate::store::{PairedClient, PairedClients};
use crate::streams::{self, Streams, micros};
use crate::switch::{check_make, check_target, names};
use crate::tls::peer_fingerprint;
use crate::transport;

/// How long a connection has to finish its TLS handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a client has from the handshake to its session starting, or to the end of pairing.
const OPENING_TIMEOUT: Duration = Duration::from_secs(10);
/// TLS handshakes in progress, in all and from one address. Nobody is known before a handshake
/// finishes, so these bound what a flood costs, and address validation means an attacker needs
/// many real addresses, not spoofed ones, to fill the pool a paired client also needs.
const MAX_HANDSHAKES: usize = 32;
const MAX_HANDSHAKES_PER_ADDRESS: usize = 4;
/// Unpaired peers handled at once. They can only pair, so a stranger filling these delays pairing
/// but never a paired client, which needs no slot.
const MAX_UNPAIRED: usize = 4;

/// What a client asked of its session as a whole.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionRequest {
    /// The formats both sides support, in the client's order of preference: the platform sends
    /// the first one it can start, and never one outside this list.
    pub formats: Vec<VideoFormat>,
    pub audio: ClientAudio,
    /// Displays to make as the session starts, each checked, on a platform that
    /// [`HostPlatform::makes_displays`]; empty on any other.
    pub make: Vec<VirtualMode>,
    /// Who the session is for, so a display made for it can carry the client's name and be
    /// recognised by the OS the next time.
    pub client: SessionClient,
}

/// What one stream shows, and what it may be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct View {
    /// A display the host lists, or one to make that passed [`VirtualMode::check`] on a platform
    /// that [`HostPlatform::makes_displays`]; None for the main display.
    pub target: Option<Target>,
    /// The client's window for it.
    pub fit: Fit,
    /// The most bits per second the stream takes, below what the platform would choose.
    pub max_bitrate: Option<u32>,
}

/// One client's session on the host machine: what it does with sound and input, and the
/// streams it opens. The host stops every stream before it drops the session. Dropping it
/// releases every key and button the session still holds, on a blocking thread, so it may wait
/// on the OS.
pub trait PlatformSession: Send + Sync + 'static {
    /// What the session does with sound. It may only claim what the request asked for; the
    /// host holds it to that either way.
    fn audio(&self) -> HostAudio;

    /// A positioned event lands on the display stream `slot` shows; one for a stream not open
    /// lands nowhere, though a key or button still lets go.
    fn input(&self, slot: Slot, event: InputEvent);

    /// One packet of the client's microphone, in the order it arrived, which may not be the
    /// order it was sent in. Only called when [`PlatformSession::audio`] takes the microphone.
    /// Called on the network's thread, so it must not block.
    fn microphone(&self, packet: MicrophonePacket);

    /// The displays made for [`SessionRequest::make`], in its order: None for each the platform
    /// could not make.
    fn made(&self) -> Vec<Option<DisplayId>>;

    /// Whether display `id` was made for this session's client, in this session or kept from an
    /// earlier one, so the client may remove it. Called on the network's thread, so it must not
    /// block.
    fn yours(&self, id: DisplayId) -> bool {
        let _ = id;
        false
    }

    /// Removes display `id`, which [`PlatformSession::yours`] says is the client's. Stream 0
    /// showing it moves to the main display, as when a display goes away, and another stream
    /// showing it closes; it goes once no stream shows it. Called on the network's thread, so it
    /// must not block. The error is a lower-case reason shown to the client after a colon.
    fn remove(&self, id: DisplayId) -> Result<(), String> {
        let _ = id;
        Err("this host makes no displays".to_owned())
    }

    /// Starts capturing `view` and encoding it into `sink` as stream `slot`, never while the
    /// slot's last stream is still being dropped. Called on a blocking thread, so it may wait for
    /// the capture to start. The platform calls
    /// [`FrameSink::begin_stream`] before the first frame. The encoder must check
    /// [`FrameSink::take_keyframe_request`] before every frame and report a frame it failed to
    /// produce with [`FrameSink::lost`], and a capture that stopped with
    /// [`FrameSink::capture_stopped`]. The error is a lower-case reason shown to the client
    /// after a colon.
    fn open(
        &self,
        slot: Slot,
        view: &View,
        sink: FrameSink,
    ) -> Result<Box<dyn PlatformStream>, String>;
}

/// One stream of a session: a display captured and encoded. Dropping it stops the capture, on a
/// blocking thread.
pub trait PlatformStream: Send + Sync + 'static {
    /// The stream being sent now.
    fn info(&self) -> StreamInfo;

    /// Starts encoding again in `format`, one of the formats requested, sized to `fit`, at the
    /// bitrate it would choose divided by `bitrate_divisor`, and returns the new stream. Every
    /// frame from before reaches the sink before [`FrameSink::begin_stream`], which comes before
    /// any frame from after. Called on a blocking thread. On an error the stream carries on as it
    /// was.
    fn restart(
        &self,
        format: VideoFormat,
        fit: Fit,
        bitrate_divisor: u32,
    ) -> Result<StreamInfo, String>;

    /// Moves the stream to `target`, in the format and at the bitrate divisor it has, sized to
    /// the fit it has, and returns the new stream. Input for its slot lands on
    /// that display from here on. Displays made for the session stay until it ends, and asking
    /// for the shape of one shows it again. The ordering of frames is as for
    /// [`PlatformStream::restart`]. Called on a blocking thread. On an error the stream carries
    /// on as it was.
    fn show(&self, target: Target) -> Result<StreamInfo, String>;
}

/// Capture, encoding and input injection on the host machine.
pub trait HostPlatform: Send + Sync + 'static {
    /// The formats this machine can encode, in any order.
    fn formats(&self) -> Vec<VideoFormat>;

    /// Whether it can make a display for a session, [`Target::Virtual`]. Sessions on a platform
    /// that cannot are never asked to.
    fn makes_displays(&self) -> bool;

    /// Starts a session, making the displays it asks for, before any stream opens. Called on a
    /// blocking thread, and never while another session is still running. The error is a
    /// lower-case reason shown to the client after a colon.
    ///
    /// A platform that can leave the pointer out of the video reports its shape to `cursor`, and
    /// the client draws it locally. One that cannot draws it into the video and never reports.
    ///
    /// When the client asked for sound and the platform can capture it, it encodes the sound
    /// into `sound`.
    fn start_session(
        &self,
        request: &SessionRequest,
        cursor: CursorSink,
        sound: AudioSink,
    ) -> Result<Box<dyn PlatformSession>, String>;

    /// This machine's clipboard, which sessions share while both sides allow it, or None when
    /// the platform has none to offer.
    fn clipboard(&self) -> Option<Arc<dyn Clipboard>>;
    /// Locks the machine's screen, as a client asks for when its session ends. Called on a
    /// blocking thread once the session's capture has stopped. The error is a lower-case
    /// reason for the log.
    fn lock_screen(&self) -> Result<(), String>;

    /// Where files a client sends are kept, or None when the platform keeps none.
    fn received_files(&self) -> Option<ReceivedFiles>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PairedEvent {
    /// Monotonically increasing sequence number so listeners can tell a new pairing (including a
    /// re-pairing of the same device) from one they already handled.
    pub sequence: u64,
    pub peer: PairedPeer,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HostStatus {
    /// The client in session.
    pub session: Option<SessionClient>,
    /// The PIN while pairing is open.
    pub pairing_pin: Option<Pin>,
    /// The client that paired most recently.
    pub last_paired: Option<PairedEvent>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionClient {
    /// The name it paired with.
    pub name: String,
    pub fingerprint: Fingerprint,
}

/// What a session follows from the host, and what it reports to it.
struct SessionControls {
    /// What the host lets the session share.
    mine: watch::Receiver<Sharing>,
    files: mpsc::UnboundedReceiver<FilesCommand>,
    shared: watch::Sender<ShareStatus>,
}

struct Active {
    id: u64,
    fingerprint: Fingerprint,
    connection: quinn::Connection,
    /// Closes once the session has torn down: `changed()` then returns an error.
    ended: watch::Receiver<()>,
    /// What the host lets this session share, followed as it changes.
    sharing: watch::Sender<Sharing>,
    /// Lock the screen when this session ends: as its client asked once it started, and until
    /// then as the session it replaced asked, so a takeover that fails still locks.
    lock_when_ended: bool,
    files: mpsc::UnboundedSender<FilesCommand>,
    shared: watch::Receiver<ShareStatus>,
}

/// A session's place as the host's one active session. Dropping it tears down in order on a
/// blocking thread: its streams, the platform session, then the active entry, then the signal
/// a replacing session waits on. Every way out of a session, early or not, goes through here.
struct Registration {
    inner: Arc<Inner>,
    id: u64,
    streams: Vec<Arc<dyn PlatformStream>>,
    platform: Option<Arc<dyn PlatformSession>>,
    ended: Option<watch::Sender<()>>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let streams = std::mem::take(&mut self.streams);
        let platform = self.platform.take();
        let ended = self.ended.take();
        let inner = Arc::clone(&self.inner);
        let id = self.id;
        let teardown = move || {
            drop(streams);
            drop(platform);
            // Once the capture has stopped and the input is released. A session another took
            // over is no longer active, and leaves the screen to it.
            if inner.locks_when_ended(id) {
                match inner.platform.lock_screen() {
                    Ok(()) => info!("locked the screen as the client asked"),
                    Err(reason) => warn!(%reason, "could not lock the screen"),
                }
            }
            inner.end_session(id);
            drop(ended);
        };
        match Handle::try_current() {
            Ok(runtime) => drop(runtime.spawn_blocking(teardown)),
            Err(_) => teardown(),
        }
    }
}

struct Inner {
    name: String,
    os: Os,
    machine: Option<Machine>,
    clients: Mutex<PairedClients>,
    pairing: Mutex<PairingSlot>,
    platform: Arc<dyn HostPlatform>,
    active: Mutex<Option<Active>>,
    next_session: AtomicU64,
    status: watch::Sender<HostStatus>,
    /// Changes whenever a client is unpaired, so connections watching presence can recheck.
    unpaired: watch::Sender<()>,
    /// The displays a session can show, in the order clients number them.
    displays: watch::Sender<Vec<Display>>,
    runtime: Handle,
}

#[derive(Clone)]
pub struct Host {
    inner: Arc<Inner>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while holding one of these locks leaves plain data behind, still usable.
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn close(connection: &quinn::Connection, code: CloseCode) {
    connection.close(quinn::VarInt::from_u32(code as u32), b"");
}

impl Host {
    /// `runtime` runs the timer that closes pairing windows.
    pub fn new(
        name: String,
        os: Os,
        machine: Option<Machine>,
        clients: PairedClients,
        platform: Arc<dyn HostPlatform>,
        runtime: Handle,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                name,
                os,
                machine,
                clients: Mutex::new(clients),
                pairing: Mutex::new(PairingSlot::default()),
                platform,
                active: Mutex::new(None),
                next_session: AtomicU64::new(0),
                status: watch::Sender::new(HostStatus::default()),
                unpaired: watch::Sender::new(()),
                displays: watch::Sender::new(Vec::new()),
                runtime,
            }),
        }
    }

    pub fn status(&self) -> watch::Receiver<HostStatus> {
        self.inner.status.subscribe()
    }

    /// Tells clients which displays this machine has, at start and whenever they change. A
    /// session asking for a display missing here is refused, and switching to one is too.
    pub fn set_displays(&self, mut displays: Vec<Display>) {
        Display::arrange(&mut displays);
        self.inner.displays.send_if_modified(|current| {
            let changed = *current != displays;
            if changed {
                info!(displays = %names(&displays), "displays changed");
                *current = displays;
            }
            changed
        });
    }

    pub fn paired_clients(&self) -> Vec<PairedClient> {
        lock(&self.inner.clients).list().to_vec()
    }

    /// Ends the active session, if any.
    pub fn disconnect(&self) {
        if let Some(active) = lock(&self.inner.active).as_ref() {
            close(&active.connection, CloseCode::Normal);
        }
    }

    /// Records a peer as a paired client without running a PIN window, used when this device
    /// initiated mutual pairing with that peer as a client.
    pub fn add_paired(&self, name: String, fingerprint: Fingerprint) -> Result<()> {
        lock(&self.inner.clients).add(name, fingerprint)?;
        self.inner.status.send_modify(|_| {});
        Ok(())
    }

    /// Forgets a client and ends its session if it has one.
    pub fn unpair(&self, fingerprint: Fingerprint) -> Result<bool> {
        let removed = lock(&self.inner.clients).remove(fingerprint)?;
        self.inner.unpaired.send_replace(());
        if let Some(active) = lock(&self.inner.active).as_ref()
            && active.fingerprint == fingerprint
        {
            close(&active.connection, CloseCode::NotPaired);
        }
        if removed {
            self.inner.status.send_modify(|_| {});
        }
        Ok(removed)
    }

    /// What the session in progress shares and has shared.
    pub fn share_status(&self) -> Option<ShareStatus> {
        let active = lock(&self.inner.active);
        active.as_ref().map(|active| *active.shared.borrow())
    }

    /// Stops files on the way to or from the session's client.
    pub fn cancel_files(&self) {
        if let Some(active) = lock(&self.inner.active).as_ref() {
            // Fails only once the session ended.
            let _ = active.files.send(FilesCommand::Cancel);
        }
    }

    /// Sets what sessions with a client share, and applies it to the client's session if it
    /// has one. Returns whether the client is paired.
    pub fn set_sharing(&self, fingerprint: Fingerprint, sharing: Sharing) -> Result<bool> {
        // Under the clients lock, as `register` reads the setting, so a session starting now
        // gets either the old setting and this change, or the new one.
        let clients = &mut *lock(&self.inner.clients);
        if !clients.set_sharing(fingerprint, sharing)? {
            return Ok(false);
        }
        if let Some(active) = lock(&self.inner.active).as_ref()
            && active.fingerprint == fingerprint
        {
            // A file being sent stops at any change, so only a real one notifies.
            active
                .sharing
                .send_if_modified(|current| std::mem::replace(current, sharing) != sharing);
        }
        self.inner.status.send_modify(|_| {});
        Ok(true)
    }

    /// Opens pairing for [`PAIRING_WINDOW`] and returns the PIN to show. Opening again replaces
    /// the PIN.
    pub fn open_pairing(&self) -> Pin {
        let (id, pin) = {
            let mut slot = lock(&self.inner.pairing);
            let opened = slot.open();
            self.inner.publish_pin(&mut slot);
            opened
        };
        let inner = Arc::clone(&self.inner);
        self.inner.runtime.spawn(async move {
            tokio::time::sleep(PAIRING_WINDOW).await;
            let mut slot = lock(&inner.pairing);
            slot.close_if(id);
            inner.publish_pin(&mut slot);
        });
        pin
    }

    pub fn close_pairing(&self) {
        let mut slot = lock(&self.inner.pairing);
        slot.close();
        self.inner.publish_pin(&mut slot);
    }

    /// Accepts connections until the endpoint closes.
    pub async fn serve(&self, endpoint: quinn::Endpoint) {
        let handshakes = Arc::new(HandshakeLimiter::default());
        let unpaired = Arc::new(Semaphore::new(MAX_UNPAIRED));
        while let Some(incoming) = endpoint.accept().await {
            // A retry round trip proves the client owns its source address before the host does
            // any handshake work for it.
            if !incoming.remote_address_validated() {
                // Fails only for an address already validated, which this branch excludes.
                let _ = incoming.retry();
                continue;
            }
            let Some(handshake) = handshakes.try_acquire(source(incoming.remote_address().ip()))
            else {
                debug!(remote = %incoming.remote_address(), "refused: too many handshakes");
                incoming.refuse();
                continue;
            };
            let inner = Arc::clone(&self.inner);
            let unpaired = Arc::clone(&unpaired);
            tokio::spawn(async move {
                let remote = incoming.remote_address();
                if let Err(error) = inner.handle(incoming, handshake, unpaired).await {
                    debug!(%remote, %error, "connection ended");
                }
            });
        }
    }
}

/// The source a handshake counts against: an IPv4 address, or an IPv6 /64, since one machine can
/// hold any number of addresses in its /64.
fn source(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(v6) => {
            let mut segments = v6.segments();
            segments[4..].fill(0);
            IpAddr::from(segments)
        }
        v4 => v4,
    }
}

#[derive(Default)]
struct HandshakeLimiter {
    in_progress: Mutex<HashMap<IpAddr, usize>>,
}

/// One handshake's place in the limiter, given back when dropped.
struct HandshakeSlot {
    limiter: Arc<HandshakeLimiter>,
    address: IpAddr,
}

impl HandshakeLimiter {
    fn try_acquire(self: &Arc<Self>, address: IpAddr) -> Option<HandshakeSlot> {
        let mut in_progress = lock(&self.in_progress);
        let total: usize = in_progress.values().sum();
        let from_address = in_progress.get(&address).copied().unwrap_or(0);
        if total >= MAX_HANDSHAKES || from_address >= MAX_HANDSHAKES_PER_ADDRESS {
            return None;
        }
        in_progress.insert(address, from_address + 1);
        Some(HandshakeSlot {
            limiter: Arc::clone(self),
            address,
        })
    }
}

impl Drop for HandshakeSlot {
    fn drop(&mut self) {
        let mut in_progress = lock(&self.limiter.in_progress);
        if let Some(count) = in_progress.get_mut(&self.address) {
            *count -= 1;
            if *count == 0 {
                in_progress.remove(&self.address);
            }
        }
    }
}

impl PairingGate for Inner {
    fn begin(&self) -> Result<Ticket, PairRefusal> {
        let mut slot = lock(&self.pairing);
        let ticket = slot.begin();
        self.publish_pin(&mut slot);
        ticket
    }

    fn fail(&self, ticket: &Ticket) -> PairRefusal {
        let mut slot = lock(&self.pairing);
        let refusal = slot.fail(ticket);
        warn!(
            reason = refusal.reason(),
            "pairing attempt with a wrong PIN"
        );
        self.publish_pin(&mut slot);
        refusal
    }

    fn succeed(&self, ticket: &Ticket, peer: &PairedPeer) -> Result<bool> {
        let mut slot = lock(&self.pairing);
        let paired = slot.succeed(ticket, || {
            lock(&self.clients).add(peer.name.clone(), peer.fingerprint)
        })?;
        if !paired {
            return Ok(false);
        }
        self.publish_pin(&mut slot);
        info!(client = %peer.name, fingerprint = %peer.fingerprint.short(), "paired");
        let peer = peer.clone();
        self.status.send_modify(|status| {
            let sequence = status
                .last_paired
                .as_ref()
                .map_or(1, |event| event.sequence + 1);
            status.last_paired = Some(PairedEvent { sequence, peer });
        });
        Ok(true)
    }
}

impl Inner {
    /// Mirrors the pairing window into the status, under the pairing lock so updates stay ordered.
    fn publish_pin(&self, slot: &mut PairingSlot) {
        let pin = slot.pin().cloned();
        self.status.send_if_modified(|status| {
            let changed = status.pairing_pin != pin;
            status.pairing_pin = pin;
            changed
        });
    }

    async fn handle(
        self: Arc<Self>,
        incoming: quinn::Incoming,
        handshake: HandshakeSlot,
        unpaired: Arc<Semaphore>,
    ) -> Result<()> {
        let connection = match tokio::time::timeout(HANDSHAKE_TIMEOUT, incoming).await {
            Ok(connection) => connection.map_err(NetError::from_connection)?,
            Err(_) => return Err(NetError::Protocol("handshake did not finish in time")),
        };
        drop(handshake);
        let fingerprint = peer_fingerprint(&connection)
            .ok_or(NetError::Protocol("client presented no certificate"))?;
        let paired = lock(&self.clients).find(fingerprint).is_some();
        let _slot: Option<OwnedSemaphorePermit> = if paired {
            None
        } else {
            match unpaired.try_acquire_owned() {
                Ok(slot) => Some(slot),
                Err(_) => {
                    close(&connection, CloseCode::Busy);
                    return Err(NetError::Closed(CloseCode::Busy));
                }
            }
        };
        // One deadline for everything before a session, so an unpaired peer holds its slot no
        // longer than this.
        let deadline = tokio::time::Instant::now() + OPENING_TIMEOUT;
        let opened = tokio::time::timeout_at(deadline, async {
            let (send, mut recv) = connection
                .accept_bi()
                .await
                .map_err(NetError::from_connection)?;
            let opening: ClientOpening = framing::expect(&mut recv, "client sent nothing").await?;
            Ok::<_, NetError>((send, recv, opening))
        })
        .await;
        let (send, recv, opening) = match opened {
            Ok(result) => result?,
            Err(_) => {
                close(&connection, CloseCode::ProtocolError);
                return Err(NetError::Protocol("client sent nothing in time"));
            }
        };
        match opening {
            ClientOpening::Pair(start) => {
                self.finish_pairing(
                    &connection,
                    deadline,
                    send,
                    recv,
                    PairRequest::Legacy(start),
                )
                .await
            }
            ClientOpening::Session(hello) => {
                self.session(connection, fingerprint, send, recv, hello, None)
                    .await
            }
            ClientOpening::Presence { protocol } => {
                self.presence(connection, fingerprint, send, protocol, protocol, false)
                    .await
            }
            ClientOpening::Extensible(bytes) => {
                let opening: ExtensibleOpening = match decode_json_body(&bytes) {
                    Ok(opening) => opening,
                    Err(error) => {
                        close(&connection, CloseCode::ProtocolError);
                        return Err(error.into());
                    }
                };
                match opening {
                    ExtensibleOpening::Pair(start) => {
                        self.finish_pairing(
                            &connection,
                            deadline,
                            send,
                            recv,
                            PairRequest::Extensible(start),
                        )
                        .await
                    }
                    ExtensibleOpening::Session(ext) => {
                        let range = (ext.min_protocol, ext.max_protocol);
                        let hello = ext.into_legacy(range.1);
                        self.session(connection, fingerprint, send, recv, hello, Some(range))
                            .await
                    }
                    ExtensibleOpening::Presence(req) => {
                        self.presence(
                            connection,
                            fingerprint,
                            send,
                            req.min_protocol,
                            req.max_protocol,
                            true,
                        )
                        .await
                    }
                }
            }
        }
    }

    async fn finish_pairing(
        &self,
        connection: &quinn::Connection,
        deadline: tokio::time::Instant,
        mut send: quinn::SendStream,
        mut recv: quinn::RecvStream,
        request: PairRequest,
    ) -> Result<()> {
        let pairing = async {
            let result = match request {
                PairRequest::Legacy(start) => {
                    pairing::host_pair_legacy(
                        connection, &mut send, &mut recv, start, &self.name, self,
                    )
                    .await
                }
                PairRequest::Extensible(start) => {
                    pairing::host_pair_extensible(
                        connection, &mut send, &mut recv, start, &self.name, self,
                    )
                    .await
                }
            };
            // The client closes once it has read the result; finishing lets it arrive.
            let _ = send.finish();
            connection.closed().await;
            result
        };
        let result = match tokio::time::timeout_at(deadline, pairing).await {
            Ok(result) => result,
            Err(_) => Err(NetError::Protocol("client did not finish pairing in time")),
        };
        let code = match result {
            Ok(Some(_)) => CloseCode::Paired,
            Ok(None) => CloseCode::Normal,
            Err(_) => CloseCode::ProtocolError,
        };
        close(connection, code);
        result.map(|_| ())
    }

    /// Tells a paired client whether the host is free, then again on every change, until the
    /// client closes the connection or is unpaired.
    async fn presence(
        &self,
        connection: quinn::Connection,
        fingerprint: Fingerprint,
        mut send: quinn::SendStream,
        min_protocol: u32,
        max_protocol: u32,
        extensible: bool,
    ) -> Result<()> {
        let mut unpaired = self.unpaired.subscribe();
        // Watched beside the replies rather than between them, so a client that stops reading
        // cannot outlast its pairing behind a blocked write.
        let revoked = async {
            while lock(&self.clients).find(fingerprint).is_some() {
                if unpaired.changed().await.is_err() {
                    break;
                }
            }
        };
        tokio::select! {
            // First, so a stranger hears nothing before it is closed.
            biased;
            () = revoked => {
                close(&connection, CloseCode::NotPaired);
                Err(NetError::Closed(CloseCode::NotPaired))
            }
            // Lent rather than given: select drops the losing branch before running the winner,
            // and a dropped stream ends cleanly, which the client would read before the close.
            answered = self.answer_presence(
                &connection,
                fingerprint,
                &mut send,
                min_protocol,
                max_protocol,
                extensible,
            ) => answered,
        }
    }

    async fn answer_presence(
        &self,
        connection: &quinn::Connection,
        fingerprint: Fingerprint,
        send: &mut quinn::SendStream,
        min_protocol: u32,
        max_protocol: u32,
        extensible: bool,
    ) -> Result<()> {
        let negotiated = negotiate_protocol(
            MIN_PROTOCOL_VERSION,
            PROTOCOL_VERSION,
            min_protocol,
            max_protocol,
        );
        let mut status = self.status.subscribe();
        let mut displays = self.displays.subscribe();
        let mut sent = None;
        loop {
            let streaming = match &status.borrow_and_update().session {
                None => Streaming::Nobody,
                Some(client) if client.fingerprint == fingerprint => Streaming::You,
                Some(client) => Streaming::Other(client.name.clone()),
            };
            let now = (streaming, displays.borrow_and_update().clone());
            if sent.as_ref() != Some(&now) {
                if extensible {
                    let presence = ExtensiblePresence {
                        protocol: negotiated.unwrap_or(0),
                        min_protocol: MIN_PROTOCOL_VERSION,
                        max_protocol: PROTOCOL_VERSION,
                        host_name: self.name.clone(),
                        streaming: now.0.clone(),
                        os: self.os,
                        machine: self.machine,
                        displays: now.1.clone(),
                        makes_displays: self.platform.makes_displays(),
                        capabilities: local_capabilities(),
                    };
                    framing::send_json(send, &presence).await?;
                } else {
                    let presence = Presence {
                        protocol: negotiated.unwrap_or(PROTOCOL_VERSION),
                        host_name: self.name.clone(),
                        streaming: now.0.clone(),
                        os: self.os,
                        machine: self.machine,
                        displays: now.1.clone(),
                        makes_displays: self.platform.makes_displays(),
                    };
                    framing::send(send, &presence).await?;
                }
                sent = Some(now);
            }
            if negotiated.is_none() {
                // The client reads the host's version from the reply, then closes.
                let _ = send.finish();
                let _ = tokio::time::timeout(OPENING_TIMEOUT, connection.closed()).await;
                close(connection, CloseCode::VersionMismatch);
                return Err(NetError::Closed(CloseCode::VersionMismatch));
            }
            tokio::select! {
                changed = status.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                }
                changed = displays.changed() => {
                    if changed.is_err() {
                        return Ok(());
                    }
                }
                _ = connection.closed() => return Ok(()),
            }
        }
    }

    async fn session(
        self: Arc<Self>,
        connection: quinn::Connection,
        fingerprint: Fingerprint,
        mut send: quinn::SendStream,
        recv: quinn::RecvStream,
        hello: ClientHello,
        extensible_range: Option<(u32, u32)>,
    ) -> Result<()> {
        // Refused early so an unpaired peer never gets as far as a reply; `register` repeats
        // the check under the lock that makes it final.
        if lock(&self.clients).find(fingerprint).is_none() {
            close(&connection, CloseCode::NotPaired);
            return Err(NetError::Closed(CloseCode::NotPaired));
        }
        let (peer_min, peer_max) = extensible_range.unwrap_or((hello.protocol, hello.protocol));
        let extensible = extensible_range.is_some();
        let Some(negotiated) =
            negotiate_protocol(MIN_PROTOCOL_VERSION, PROTOCOL_VERSION, peer_min, peer_max)
        else {
            let reason = format!(
                "the host speaks protocol {MIN_PROTOCOL_VERSION}..={PROTOCOL_VERSION} and the client {peer_min}..={peer_max}"
            );
            if extensible {
                framing::send_json(
                    &mut send,
                    &ExtensibleHostHello::Refused {
                        protocol: 0,
                        min_protocol: MIN_PROTOCOL_VERSION,
                        max_protocol: PROTOCOL_VERSION,
                        reason,
                    },
                )
                .await?;
            } else {
                framing::send(
                    &mut send,
                    &HostHello::Refused {
                        protocol: PROTOCOL_VERSION,
                        reason,
                    },
                )
                .await?;
            }
            close(&connection, CloseCode::VersionMismatch);
            return Err(NetError::Closed(CloseCode::VersionMismatch));
        };
        let wire = if extensible {
            WireFormat::Extensible(negotiated)
        } else {
            WireFormat::Legacy(negotiated)
        };

        // Before registering, which would end the session already running.
        let encodable = self.platform.formats();
        let formats = common_formats(&hello.formats, &encodable);
        if formats.is_empty() {
            let reason = format!(
                "the host encodes {} and the client decodes {}",
                VideoFormat::names(&encodable),
                VideoFormat::names(&hello.formats)
            );
            return refuse(&connection, &mut send, wire, reason).await;
        }
        if let Some(target) = &hello.show {
            let displays = self.displays.borrow().clone();
            if let Err(reason) =
                check_target(target, &displays, &[], self.platform.makes_displays())
            {
                return refuse(&connection, &mut send, wire, reason).await;
            }
            // Taking over that session would remove the display.
            if let Target::Display(id) = target
                && displays
                    .iter()
                    .any(|listed| listed.id == *id && listed.for_session)
            {
                let reason = format!(
                    "display {} was made for the session running now and goes when it ends",
                    id.0
                );
                return refuse(&connection, &mut send, wire, reason).await;
            }
        }
        if let Err(reason) = check_make(&hello.make, hello.show.as_ref()) {
            return refuse(&connection, &mut send, wire, reason).await;
        }

        let Some((client, mut registration, controls)) =
            self.register(fingerprint, &connection).await
        else {
            close(&connection, CloseCode::NotPaired);
            return Err(NetError::Closed(CloseCode::NotPaired));
        };
        if !self.is_active(registration.id) {
            // Another session replaced this one while it waited for its own predecessor.
            return Err(NetError::Closed(CloseCode::Replaced));
        }

        let (cursor, cursor_updates) = CursorSink::new();
        let (sound, sound_packets) = AudioSink::new();
        let request = SessionRequest {
            formats: formats.clone(),
            audio: hello.audio,
            make: if self.platform.makes_displays() {
                hello.make.clone()
            } else {
                Vec::new()
            },
            client: SessionClient {
                name: client.name.clone(),
                fingerprint,
            },
        };
        let inner = Arc::clone(&self);
        let started = tokio::task::spawn_blocking(move || {
            inner.platform.start_session(&request, cursor, sound)
        })
        .await;
        let platform: Arc<dyn PlatformSession> = match started {
            Ok(Ok(platform)) => platform.into(),
            Ok(Err(reason)) => {
                drop(registration);
                return refuse(&connection, &mut send, wire, reason).await;
            }
            Err(_) => {
                drop(registration);
                let reason = "the capture crashed while starting".to_owned();
                return refuse(&connection, &mut send, wire, reason).await;
            }
        };
        registration.platform = Some(Arc::clone(&platform));
        let made = if self.platform.makes_displays() {
            platform.made()
        } else {
            vec![None; hello.make.len()]
        };
        let first_made = made.iter().flatten().next().copied().map(Target::Display);

        // The host's clock for this session; the client relates frame times to it by pinging.
        let epoch = std::time::Instant::now();
        let (messages, messages_rx) = mpsc::channel(MESSAGE_QUEUE);
        // Subscribed before reading, so a change from here on reaches the client too. Read
        // before sending: a guard held across the send would make the future unsendable.
        let mut display_changes = self.displays.subscribe();
        let displays = display_changes.borrow_and_update().clone();
        let mut streams = Streams::new(streams::Session {
            platform: Arc::clone(&platform),
            encodable,
            formats,
            connection: connection.clone(),
            epoch,
            displays: self.displays.subscribe(),
            made: made.iter().flatten().copied().collect(),
            makes_displays: self.platform.makes_displays(),
            messages: messages.clone(),
            max_bitrate: hello.max_bitrate,
        });
        let info = match streams
            .open_first(hello.show.or(first_made), hello.fit)
            .await
        {
            Ok(info) => info,
            Err(reason) => {
                registration.streams = streams.end().await;
                drop(platform);
                drop(registration);
                return refuse(&connection, &mut send, wire, reason).await;
            }
        };
        let audio = platform.audio().within(hello.audio);
        // Without sound the packets are dropped before the client hears, which closes the
        // platform's sink.
        let sound_packets = audio.sound.then_some(sound_packets);
        // Transfer streams, and the window to fill them, only for a paired client in session:
        // before this a connection may open the control stream alone.
        connection.set_max_concurrent_bi_streams(quinn::VarInt::from_u32(1 + MAX_TRANSFERS));
        connection.set_receive_window(quinn::VarInt::from_u32(transport::SESSION_RECEIVE_WINDOW));
        // Control replies (pongs, cursor updates, stream changes) preempt queued video frames.
        let _ = send.set_priority(transport::CONTROL_PRIORITY);
        let allowed = *controls.mine.borrow();
        let accepted = match wire {
            WireFormat::Extensible(protocol) => {
                framing::send_json(
                    &mut send,
                    &ExtensibleHostHello::Accepted {
                        protocol,
                        min_protocol: MIN_PROTOCOL_VERSION,
                        max_protocol: PROTOCOL_VERSION,
                        host_name: self.name.clone(),
                        os: self.os,
                        stream: info,
                        audio,
                        sharing: allowed,
                        displays: marked(&*platform, displays),
                        makes_displays: self.platform.makes_displays(),
                        made,
                        capabilities: local_capabilities(),
                    },
                )
                .await
            }
            WireFormat::Legacy(protocol) => {
                framing::send(
                    &mut send,
                    &HostHello::Accepted {
                        protocol,
                        host_name: self.name.clone(),
                        os: self.os,
                        stream: info,
                        audio,
                        sharing: allowed,
                        displays: marked(&*platform, displays),
                        makes_displays: self.platform.makes_displays(),
                        made,
                    },
                )
                .await
            }
        };
        if let Err(error) = accepted {
            // Stream 0's tasks hold its capture until the streams end.
            registration.streams = streams.end().await;
            drop(platform);
            drop(registration);
            return Err(error);
        }
        // Only now is the session the client's own, rather than the one it replaced.
        self.set_lock_when_ended(registration.id, hello.requests.lock_when_ended);
        info!(client = %client.name, format = info.format.name(), width = info.width, height = info.height, fps = info.fps, display = info.display.0, sound = audio.sound, microphone = audio.microphone, "session started");
        self.status.send_modify(|status| {
            status.session = Some(SessionClient {
                name: client.name.clone(),
                fingerprint,
            });
        });

        let control_out = tokio::spawn(write_control(
            send,
            Arc::clone(&platform),
            cursor_updates,
            display_changes,
            messages_rx,
            Announcements::new(controls.mine.clone(), allowed),
        ));
        let (theirs, theirs_rx) = watch::channel(hello.sharing);
        let share_status = controls.shared.subscribe();
        let sharing = tokio::spawn(share::run(ShareLink {
            connection: connection.clone(),
            clipboard: self.platform.clipboard(),
            mine: controls.mine,
            theirs: theirs_rx,
            sends_current: false,
            status: controls.shared,
            received: self.platform.received_files(),
            commands: controls.files,
        }));
        let order = Arc::new(PointerOrder::default());
        let activity = Arc::new(Activity::default());
        let datagrams = tokio::spawn(read_datagrams(
            connection.clone(),
            Arc::clone(&platform),
            Arc::clone(&order),
            Arc::clone(&activity),
            audio.microphone.then_some(epoch),
        ));
        let (sound_on, sound_on_rx) = watch::channel(audio.sound);
        let sound = sound_packets.map(|packets| {
            tokio::spawn(send_sound(connection.clone(), packets, sound_on_rx, epoch))
        });
        let (client_messages, mut from_client) = mpsc::channel(MESSAGE_QUEUE);
        let reading = tokio::spawn(read_control(recv, client_messages));
        let control = Control {
            platform: &*platform,
            order: &order,
            activity: &activity,
            replies: Replies {
                tx: messages,
                epoch,
            },
            sound_on,
            theirs,
        };
        let idle_timeout = hello
            .requests
            .idle_timeout_secs
            .map(|secs| Duration::from_secs(secs.into()));
        let (result, code) = loop {
            tokio::select! {
                message = from_client.recv() => match message {
                    Some(Ok(message)) => control.act(message, &mut streams).await,
                    Some(Err(error)) => break (Err(error), CloseCode::Normal),
                    None => break (Ok(()), CloseCode::Normal),
                },
                event = streams.next() => {
                    if let Some(code) = streams.handle(event).await {
                        warn!(client = %client.name, reason = code.reason(), "the capture stopped");
                        break (Err(NetError::Closed(code)), code);
                    }
                }
                () = idle(&activity, idle_timeout) => {
                    info!(client = %client.name, "the client sent no input for its idle timeout");
                    let code = CloseCode::Idle;
                    break (Err(NetError::Closed(code)), code);
                }
            }
        };

        reading.abort();
        control_out.abort();
        datagrams.abort();
        if let Some(sound) = sound {
            sound.abort();
        }
        sharing.abort();
        // The aborted tasks hold the platform session and its streams; once they are gone the
        // registration holds the last references, so the captures stop on its blocking thread.
        let _ = datagrams.await;
        let _ = control_out.await;
        registration.streams = streams.end().await;
        drop(control);
        drop(platform);
        drop(registration);
        close(&connection, code);
        let path = connection.stats().path;
        // What the congestion controller made of the network, for tuning it.
        info!(
            client = %client.name,
            rtt_us = path.rtt.as_micros() as u64,
            min_rtt_us = path.min_rtt.as_micros() as u64,
            cwnd = path.cwnd,
            congestion_events = path.congestion_events,
            lost_packets = path.lost_packets,
            sent_packets = path.sent_packets,
            mtu = path.current_mtu,
            "session ended"
        );
        let shared = *share_status.borrow();
        if shared.sent + shared.received + shared.too_large > 0 {
            info!(
                client = %client.name,
                sent = shared.sent,
                received = shared.received,
                too_large = shared.too_large,
                "clipboard copies shared"
            );
        }
        result
    }

    /// Makes a paired client's connection the active session, or None when it is not paired. A
    /// session it replaces is closed, and its capture and held input are gone before this
    /// returns, so two never overlap on the platform. Platform teardown is bounded by the
    /// platform's own timeouts, so waiting for it cannot hang.
    async fn register(
        self: &Arc<Self>,
        fingerprint: Fingerprint,
        connection: &quinn::Connection,
    ) -> Option<(PairedClient, Registration, SessionControls)> {
        let id = self.next_session.fetch_add(1, Ordering::Relaxed);
        let (ended, ended_rx) = watch::channel(());
        // The lookup and the takeover happen under the clients lock, so an unpair either runs
        // first and refuses this session, or runs after and finds it active to close.
        let (client, previous, sharing) = {
            let clients = lock(&self.clients);
            let client = clients.find(fingerprint)?.clone();
            let (sharing, mine) = watch::channel(client.sharing());
            let (files, files_rx) = mpsc::unbounded_channel();
            let (shared, shared_rx) = watch::channel(ShareStatus::default());
            let mut active = lock(&self.active);
            let lock_when_ended = active.as_ref().is_some_and(|active| active.lock_when_ended);
            let previous = active.replace(Active {
                id,
                fingerprint,
                connection: connection.clone(),
                ended: ended_rx,
                sharing,
                lock_when_ended,
                files,
                shared: shared_rx,
            });
            let controls = SessionControls {
                mine,
                files: files_rx,
                shared,
            };
            (client, previous, controls)
        };
        if let Some(mut previous) = previous {
            info!("a new session replaces the current one");
            close(&previous.connection, CloseCode::Replaced);
            // Errors once the old session's registration is gone, which is the signal.
            let _ = previous.ended.changed().await;
        }
        let registration = Registration {
            inner: Arc::clone(self),
            id,
            streams: Vec::new(),
            platform: None,
            ended: Some(ended),
        };
        Some((client, registration, sharing))
    }

    fn is_active(&self, id: u64) -> bool {
        lock(&self.active)
            .as_ref()
            .is_some_and(|active| active.id == id)
    }

    fn set_lock_when_ended(&self, id: u64, lock_when_ended: bool) {
        if let Some(active) = lock(&self.active).as_mut().filter(|active| active.id == id) {
            active.lock_when_ended = lock_when_ended;
        }
    }

    fn locks_when_ended(&self, id: u64) -> bool {
        lock(&self.active)
            .as_ref()
            .is_some_and(|active| active.id == id && active.lock_when_ended)
    }

    fn end_session(&self, id: u64) {
        let mut active = lock(&self.active);
        if active.as_ref().is_some_and(|active| active.id == id) {
            *active = None;
            self.status.send_modify(|status| status.session = None);
        }
    }
}

/// The formats in both lists, in the client's order of preference.
pub(crate) fn common_formats(client: &[VideoFormat], host: &[VideoFormat]) -> Vec<VideoFormat> {
    let mut common: Vec<VideoFormat> = Vec::new();
    for format in client {
        if host.contains(format) && !common.contains(format) {
            common.push(*format);
        }
    }
    common
}

enum PairRequest {
    Legacy(deskstream_proto::control::PairStart),
    Extensible(deskstream_proto::control::ExtensiblePairStart),
}

#[derive(Clone, Copy)]
enum WireFormat {
    Legacy(u32),
    Extensible(u32),
}

async fn refuse(
    connection: &quinn::Connection,
    send: &mut quinn::SendStream,
    wire: WireFormat,
    reason: String,
) -> Result<()> {
    warn!(%reason, "could not start the stream");
    match wire {
        WireFormat::Extensible(protocol) => {
            framing::send_json(
                send,
                &ExtensibleHostHello::Refused {
                    protocol,
                    min_protocol: MIN_PROTOCOL_VERSION,
                    max_protocol: PROTOCOL_VERSION,
                    reason,
                },
            )
            .await?;
        }
        WireFormat::Legacy(protocol) => {
            framing::send(send, &HostHello::Refused { protocol, reason }).await?;
        }
    }
    let _ = send.finish();
    let _ = tokio::time::timeout(OPENING_TIMEOUT, connection.closed()).await;
    close(connection, CloseCode::StreamFailed);
    Err(NetError::Closed(CloseCode::StreamFailed))
}

/// Sends the platform's sound while the client has it on. Packets made while it is off are
/// dropped, so turning it back on resumes with current sound.
async fn send_sound(
    connection: quinn::Connection,
    mut packets: mpsc::Receiver<(u32, EncodedAudio)>,
    on: watch::Receiver<bool>,
    epoch: std::time::Instant,
) {
    while let Some((seq, packet)) = packets.recv().await {
        if !*on.borrow() {
            continue;
        }
        let packet = AudioPacket {
            seq,
            captured_us: micros(packet.captured_at.saturating_duration_since(epoch)),
            data: packet.data.to_vec(),
        };
        if !send_audio(&connection, packet) {
            return;
        }
    }
}

/// The newest pointer move the host knows the client sent, from a datagram or from the fence a
/// control-stream event carries. Moves arrive out of order, and none older than this applies.
#[derive(Default)]
struct PointerOrder {
    last: Mutex<Option<u32>>,
}

/// Sequence numbers wrap, so newer means ahead by less than half the range.
fn newer(seq: u32, than: u32) -> bool {
    (seq.wrapping_sub(than) as i32) > 0
}

impl PointerOrder {
    /// Applies a datagram move if it is newer than everything seen. The check and the input
    /// happen under one lock, so a click cannot land between them.
    fn apply_move(&self, seq: u32, apply: impl FnOnce()) {
        let mut last = lock(&self.last);
        if last.is_some_and(|last| !newer(seq, last)) {
            return;
        }
        *last = Some(seq);
        apply();
    }

    /// Applies a control-stream event. One that carries a position supersedes every move the
    /// client sent before it; keys and scrolls leave pending moves alone.
    fn apply_event(&self, event: &InputEvent, pointer_seq: u32, apply: impl FnOnce()) {
        let mut last = lock(&self.last);
        let positioned = matches!(
            event,
            InputEvent::Button { .. } | InputEvent::PointerMove { .. }
        );
        if positioned && last.is_none_or(|last| newer(pointer_seq, last)) {
            *last = Some(pointer_seq);
        }
        apply();
    }
}

/// Messages waiting to go out on the control stream, mostly answers to pings: a client sends
/// one every half second.
const MESSAGE_QUEUE: usize = 4;

/// Answers to the client on the control stream, and the session clock pongs read.
struct Replies {
    tx: mpsc::Sender<HostMessage>,
    epoch: std::time::Instant,
}

/// The host's side of the control stream: each pointer shape the platform reports and each
/// change to the displays, skipping any replaced before they went out, what the host lets the
/// session share when that changes, and `messages`.
async fn write_control(
    mut send: quinn::SendStream,
    platform: Arc<dyn PlatformSession>,
    mut cursor: watch::Receiver<Option<CursorImage>>,
    mut displays: watch::Receiver<Vec<Display>>,
    mut messages: mpsc::Receiver<HostMessage>,
    mut sharing: Announcements,
) {
    let mut shapes = true;
    let mut listing = true;
    loop {
        let message = tokio::select! {
            now = sharing.next() => HostMessage::Sharing(now),
            changed = cursor.changed(), if shapes => {
                if changed.is_err() {
                    shapes = false;
                    continue;
                }
                HostMessage::Cursor(cursor.borrow_and_update().clone())
            }
            changed = displays.changed(), if listing => {
                if changed.is_err() {
                    listing = false;
                    continue;
                }
                HostMessage::Displays(marked(&*platform, displays.borrow_and_update().clone()))
            }
            message = messages.recv() => match message {
                Some(message) => message,
                None => return,
            },
        };
        if let Err(error) = framing::send(&mut send, &message).await {
            debug!(%error, "control stream to the client closed");
            return;
        }
    }
}

/// Pointer moves, and microphone packets when the session takes them, which carry times on the
/// session's clock from `microphone`. Anything else, or a microphone the host did not accept, is
/// ignored: a datagram can be lost anyway, so dropping one is never a protocol error.
async fn read_datagrams(
    connection: quinn::Connection,
    platform: Arc<dyn PlatformSession>,
    order: Arc<PointerOrder>,
    activity: Arc<Activity>,
    microphone: Option<std::time::Instant>,
) {
    while let Ok(bytes) = connection.read_datagram().await {
        match deskstream_proto::control::decode_datagram(&bytes) {
            Ok(Datagram::PointerMove { seq, slot, x, y }) => {
                activity.saw_input();
                order.apply_move(seq, || {
                    platform.input(slot, InputEvent::PointerMove { x, y });
                });
            }
            Ok(Datagram::Audio(packet)) if packet.data.len() <= MAX_PACKET_BYTES => {
                if let Some(epoch) = microphone {
                    platform.microphone(MicrophonePacket::new(packet, epoch));
                }
            }
            Ok(Datagram::Audio(_)) | Err(_) => {}
        }
    }
}

/// What the control stream from the client acts on.
struct Control<'a> {
    platform: &'a dyn PlatformSession,
    order: &'a PointerOrder,
    activity: &'a Activity,
    replies: Replies,
    sound_on: watch::Sender<bool>,
    /// What the client lets the session share.
    theirs: watch::Sender<Sharing>,
}

impl Control<'_> {
    async fn act(&self, message: ClientMessage, streams: &mut Streams) {
        match message {
            ClientMessage::Input {
                slot,
                event,
                pointer_seq,
            } => {
                // The client releases everything on its own when its window loses focus.
                if event != InputEvent::ReleaseAll {
                    self.activity.saw_input();
                }
                let platform = self.platform;
                self.order
                    .apply_event(&event, pointer_seq, || platform.input(slot, event));
            }
            ClientMessage::Ping { client_us } => {
                let host_us = micros(self.replies.epoch.elapsed());
                // A pong that cannot queue is one sample fewer; the next ping replaces it.
                let _ = self
                    .replies
                    .tx
                    .try_send(HostMessage::Pong { client_us, host_us });
            }
            ClientMessage::Sound { on } => {
                // Without sound in the session nothing watches this.
                self.sound_on.send_replace(on);
            }
            ClientMessage::Sharing(sharing) => {
                self.theirs
                    .send_if_modified(|current| std::mem::replace(current, sharing) != sharing);
            }
            ClientMessage::Show { slot, target } => streams.show(slot, target).await,
            ClientMessage::Video { slot, formats, fit } => streams.video(slot, formats, fit).await,
            ClientMessage::RequestKeyframe { slot } => streams.request_keyframe(slot),
            ClientMessage::Open { slot, target, fit } => streams.ask_open(slot, target, fit).await,
            ClientMessage::Close { slot } => streams.close(slot),
            ClientMessage::Remove(id) => {
                let removed = if self.platform.yours(id) {
                    self.platform.remove(id)
                } else {
                    Err(format!("display {} was not made for this device", id.0))
                };
                if let Err(reason) = removed {
                    warn!(display = id.0, %reason, "did not remove a display");
                    // A client gone meanwhile ends the session on its own.
                    let _ = self
                        .replies
                        .tx
                        .send(HostMessage::RemoveRefused {
                            display: id,
                            reason,
                        })
                        .await;
                }
            }
        }
    }
}

/// `displays` as the session's client sees them: with the ones made for it marked.
fn marked(platform: &dyn PlatformSession, mut displays: Vec<Display>) -> Vec<Display> {
    for display in &mut displays {
        display.yours = platform.yours(display.id);
    }
    displays
}

/// When the client last sent input, for its idle timeout.
struct Activity {
    last: Mutex<std::time::Instant>,
}

impl Default for Activity {
    fn default() -> Self {
        Self {
            last: Mutex::new(std::time::Instant::now()),
        }
    }
}

impl Activity {
    fn saw_input(&self) {
        *lock(&self.last) = std::time::Instant::now();
    }

    fn last(&self) -> std::time::Instant {
        *lock(&self.last)
    }
}

/// Returns once `timeout` has passed since the client's last input; never without one.
async fn idle(activity: &Activity, timeout: Option<Duration>) {
    let Some(timeout) = timeout else {
        return std::future::pending().await;
    };
    loop {
        let due = activity.last() + timeout;
        if std::time::Instant::now() >= due {
            return;
        }
        tokio::time::sleep_until(due.into()).await;
    }
}

/// Hands on each message the client sends, and the error that ends the stream if one does.
async fn read_control(mut recv: quinn::RecvStream, out: mpsc::Sender<Result<ClientMessage>>) {
    loop {
        let message = match framing::recv::<ClientMessage>(&mut recv).await {
            Ok(Some(message)) => Ok(message),
            Ok(None) => return,
            Err(error) => Err(error),
        };
        let failed = message.is_err();
        if out.send(message).await.is_err() || failed {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handshakes_are_limited_per_address_and_in_all() {
        let limiter = Arc::new(HandshakeLimiter::default());
        let one = IpAddr::from([10, 0, 0, 1]);
        let mut held: Vec<_> = (0..MAX_HANDSHAKES_PER_ADDRESS)
            .map(|_| limiter.try_acquire(one).unwrap())
            .collect();
        assert!(
            limiter.try_acquire(one).is_none(),
            "one address gets only its share"
        );
        held.pop();
        assert!(
            limiter.try_acquire(one).is_some(),
            "a finished handshake frees its place"
        );

        let limiter = Arc::new(HandshakeLimiter::default());
        let held: Vec<_> = (0..MAX_HANDSHAKES)
            .map(|i| {
                limiter
                    .try_acquire(IpAddr::from([10, 0, 1, i as u8]))
                    .unwrap()
            })
            .collect();
        assert!(limiter.try_acquire(IpAddr::from([10, 0, 2, 1])).is_none());
        drop(held);
        assert!(lock(&limiter.in_progress).is_empty());
    }

    #[test]
    fn pointer_moves_sent_before_a_click_do_not_apply_after_it() {
        let applied = |order: &PointerOrder, seq| {
            let mut applied = false;
            order.apply_move(seq, || applied = true);
            applied
        };
        let click = InputEvent::Button {
            button: deskstream_proto::input::MouseButton::Left,
            down: true,
            x: 0,
            y: 0,
        };
        let key = InputEvent::Key {
            usage: 4,
            down: true,
        };
        let order = PointerOrder::default();
        assert!(applied(&order, 1));
        order.apply_event(&key, 3, || {});
        assert!(applied(&order, 2), "a key does not supersede a move");
        order.apply_event(&click, 4, || {});
        assert!(!applied(&order, 3), "a straggler from before the click");
        assert!(!applied(&order, 4));
        assert!(applied(&order, 5));
        order.apply_event(&click, 2, || {});
        assert!(!applied(&order, 4), "an older fence moves nothing back");

        let order = PointerOrder::default();
        assert!(applied(&order, u32::MAX));
        assert!(applied(&order, 0), "sequence numbers wrap");
        assert!(!applied(&order, u32::MAX - 1));
    }

    #[test]
    fn handshakes_count_by_ipv4_address_or_ipv6_prefix() {
        let mapped: IpAddr = "::ffff:10.0.0.1".parse().unwrap();
        assert_eq!(source(mapped), IpAddr::from([10, 0, 0, 1]));
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:bbbb::2".parse().unwrap();
        let c: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(source(a), source(b));
        assert_ne!(source(a), source(c));
    }
}
