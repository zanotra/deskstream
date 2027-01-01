//! Wire types shared by the DeskStream host and client: the messages on the control stream, the
//! header of each video frame, audio packets, input events, what the clipboard carries and the
//! key code tables both ends translate through.
//! Nothing here does I/O; `deskstream-net` carries these over QUIC.

pub mod audio;
pub mod control;
pub mod input;
pub mod keys;
mod pointer;
pub mod share;
pub mod video;

/// The ALPN both ends offer. A peer speaking another protocol fails the TLS handshake.
pub const ALPN: &[u8] = b"deskstream/1";

/// Highest protocol version this build speaks. Handshakes advertise
/// `MIN_PROTOCOL_VERSION..=PROTOCOL_VERSION` and negotiate the highest version both ends share,
/// so mismatched updates stay connectable whenever their ranges overlap.
pub const PROTOCOL_VERSION: u32 = 20;

/// Oldest protocol version this build still accepts and falls back to.
pub const MIN_PROTOCOL_VERSION: u32 = 19;

/// Capability advertised during pairing when a peer supports mutual two-way pairing.
pub const CAPABILITY_MUTUAL_PAIRING: &str = "mutual-pairing";

/// Capability of a host that takes [`control::ClientMessage::Pause`]. One without it ends the
/// session on a message it cannot decode, so clients never send it one.
pub const CAPABILITY_PAUSE: &str = "pause";

/// Capability of a client that takes [`control::HostMessage::Made`], so its session can start
/// before every display it asked for is made. A host waits for them all for one without it, which
/// would end the session on a message it cannot decode.
pub const CAPABILITY_MADE_LATER: &str = "made-later";

/// Capability of a client that sends its mouse wheel as it turned, on a system that does not speed
/// wheels up. A Mac host then scrolls as it would for a mouse of its own.
pub const CAPABILITY_RAW_WHEEL: &str = "raw-wheel";

/// Capabilities supported by this build on every system, exchanged in extensible handshakes.
pub fn local_capabilities() -> Vec<String> {
    vec![
        CAPABILITY_MUTUAL_PAIRING.to_owned(),
        CAPABILITY_PAUSE.to_owned(),
        CAPABILITY_MADE_LATER.to_owned(),
    ]
}

/// Negotiates the highest protocol version both ends support, or `None` when their ranges do not
/// overlap.
pub fn negotiate_protocol(
    local_min: u32,
    local_max: u32,
    peer_min: u32,
    peer_max: u32,
) -> Option<u32> {
    if local_min > local_max || peer_min > peer_max {
        return None;
    }
    let agreed = local_max.min(peer_max);
    (agreed >= local_min.max(peer_min)).then_some(agreed)
}

/// The UDP port a host listens on unless configured otherwise.
pub const DEFAULT_PORT: u16 = 7420;

/// Largest control message either side accepts, so a corrupt length cannot allocate gigabytes.
pub const MAX_CONTROL_MESSAGE: usize = 1 << 20;

/// Application close codes, sent with QUIC CONNECTION_CLOSE so the peer can say why it ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub enum CloseCode {
    Normal = 0,
    /// The host accepted a newer session and dropped this one.
    Replaced = 1,
    /// The client's certificate is not paired with this host.
    NotPaired = 2,
    /// Pairing finished; the client reconnects to start a session.
    Paired = 3,
    ProtocolError = 4,
    HostShutdown = 5,
    VersionMismatch = 6,
    /// The host could not start capture or encoding.
    StreamFailed = 7,
    /// The host is handling too many unpaired connections; pairing can be retried shortly.
    Busy = 8,
    /// The host's capture stopped during the session, for example when someone stopped sharing
    /// on the Mac.
    CaptureStopped = 9,
    /// The client sent no input for as long as it asked the host to wait.
    Idle = 10,
    /// The display the session showed went away: unplugged, or made for the session and lost.
    DisplayGone = 11,
}

impl CloseCode {
    pub fn from_u32(code: u32) -> Option<Self> {
        Some(match code {
            0 => Self::Normal,
            1 => Self::Replaced,
            2 => Self::NotPaired,
            3 => Self::Paired,
            4 => Self::ProtocolError,
            5 => Self::HostShutdown,
            6 => Self::VersionMismatch,
            7 => Self::StreamFailed,
            8 => Self::Busy,
            9 => Self::CaptureStopped,
            10 => Self::Idle,
            11 => Self::DisplayGone,
            _ => return None,
        })
    }

    /// Lower-case reason, for use after a colon.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Normal => "the session ended",
            Self::Replaced => "another client took over the session",
            Self::NotPaired => "this client is not paired with the host",
            Self::Paired => "pairing finished",
            Self::ProtocolError => "the peer sent something unexpected",
            Self::HostShutdown => "the host shut down",
            Self::VersionMismatch => "the host and client speak different protocol versions",
            Self::StreamFailed => "the host could not start the video stream",
            Self::Busy => "the host is busy with other connections; try again shortly",
            Self::CaptureStopped => "the Mac stopped sharing its screen",
            Self::Idle => "there was no keyboard or mouse input for the idle time set in Settings",
            Self::DisplayGone => "the display the session showed went away",
        }
    }
}
