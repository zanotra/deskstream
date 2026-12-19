//! Length-prefixed control messages on QUIC streams.

use deskstream_proto::CloseCode;
use deskstream_proto::control::{
    decode_body, decode_json_body, encode_frame, encode_json_frame, frame_len,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::{NetError, Result};

pub(crate) async fn send<T: Serialize>(stream: &mut quinn::SendStream, message: &T) -> Result<()> {
    stream.write_all(&encode_frame(message)?).await?;
    Ok(())
}

pub(crate) async fn send_json<T: Serialize>(
    stream: &mut quinn::SendStream,
    message: &T,
) -> Result<()> {
    stream.write_all(&encode_json_frame(message)?).await?;
    Ok(())
}

/// Reads the next message, or `None` when the peer finished the stream between messages.
pub(crate) async fn recv<T: DeserializeOwned>(stream: &mut quinn::RecvStream) -> Result<Option<T>> {
    match recv_body(stream).await? {
        Some(body) => Ok(Some(decode_body(&body)?)),
        None => Ok(None),
    }
}

/// Reads the next JSON-encoded message, or `None` when the peer finished the stream between
/// messages.
pub(crate) async fn recv_json<T: DeserializeOwned>(
    stream: &mut quinn::RecvStream,
) -> Result<Option<T>> {
    match recv_body(stream).await? {
        Some(body) => Ok(Some(decode_json_body(&body)?)),
        None => Ok(None),
    }
}

/// Reads the next message undecoded, for one whose shape depends on what it says first.
pub(crate) async fn recv_body(stream: &mut quinn::RecvStream) -> Result<Option<Vec<u8>>> {
    let mut prefix = [0u8; 4];
    match stream.read_exact(&mut prefix).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(quinn::ReadExactError::FinishedEarly(_)) => {
            return Err(NetError::Protocol("stream ended inside a message length"));
        }
        Err(quinn::ReadExactError::ReadError(error)) => return Err(read_error(error)),
    }
    let mut body = vec![0u8; frame_len(prefix)?];
    match stream.read_exact(&mut body).await {
        Ok(()) => Ok(Some(body)),
        Err(quinn::ReadExactError::FinishedEarly(_)) => {
            Err(NetError::Protocol("stream ended inside a message"))
        }
        Err(quinn::ReadExactError::ReadError(error)) => Err(read_error(error)),
    }
}

/// Like [`recv`], for a message the protocol requires.
pub(crate) async fn expect<T: DeserializeOwned>(
    stream: &mut quinn::RecvStream,
    what: &'static str,
) -> Result<T> {
    recv(stream).await?.ok_or(NetError::Protocol(what))
}

/// Like [`recv_json`], for a message the protocol requires.
pub(crate) async fn expect_json<T: DeserializeOwned>(
    stream: &mut quinn::RecvStream,
    what: &'static str,
) -> Result<T> {
    recv_json(stream).await?.ok_or(NetError::Protocol(what))
}

/// Whether an error reading the very first reply to [`ClientOpening::Extensible`] indicates a
/// legacy v19 (or older) host that rejected the unknown opening variant and should be retried
/// with the legacy v19 opening.
pub(crate) fn should_fallback_to_legacy(error: &NetError) -> bool {
    matches!(
        error,
        NetError::Closed(CloseCode::Normal | CloseCode::ProtocolError)
            | NetError::Read(quinn::ReadError::Reset(_))
            | NetError::Connection(_)
    )
}

fn read_error(error: quinn::ReadError) -> NetError {
    match error {
        quinn::ReadError::ConnectionLost(lost) => NetError::from_connection(lost),
        other => NetError::Read(other),
    }
}
