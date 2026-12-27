use deskstream_proto::CloseCode;
use deskstream_proto::control::{FrameError, PairRefusal};

#[derive(Debug, thiserror::Error)]
pub enum NetError {
    #[error("could not resolve {address}: {reason}")]
    Resolve { address: String, reason: String },
    #[error("could not open a UDP socket: {0}")]
    Socket(#[from] std::io::Error),
    #[error("TLS setup failed: {0}")]
    Tls(#[from] rustls::Error),
    #[error("could not connect: {0}")]
    Connect(#[from] quinn::ConnectError),
    #[error("connection lost: {0}")]
    Connection(#[from] quinn::ConnectionError),
    /// The peer closed the connection on purpose and said why.
    #[error("{}", .0.reason())]
    Closed(CloseCode),
    #[error("could not send: {0}")]
    Write(#[from] quinn::WriteError),
    #[error("could not receive: {0}")]
    Read(#[from] quinn::ReadError),
    #[error("could not receive a video frame: {0}")]
    ReadToEnd(#[from] quinn::ReadToEndError),
    #[error(transparent)]
    Frame(#[from] FrameError),
    #[error("pairing failed: {}", .0.reason())]
    PairingRefused(PairRefusal),
    #[error("pairing failed: the host did not prove it knows the PIN")]
    HostNotAuthenticated,
    /// A presence watch found the host on another protocol version; None when the host is too
    /// old to say which.
    #[error("{}", version_mismatch(*.host))]
    VersionMismatch { host: Option<u32> },
    #[error("the host refused the session: {0}")]
    SessionRefused(String),
    #[error("protocol error: {0}")]
    Protocol(&'static str),
    #[error(transparent)]
    Store(#[from] crate::store::StoreError),
}

impl NetError {
    /// Whether nothing answered: the host is off, asleep, or out of reach.
    pub fn is_unanswered(&self) -> bool {
        matches!(self, Self::Connection(quinn::ConnectionError::TimedOut))
    }

    /// Whether the device itself answered, if only to refuse, so looking for it at another address
    /// is no use.
    pub fn is_from_device(&self) -> bool {
        matches!(self, Self::Closed(_) | Self::VersionMismatch { .. })
    }

    /// Turns a connection loss caused by the peer's close code into [`NetError::Closed`]. A peer
    /// on another ALPN refuses the TLS handshake, which reads as another protocol version.
    pub(crate) fn from_connection(error: quinn::ConnectionError) -> Self {
        let no_alpn = quinn::TransportErrorCode::crypto(
            rustls::AlertDescription::NoApplicationProtocol.into(),
        );
        if let quinn::ConnectionError::ConnectionClosed(close) = &error
            && close.error_code == no_alpn
        {
            return Self::Closed(CloseCode::VersionMismatch);
        }
        if let quinn::ConnectionError::ApplicationClosed(close) = &error
            && let Some(code) = u32::try_from(close.error_code.into_inner())
                .ok()
                .and_then(CloseCode::from_u32)
        {
            return Self::Closed(code);
        }
        Self::Connection(error)
    }
}

fn version_mismatch(host: Option<u32>) -> String {
    let client = deskstream_proto::PROTOCOL_VERSION;
    match host {
        Some(host) => format!("the host speaks protocol {host} and this client {client}"),
        None => format!("the host speaks a protocol older than this client's {client}"),
    }
}

pub type Result<T, E = NetError> = std::result::Result<T, E>;
