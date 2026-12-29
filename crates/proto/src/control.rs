//! Messages on the control stream: the first bidirectional stream a client opens on a connection.
//! Each message is a little-endian `u32` length followed by its postcard encoding.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::MAX_CONTROL_MESSAGE;
use crate::audio::{AudioPacket, ClientAudio, HostAudio};
use crate::input::InputEvent;
use crate::share::Sharing;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Codec {
    H264,
    Hevc,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
        }
    }
}

/// A stream's codec, profile, chroma sampling and bit depth: what a client can decode and show,
/// and what a host sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VideoFormat {
    /// H.264 High: 4:2:0, 8-bit.
    H264,
    /// HEVC Main: 4:2:0, 8-bit.
    HevcMain,
    /// HEVC Main 4:4:4: full chroma, 8-bit.
    HevcMain444,
    /// HEVC Main 4:4:4 10: full chroma, 10-bit.
    HevcMain444_10,
}

impl VideoFormat {
    pub const ALL: [Self; 4] = [
        Self::HevcMain444_10,
        Self::HevcMain444,
        Self::HevcMain,
        Self::H264,
    ];

    pub fn codec(self) -> Codec {
        match self {
            Self::H264 => Codec::H264,
            Self::HevcMain | Self::HevcMain444 | Self::HevcMain444_10 => Codec::Hevc,
        }
    }

    /// Whether colour has as many samples as brightness, which keeps coloured text sharp.
    pub fn full_chroma(self) -> bool {
        matches!(self, Self::HevcMain444 | Self::HevcMain444_10)
    }

    /// A short name for command lines.
    pub fn id(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::HevcMain => "hevc",
            Self::HevcMain444 => "hevc-444",
            Self::HevcMain444_10 => "hevc-444-10",
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::H264 => "H.264 4:2:0",
            Self::HevcMain => "HEVC 4:2:0",
            Self::HevcMain444 => "HEVC 4:4:4",
            Self::HevcMain444_10 => "HEVC 4:4:4 10-bit",
        }
    }

    /// The names of `formats` as one phrase for messages and logs.
    pub fn names(formats: &[Self]) -> String {
        if formats.is_empty() {
            return "no video format".to_owned();
        }
        let names: Vec<&str> = formats.iter().map(|format| format.name()).collect();
        names.join(", ")
    }
}

impl std::str::FromStr for VideoFormat {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|format| format.id() == text)
            .ok_or_else(|| {
                let ids: Vec<&str> = Self::ALL.iter().map(|format| format.id()).collect();
                format!("unknown video format {text}; use one of {}", ids.join(", "))
            })
    }
}

/// The first message a client sends. It decides what the connection is for.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ClientOpening {
    /// Legacy v19 pairing (positional postcard, kept byte-compatible with protocol 19 peers).
    Pair(PairStart),
    /// Legacy v19 session opening (positional postcard, kept byte-compatible with protocol 19 peers).
    Session(ClientHello),
    /// Legacy v19 presence opening (positional postcard, kept byte-compatible with protocol 19 peers).
    Presence { protocol: u32 },
    /// Self-describing JSON opening (protocol 20+): carries a supported protocol range
    /// (`min_protocol..=max_protocol`) and capabilities, ignoring unknown fields so mismatched
    /// versions connect cleanly whenever their ranges overlap.
    Extensible(Vec<u8>),
}

/// Self-describing opening carried inside [`ClientOpening::Extensible`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExtensibleOpening {
    Pair(ExtensiblePairStart),
    Session(ExtensibleClientHello),
    Presence(ExtensiblePresenceRequest),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtensiblePresenceRequest {
    pub min_protocol: u32,
    pub max_protocol: u32,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// Host reply to [`ExtensibleOpening::Presence`], encoded as JSON so future fields are ignored by
/// older peers and missing fields default cleanly.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtensiblePresence {
    /// Negotiated protocol version, or `0` when the host and client ranges did not overlap.
    pub protocol: u32,
    pub min_protocol: u32,
    pub max_protocol: u32,
    pub host_name: String,
    pub streaming: Streaming,
    pub os: Os,
    #[serde(default)]
    pub machine: Option<Machine>,
    #[serde(default)]
    pub displays: Vec<Display>,
    #[serde(default)]
    pub makes_displays: bool,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtensibleClientHello {
    pub min_protocol: u32,
    pub max_protocol: u32,
    pub formats: Vec<VideoFormat>,
    pub fit: Fit,
    #[serde(default)]
    pub audio: ClientAudio,
    #[serde(default)]
    pub sharing: Sharing,
    #[serde(default)]
    pub show: Option<Target>,
    #[serde(default)]
    pub make: Vec<VirtualMode>,
    #[serde(default)]
    pub max_bitrate: Option<u32>,
    #[serde(default)]
    pub requests: SessionRequests,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

impl ExtensibleClientHello {
    pub fn into_legacy(self, protocol: u32) -> ClientHello {
        ClientHello {
            protocol,
            formats: self.formats,
            fit: self.fit,
            audio: self.audio,
            sharing: self.sharing,
            show: self.show,
            make: self.make,
            max_bitrate: self.max_bitrate,
            requests: self.requests,
        }
    }
}

/// Host reply to [`ExtensibleOpening::Session`], encoded as JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExtensibleHostHello {
    Accepted {
        protocol: u32,
        min_protocol: u32,
        max_protocol: u32,
        host_name: String,
        os: Os,
        stream: StreamInfo,
        audio: HostAudio,
        #[serde(default)]
        sharing: Sharing,
        #[serde(default)]
        displays: Vec<Display>,
        #[serde(default)]
        makes_displays: bool,
        #[serde(default)]
        made: Vec<Option<DisplayId>>,
        #[serde(default)]
        capabilities: Vec<String>,
    },
    Refused {
        /// Negotiated protocol version, or `0` when refused for version mismatch.
        protocol: u32,
        min_protocol: u32,
        max_protocol: u32,
        reason: String,
    },
}

/// Pairing request carried inside [`ExtensibleOpening::Pair`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtensiblePairStart {
    pub min_protocol: u32,
    pub max_protocol: u32,
    pub client_name: String,
    /// UDP port where this peer listens when hosting, so the host can also record it for mutual
    /// two-way pairing. None for tools that do not host.
    #[serde(default)]
    pub host_port: Option<u16>,
    pub spake: Vec<u8>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// Host reply to [`ExtensibleOpening::Pair`], encoded as JSON.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ExtensiblePairReply {
    Spake {
        protocol: u32,
        min_protocol: u32,
        max_protocol: u32,
        host_name: String,
        spake: Vec<u8>,
        #[serde(default)]
        capabilities: Vec<String>,
    },
    Refused {
        protocol: u32,
        min_protocol: u32,
        max_protocol: u32,
        refusal: PairRefusal,
    },
}

/// Whether a host is free, sent to a paired client watching it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Presence {
    /// First, so a client on another version can still read it whatever follows.
    pub protocol: u32,
    pub host_name: String,
    pub streaming: Streaming,
    pub os: Os,
    /// What kind of computer the host is, None when it could not tell.
    pub machine: Option<Machine>,
    /// The displays a session can show, in the host's order.
    pub displays: Vec<Display>,
    /// Whether the host can make a display for a session: [`Target::Virtual`].
    pub makes_displays: bool,
}

/// The most displays a host lists. More are left out, last in the host's order first.
pub const MAX_DISPLAYS: usize = 16;

/// Names one of the host's displays while it stays connected. On the Mac it is the display's
/// `CGDirectDisplayID`, which macOS keeps for the same monitor across restarts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DisplayId(pub u32);

/// One of the host's displays. Hosts list them left to right, then top to bottom, and clients
/// number them from 1 in that order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Display {
    pub id: DisplayId,
    pub name: String,
    /// Where the display sits in the host's arrangement, in the host's desktop units: points
    /// on the Mac, pixels on Windows.
    pub bounds: DisplayBounds,
    /// Its picture in pixels, twice its points on a Retina display.
    pub pixels: (u32, u32),
    pub refresh_hz: u32,
    /// The display with the menu bar or the taskbar, which a session shows unless asked
    /// otherwise.
    pub main: bool,
    /// Made for the session running now, and gone when it ends, so a new session cannot open on
    /// it.
    pub for_session: bool,
    /// Made for the client this list goes to, in this session or a kept one from before, so it
    /// may remove it. Only set in a session.
    pub yours: bool,
}

/// What a session shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Target {
    /// One of the displays the host lists.
    Display(DisplayId),
    /// A display the host makes for this session alone and removes when the session ends, so
    /// the client gets a desktop of its own shape. Only from a host that `makes_displays`. A
    /// display the session already made in this shape is shown again rather than made twice.
    Virtual(VirtualMode),
}

/// The shape of a display made for a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VirtualMode {
    /// The desktop's size in the host's units: points on the Mac.
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    /// Two pixels per point, as on a Retina display, so text stays sharp.
    pub hidpi: bool,
}

/// The most made displays a host holds at once, kept ones included, and so the most one session
/// asks for.
pub const MAX_MADE_DISPLAYS: usize = 8;

/// The fewest and most pixels a made display may have in each direction, and its refresh rates.
pub const VIRTUAL_PIXELS_MIN: (u32, u32) = (640, 480);
pub const VIRTUAL_PIXELS_MAX: (u32, u32) = (7680, 4320);
pub const VIRTUAL_REFRESH_HZ: std::ops::RangeInclusive<u32> = 24..=240;

impl VirtualMode {
    pub fn pixels(&self) -> (u32, u32) {
        let scale = if self.hidpi { 2 } else { 1 };
        (
            self.width.saturating_mul(scale),
            self.height.saturating_mul(scale),
        )
    }

    /// Whether a host makes a display of this shape, or why not, in lower case.
    pub fn check(&self) -> Result<(), String> {
        let (width, height) = self.pixels();
        let (min, max) = (VIRTUAL_PIXELS_MIN, VIRTUAL_PIXELS_MAX);
        if width < min.0 || height < min.1 || width > max.0 || height > max.1 {
            return Err(format!(
                "a made display has {}x{} to {}x{} pixels, not {width}x{height}",
                min.0, min.1, max.0, max.1
            ));
        }
        if !VIRTUAL_REFRESH_HZ.contains(&self.refresh_hz) {
            return Err(format!(
                "a made display refreshes {} to {} times a second, not {}",
                VIRTUAL_REFRESH_HZ.start(),
                VIRTUAL_REFRESH_HZ.end(),
                self.refresh_hz
            ));
        }
        Ok(())
    }
}

/// Reads `<width>x<height>@<hz>`, with `,hidpi` after for two pixels per point, as in
/// `1280x720@120,hidpi`.
impl std::str::FromStr for VirtualMode {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let wrong = || format!("{text:?} is not <width>x<height>@<hz>, with ,hidpi after or not");
        let (shape, hidpi) = match text.trim().strip_suffix(",hidpi") {
            Some(shape) => (shape, true),
            None => (text.trim(), false),
        };
        let (size, refresh_hz) = shape.split_once('@').ok_or_else(wrong)?;
        let (width, height) = size.split_once('x').ok_or_else(wrong)?;
        Ok(Self {
            width: width.parse().map_err(|_| wrong())?,
            height: height.parse().map_err(|_| wrong())?,
            refresh_hz: refresh_hz.parse().map_err(|_| wrong())?,
            hidpi,
        })
    }
}

impl std::fmt::Display for VirtualMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}x{}@{}", self.width, self.height, self.refresh_hz)?;
        if self.hidpi {
            f.write_str(",hidpi")?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayBounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Display {
    /// Puts `displays` in the order hosts list them: left to right, then top to bottom.
    pub fn arrange(displays: &mut Vec<Self>) {
        displays.sort_by_key(|display| (display.bounds.x, display.bounds.y, display.id.0));
        displays.truncate(MAX_DISPLAYS);
    }
}

/// The host's operating system, which decides what clients call it and how a keyboard made for
/// another one maps onto it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Os {
    MacOs,
    Windows,
}

/// The shape of a host's computer, for the icon beside its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Machine {
    /// MacBook, MacBook Air and MacBook Pro, or any notebook PC.
    Laptop,
    /// iMac, or an all-in-one PC: the screen is the computer.
    AllInOne,
    /// Mac mini and Mac Studio, or a mini PC.
    Compact,
    /// Mac Pro, or a desktop PC.
    Tower,
}

/// Who a host is streaming to, as the client watching it sees it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Streaming {
    Nobody,
    /// The watching client itself, known by its certificate rather than its name.
    You,
    /// Another client, by the name it paired with.
    Other(String),
}

/// Names one of a session's video streams, from 0 to [`MAX_STREAMS`] less one. The hello opens
/// stream 0, which lasts as long as the session; the client opens and closes the others.
pub type Slot = u8;

/// The most video streams a session has at once.
pub const MAX_STREAMS: usize = 4;

/// The highest frame rate a client may ask for. A host caps what it streams at its own.
pub const MAX_FPS: u32 = 240;

/// The most bits per second a session's streams take together. A stream opened past it takes
/// what the others leave.
pub const MAX_SESSION_BITRATE: u32 = 400_000_000;

/// The fewest bits per second worth opening a stream for.
pub const MIN_STREAM_BITRATE: u32 = 8_000_000;

/// What one stream may be, from the client window that shows it and the video mode chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fit {
    /// The largest picture worth sending: the window's monitor in pixels, or less when the mode
    /// spends fewer pixels to keep a higher frame rate.
    pub max_width: u32,
    pub max_height: u32,
    /// The monitor's refresh rate: the highest frame rate the stream asks for. A Windows host
    /// lets pictures go up to 18% more often rather than hold back ones from a slightly faster
    /// screen.
    pub max_fps: u32,
    /// The most bytes one encoded frame of a `max_width` by `max_height` stream may take for the
    /// client's decoder to accept it, or None when it has no such limit. A smaller stream gets a
    /// share in proportion to its pixels.
    pub max_frame_bytes: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ClientHello {
    pub protocol: u32,
    /// The formats the client can decode in hardware and show, most preferred first.
    pub formats: Vec<VideoFormat>,
    /// Stream 0's.
    pub fit: Fit,
    pub audio: ClientAudio,
    /// What the client lets this session share.
    pub sharing: Sharing,
    /// What stream 0 shows, or None for the first display made from `make`, else the host's
    /// main one.
    pub show: Option<Target>,
    /// Displays for the host to make as the session starts, at most [`MAX_MADE_DISPLAYS`]. A
    /// host that cannot make displays makes none, and the session goes on without them.
    pub make: Vec<VirtualMode>,
    /// The most bits per second each stream may take, below what the host would choose.
    pub max_bitrate: Option<u32>,
    /// What the host does around this session at the client's request.
    pub requests: SessionRequests,
}

/// What a client asks the host to do around its session, beyond the stream itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRequests {
    /// Lock the host's screen when the session ends, unless another session took it over.
    pub lock_when_ended: bool,
    /// End the session after this many seconds without input from the client.
    pub idle_timeout_secs: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamInfo {
    pub format: VideoFormat,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// The display the stream shows.
    pub display: DisplayId,
    /// The average bits per second the encoder aims for.
    pub bitrate: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum HostHello {
    Accepted {
        protocol: u32,
        host_name: String,
        os: Os,
        /// Stream 0.
        stream: StreamInfo,
        audio: HostAudio,
        /// What the host lets this session share; the session shares what both allow.
        sharing: Sharing,
        /// The displays the client can switch between, in the host's order.
        displays: Vec<Display>,
        /// Whether the client may ask for [`Target::Virtual`].
        makes_displays: bool,
        /// The displays made for the hello's `make` so far, in its order: None for each the host
        /// could not make. The rest follow as [`HostMessage::Made`], only to a client with
        /// [`crate::CAPABILITY_MADE_LATER`].
        made: Vec<Option<DisplayId>>,
    },
    Refused {
        protocol: u32,
        reason: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ClientMessage {
    /// `pointer_seq` is the last pointer move the client sent as a datagram before this event.
    /// Datagrams and the control stream are not ordered with each other, so the host drops a move
    /// that arrives after this event but was sent before it, which would otherwise drag.
    /// A positioned event lands on the display `slot` shows; other events ignore it.
    Input {
        slot: Slot,
        event: InputEvent,
        pointer_seq: u32,
    },
    /// The slot's decoder lost its place; its next frame should be a keyframe.
    RequestKeyframe { slot: Slot },
    /// Asks for the host's clock, so the client can relate the times in frame headers to its
    /// own. `client_us` comes back unchanged in the `Pong`.
    Ping { client_us: u64 },
    /// Turns the host's sound on or off for the rest of the session, as the client's mute does.
    /// It starts on when the host accepted sound.
    Sound { on: bool },
    /// What the client lets the session share from now on.
    Sharing(Sharing),
    /// Moves a stream to another of the host's displays, or one made for the session. The host
    /// answers with `StreamChanged`, or with `ShowRefused` and the stream as it was.
    Show { slot: Slot, target: Target },
    /// Opens another stream, showing `target` or, with None, the host's main display. The host
    /// answers with `Opened`, or with `Closed` and why.
    Open {
        slot: Slot,
        target: Option<Target>,
        fit: Fit,
    },
    /// Closes a stream other than 0, which lasts as long as the session.
    Close { slot: Slot },
    /// The formats and fit the client wants for a stream from now on, as in its hello: the
    /// person switched video mode. The host restarts the stream in the first of the formats it
    /// can encode, sized to the fit, and answers with `StreamChanged`, or with `VideoRefused` and
    /// the stream as it was. A stream already in that format at that fit is left alone.
    Video {
        slot: Slot,
        formats: Vec<VideoFormat>,
        fit: Fit,
    },
    /// Removes a display the host made for this client, kept or not. Stream 0 showing it moves
    /// to the main display, and another stream showing it closes. The host answers a display it
    /// did not make for this client with `RemoveRefused`; a removal shows in `Displays`.
    Remove(DisplayId),
    /// Stops a stream's capture and encoding while nobody can see its window, or starts them
    /// again with a keyframe of what the display shows then. A stream opens running, and what
    /// else is asked of it while paused still applies. Only for a host with
    /// [`crate::CAPABILITY_PAUSE`].
    Pause { slot: Slot, paused: bool },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum HostMessage {
    /// The host restarted a stream in another format or size, or on another display. Video and
    /// control travel apart, so frames of the new stream can arrive before this message; each
    /// starts with a keyframe whose parameter sets describe it.
    StreamChanged { slot: Slot, info: StreamInfo },
    /// The display stream 0 showed went away, so the host moved it to its main display: as
    /// `StreamChanged`, and saying which display went, by name.
    StreamMoved {
        slot: Slot,
        info: StreamInfo,
        gone: String,
    },
    /// The host's displays changed: one was connected, removed or rearranged.
    Displays(Vec<Display>),
    /// The host could not show `target` in a stream, for a lower-case reason; the stream carries
    /// on.
    ShowRefused {
        slot: Slot,
        target: Target,
        reason: String,
    },
    /// A stream the client opened started: its slot's `opening`th `Open`, counting every one
    /// the client sent for that slot from 1, as both sides do. Its frames may arrive before this
    /// message.
    Opened {
        slot: Slot,
        opening: u32,
        info: StreamInfo,
    },
    /// A stream other than 0, its slot's `opening`th, ended or could not open, for a lower-case
    /// reason. The client's `Close` gets no answer.
    Closed {
        slot: Slot,
        opening: u32,
        reason: String,
    },
    /// The host could not stream the video the client asked for a stream, for a lower-case
    /// reason; the stream carries on.
    VideoRefused { slot: Slot, reason: String },
    /// The host did not remove `display`, for a lower-case reason.
    RemoveRefused { display: DisplayId, reason: String },
    /// The host's pointer changed shape, or None when it is hidden. The host leaves the pointer
    /// out of the video and the client draws it as its own, so it moves without waiting for a
    /// frame.
    Cursor(Option<CursorImage>),
    /// Answers a `Ping` with the host's session clock when it was read.
    Pong { client_us: u64, host_us: u64 },
    /// What the host lets the session share from now on.
    Sharing(Sharing),
    /// The next display of the hello's `make`, after those the host accepted the session with and
    /// those sent since, or None when it could not be made. `Displays` can list one before this
    /// says it is ready. Only for a client with [`crate::CAPABILITY_MADE_LATER`].
    Made(Option<DisplayId>),
}

/// Pointer images larger than this, in either direction, are refused.
pub const MAX_CURSOR_SIDE: u16 = 256;

/// A pointer image at stream 0's scale: one pixel here covers one pixel of its video.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CursorImage {
    pub width: u16,
    pub height: u16,
    /// The point that sits at the pointer's position, from the top left.
    pub hot_x: u16,
    pub hot_y: u16,
    /// Rows from the top, four bytes per pixel: red, green, blue and straight (not
    /// premultiplied) alpha.
    pub rgba: Vec<u8>,
}

impl CursorImage {
    /// Whether the fields agree with each other, so a client can build a cursor from it.
    pub fn is_valid(&self) -> bool {
        (1..=MAX_CURSOR_SIDE).contains(&self.width)
            && (1..=MAX_CURSOR_SIDE).contains(&self.height)
            && self.hot_x < self.width
            && self.hot_y < self.height
            && self.rgba.len() == usize::from(self.width) * usize::from(self.height) * 4
    }
}

/// What travels as unreliable datagrams: pointer motion, where a lost move is superseded by the
/// next one, and audio, where a lost packet is concealed rather than waited for.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Datagram<T = Vec<u8>> {
    /// `seq` increases with every move so the host can drop one that arrives after a newer one,
    /// whichever stream either was over. The position is over the display `slot` shows.
    PointerMove {
        seq: u32,
        slot: Slot,
        x: u16,
        y: u16,
    },
    /// The host's sound to the client, or the client's microphone to the host.
    Audio(AudioPacket<T>),
}

/// Legacy v19 pairing start (positional postcard). Protocol 20+ peers use
/// [`ExtensibleOpening::Pair`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PairStart {
    pub protocol: u32,
    pub client_name: String,
    pub spake: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PairReply {
    Spake { host_name: String, spake: Vec<u8> },
    Refused(PairRefusal),
}

/// The client's key confirmation, sent first so a client guessing PINs learns nothing from the host.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PairConfirm {
    pub mac: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum PairResult {
    Confirmed { mac: [u8; 32] },
    Refused(PairRefusal),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PairRefusal {
    /// Nobody opened pairing on the host, or its window expired.
    NotPairing,
    WrongPin,
    /// Too many wrong PINs closed the pairing window.
    TooManyAttempts,
    VersionMismatch,
    /// The PIN was right but the host could not save the pairing.
    NotSaved,
}

impl PairRefusal {
    /// Lower-case reason, for use after a colon.
    pub fn reason(self) -> &'static str {
        match self {
            Self::NotPairing => "pairing is not open on the host",
            Self::WrongPin => "the PIN is wrong",
            Self::TooManyAttempts => "too many wrong PINs closed pairing on the host",
            Self::VersionMismatch => "the host and client speak different protocol versions",
            Self::NotSaved => "the host could not save the pairing",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    #[error("control message of {0} bytes exceeds the {MAX_CONTROL_MESSAGE} byte limit")]
    TooLarge(usize),
    #[error("malformed control message: {0}")]
    Malformed(#[from] postcard::Error),
    #[error("malformed extensible control message: {0}")]
    MalformedJson(#[from] serde_json::Error),
}

/// Encodes `message` with its length prefix, ready to write to a stream.
pub fn encode_frame<T: Serialize>(message: &T) -> Result<Vec<u8>, FrameError> {
    let body = postcard::to_stdvec(message)?;
    prefix_frame(&body)
}

/// Encodes `message` as JSON with a 4-byte little-endian length prefix.
pub fn encode_json_frame<T: Serialize>(message: &T) -> Result<Vec<u8>, FrameError> {
    let body = encode_json_body(message)?;
    prefix_frame(&body)
}

/// Encodes `message` as a size-checked JSON body.
pub fn encode_json_body<T: Serialize>(message: &T) -> Result<Vec<u8>, FrameError> {
    let body = serde_json::to_vec(message)?;
    if body.len() > MAX_CONTROL_MESSAGE {
        return Err(FrameError::TooLarge(body.len()));
    }
    Ok(body)
}

fn prefix_frame(body: &[u8]) -> Result<Vec<u8>, FrameError> {
    if body.len() > MAX_CONTROL_MESSAGE {
        return Err(FrameError::TooLarge(body.len()));
    }
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(body);
    Ok(frame)
}

/// Checks a length prefix read from a stream before its body is read.
pub fn frame_len(prefix: [u8; 4]) -> Result<usize, FrameError> {
    let len = u32::from_le_bytes(prefix) as usize;
    if len > MAX_CONTROL_MESSAGE {
        return Err(FrameError::TooLarge(len));
    }
    Ok(len)
}

pub fn decode_body<T: DeserializeOwned>(body: &[u8]) -> Result<T, FrameError> {
    Ok(postcard::from_bytes(body)?)
}

pub fn decode_json_body<T: DeserializeOwned>(body: &[u8]) -> Result<T, FrameError> {
    Ok(serde_json::from_slice(body)?)
}

pub fn encode_datagram(datagram: &Datagram) -> Vec<u8> {
    // Integers and bytes always serialize.
    postcard::to_stdvec(datagram).unwrap_or_default()
}

/// Borrows the encoder buffer while serializing the same datagram as an owned packet.
pub fn encode_audio(packet: AudioPacket<&[u8]>) -> Vec<u8> {
    postcard::to_stdvec(&Datagram::Audio(packet)).expect("integers and byte slices serialize")
}

pub fn decode_datagram(bytes: &[u8]) -> Result<Datagram, FrameError> {
    Ok(postcard::from_bytes(bytes)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::{InputEvent, MouseButton};

    #[test]
    fn cursor_images_must_add_up() {
        let image = CursorImage {
            width: 2,
            height: 1,
            hot_x: 1,
            hot_y: 0,
            rgba: vec![0; 8],
        };
        assert!(image.is_valid());
        let broken = [
            CursorImage {
                rgba: vec![0; 7],
                ..image.clone()
            },
            CursorImage {
                hot_x: 2,
                ..image.clone()
            },
            CursorImage {
                width: 0,
                rgba: vec![],
                ..image.clone()
            },
            CursorImage {
                width: MAX_CURSOR_SIDE + 1,
                rgba: vec![0; 257 * 4],
                ..image.clone()
            },
        ];
        for image in broken {
            assert!(!image.is_valid(), "{image:?}");
        }
    }

    #[test]
    fn made_display_shapes_read_back_as_written_and_keep_to_the_limits() {
        let mode: VirtualMode = "1280x720@120,hidpi".parse().unwrap();
        assert_eq!(mode.pixels(), (2560, 1440));
        assert_eq!(mode.to_string(), "1280x720@120,hidpi");
        assert_eq!(mode.check(), Ok(()));
        for wrong in ["1280x720", "1280@120", "ax720@60", "1280x720@60,retina"] {
            assert!(wrong.parse::<VirtualMode>().is_err(), "{wrong}");
        }
        let too_big: VirtualMode = "3841x2160@60,hidpi".parse().unwrap();
        assert!(too_big.check().is_err());
        let too_small: VirtualMode = "639x480@60".parse().unwrap();
        assert!(too_small.check().is_err());
        let too_slow: VirtualMode = "1920x1080@23".parse().unwrap();
        assert!(too_slow.check().is_err());
        assert_eq!(
            "7680x4320@240".parse::<VirtualMode>().unwrap().check(),
            Ok(())
        );
    }

    #[test]
    fn displays_are_listed_left_to_right_then_top_to_bottom() {
        let display = |id, x, y| Display {
            id: DisplayId(id),
            name: String::new(),
            bounds: DisplayBounds {
                x,
                y,
                width: 100,
                height: 100,
            },
            pixels: (100, 100),
            refresh_hz: 60,
            main: false,
            for_session: false,
            yours: false,
        };
        let mut displays = vec![display(1, 0, 0), display(2, -100, 0), display(3, 0, -100)];
        displays.extend((10..30).map(|id| display(id, 1000, 0)));
        Display::arrange(&mut displays);
        let ids: Vec<u32> = displays.iter().map(|display| display.id.0).collect();
        assert_eq!(ids[..4], [2, 3, 1, 10]);
        assert_eq!(displays.len(), MAX_DISPLAYS);
    }

    #[test]
    fn formats_parse_from_their_ids() {
        for format in VideoFormat::ALL {
            assert_eq!(format.id().parse::<VideoFormat>(), Ok(format));
        }
        assert!("hevc-422".parse::<VideoFormat>().is_err());
        assert_eq!(
            VideoFormat::names(&[VideoFormat::HevcMain, VideoFormat::H264]),
            "HEVC 4:2:0, H.264 4:2:0"
        );
        assert_eq!(VideoFormat::names(&[]), "no video format");
    }

    #[test]
    fn frames_round_trip() {
        let message = ClientMessage::Input {
            slot: 2,
            event: InputEvent::Button {
                button: MouseButton::Left,
                down: true,
                x: 100,
                y: 65_535,
            },
            pointer_seq: 7,
        };
        let frame = encode_frame(&message).unwrap();
        let len = frame_len(frame[..4].try_into().unwrap()).unwrap();
        assert_eq!(len, frame.len() - 4);
        let decoded: ClientMessage = decode_body(&frame[4..]).unwrap();
        assert_eq!(decoded, message);
    }

    #[test]
    fn oversized_length_is_refused_before_reading() {
        let prefix = ((MAX_CONTROL_MESSAGE + 1) as u32).to_le_bytes();
        assert!(matches!(frame_len(prefix), Err(FrameError::TooLarge(_))));
    }

    #[test]
    fn datagrams_round_trip() {
        let audio = Datagram::Audio(AudioPacket {
            seq: u32::MAX,
            captured_us: 1 << 40,
            data: vec![7; crate::audio::MAX_PACKET_BYTES],
        });
        let encoded = encode_datagram(&audio);
        if let Datagram::Audio(packet) = &audio {
            assert_eq!(
                encoded,
                encode_audio(AudioPacket {
                    seq: packet.seq,
                    captured_us: packet.captured_us,
                    data: &packet.data
                })
            );
        }
        assert!(
            encoded.len() <= crate::audio::MAX_PACKET_BYTES + 32,
            "the largest audio packet leaves its header {} bytes",
            encoded.len() - crate::audio::MAX_PACKET_BYTES
        );
        let pointer = Datagram::PointerMove {
            seq: 7,
            slot: 3,
            x: 1,
            y: 2,
        };
        for datagram in [pointer, audio] {
            assert_eq!(
                decode_datagram(&encode_datagram(&datagram)).unwrap(),
                datagram
            );
        }
    }

    #[test]
    fn protocol_negotiation_picks_highest_shared_version() {
        assert_eq!(crate::negotiate_protocol(19, 20, 19, 19), Some(19));
        assert_eq!(crate::negotiate_protocol(19, 20, 19, 20), Some(20));
        assert_eq!(crate::negotiate_protocol(19, 20, 20, 25), Some(20));
        assert_eq!(crate::negotiate_protocol(20, 25, 19, 20), Some(20));
        assert_eq!(crate::negotiate_protocol(19, 20, 18, 18), None);
        assert_eq!(crate::negotiate_protocol(19, 20, 21, 25), None);
        assert_eq!(crate::negotiate_protocol(21, 20, 19, 25), None);
    }

    #[test]
    fn extensible_json_handshakes_ignore_unknown_fields_and_default_missing_ones() {
        let future_presence = br#"{
            "kind": "presence",
            "min_protocol": 20,
            "max_protocol": 25,
            "future_flag": true,
            "nested_extension": { "a": 1, "b": "two" }
        }"#;
        let opening: ExtensibleOpening = decode_json_body(future_presence).unwrap();
        assert_eq!(
            opening,
            ExtensibleOpening::Presence(ExtensiblePresenceRequest {
                min_protocol: 20,
                max_protocol: 25,
                capabilities: Vec::new(),
            })
        );

        let future_pair = br#"{
            "kind": "pair",
            "min_protocol": 20,
            "max_protocol": 24,
            "client_name": "Studio PC",
            "spake": [1, 2, 3],
            "unknown_extra": 42
        }"#;
        let opening: ExtensibleOpening = decode_json_body(future_pair).unwrap();
        assert!(matches!(
            opening,
            ExtensibleOpening::Pair(ExtensiblePairStart {
                min_protocol: 20,
                max_protocol: 24,
                host_port: None,
                ..
            })
        ));
    }
}
