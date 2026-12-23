//! The DeskStream protocol over QUIC, independent of platform: identities and pairing, the host's
//! accept loop and session, and the client's session. The host and client apps plug capture,
//! encoding, decoding, input and the clipboard into it.

mod audio;
mod clock;
mod cursor;
mod error;
mod fit;
mod frames;
mod framing;
mod link;
mod making;
mod names;
mod opening;
mod pairing;
mod pin;
mod pipe;
mod rate;
mod renamed;
mod share;
mod streams;
mod switch;
mod tls;
mod tokens;

pub mod client;
pub mod host;
pub mod identity;
pub mod presence;
pub mod store;
pub mod transport;

pub use audio::{AudioSink, EncodedAudio, MicrophonePacket, MicrophoneSender, SoundPacket};
pub use clock::SessionClock;
pub use cursor::CursorSink;
pub use error::{NetError, Result};
pub use frames::{
    EncodedFrame, EncodedFrames, FrameSink, FrameTiming, Frames, StreamControl, VideoFrame,
};
pub use names::{MAX_NAME_CHARS, clean_name, file_name};
pub use pairing::{MAX_PIN_FAILURES, PAIRING_WINDOW, PairedPeer, pair};
pub use pin::{BadPin, Pin};
pub use share::{
    Clipboard, ClipboardChanges, Copied, FilesOutcome, LocalClipboard, Progress, ReceivedFiles,
    RemoteFiles, ShareStatus,
};
pub use tls::peer_fingerprint;
pub use tokens::Tokens;
