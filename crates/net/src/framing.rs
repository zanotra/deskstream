//! Length-prefixed control messages on QUIC streams.

use bytes::Bytes;
use deskstream_proto::control::{decode_body, encode_frame, encode_json_frame, frame_len};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::error::{NetError, Result};

/// How many ordered QUIC chunks each batched read drains under a single connection lock.
pub(crate) const READ_BATCH_CHUNKS: usize = 32;

/// Reads the rest of `stream` in order, draining up to [`READ_BATCH_CHUNKS`] chunks per
/// connection lock instead of locking once per packet and zero-filling at EOF as
/// `quinn::RecvStream::read_to_end` does.
pub(crate) async fn read_to_end_batched(
    stream: &mut quinn::RecvStream,
    size_limit: usize,
    initial_capacity: usize,
) -> std::result::Result<Vec<u8>, quinn::ReadToEndError> {
    let mut bufs = [const { Bytes::new() }; READ_BATCH_CHUNKS];
    // Wait for payload before reserving memory for a possibly stalled stream.
    let mut out = Vec::new();
    while let Some(count) = stream
        .read_chunks(&mut bufs)
        .await
        .map_err(quinn::ReadToEndError::Read)?
    {
        let added = bufs[..count]
            .iter()
            .try_fold(0usize, |total, chunk| total.checked_add(chunk.len()))
            .ok_or(quinn::ReadToEndError::TooLong)?;
        if out
            .len()
            .checked_add(added)
            .is_none_or(|total| total > size_limit)
        {
            return Err(quinn::ReadToEndError::TooLong);
        }
        if out.is_empty() {
            out.reserve(added.max(initial_capacity.min(size_limit)));
        } else {
            out.reserve(added);
        }
        for chunk in &mut bufs[..count] {
            out.extend_from_slice(chunk);
            *chunk = Bytes::new();
        }
    }
    Ok(out)
}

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

/// The most bytes a message read with [`recv_brief`] may take. Longer than any of them encodes to.
const BRIEF: usize = 64;

/// Like [`recv`], for a message of a few numbers on a stream the peer may open many of, so that it
/// cannot make this side hold a whole message's worth for each.
pub(crate) async fn recv_brief<T: DeserializeOwned>(
    stream: &mut quinn::RecvStream,
) -> Result<Option<T>> {
    match recv_body_within(stream, BRIEF).await? {
        Some(body) => Ok(Some(decode_body(&body)?)),
        None => Ok(None),
    }
}

/// Reads the next message undecoded, for one whose shape depends on what it says first.
pub(crate) async fn recv_body(stream: &mut quinn::RecvStream) -> Result<Option<Vec<u8>>> {
    recv_body_within(stream, usize::MAX).await
}

async fn recv_body_within(stream: &mut quinn::RecvStream, most: usize) -> Result<Option<Vec<u8>>> {
    let mut prefix = [0u8; 4];
    match stream.read_exact(&mut prefix).await {
        Ok(()) => {}
        Err(quinn::ReadExactError::FinishedEarly(0)) => return Ok(None),
        Err(quinn::ReadExactError::FinishedEarly(_)) => {
            return Err(NetError::Protocol("stream ended inside a message length"));
        }
        Err(quinn::ReadExactError::ReadError(error)) => return Err(read_error(error)),
    }
    let len = frame_len(prefix)?;
    if len > most {
        return Err(NetError::Protocol(
            "a message is longer than its kind can be",
        ));
    }
    let mut body = vec![0u8; len];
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

fn read_error(error: quinn::ReadError) -> NetError {
    match error {
        quinn::ReadError::ConnectionLost(lost) => NetError::from_connection(lost),
        other => NetError::Read(other),
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use super::*;
    use crate::identity::Identity;
    use crate::transport;

    async fn loopback_pair() -> (quinn::Connection, quinn::Connection) {
        let host_id = Identity::generate().unwrap();
        let client_id = Identity::generate().unwrap();
        let endpoint =
            transport::host_endpoint(&host_id, SocketAddr::from(([127, 0, 0, 1], 0))).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let accept = tokio::spawn(async move {
            let incoming = endpoint.accept().await.unwrap();
            incoming.await.unwrap()
        });
        let client = transport::connect(&client_id, &addr.to_string(), Some(host_id.fingerprint()))
            .await
            .unwrap();
        let host = accept.await.unwrap();
        (host, client)
    }

    #[tokio::test]
    async fn read_to_end_batched_handles_empty_exact_limit_multi_batch_and_too_long() {
        let (host, client) = loopback_pair().await;

        // Empty stream.
        let mut send = host.open_uni().await.unwrap();
        send.finish().unwrap();
        let mut recv = client.accept_uni().await.unwrap();
        assert_eq!(read_to_end_batched(&mut recv, 16, 0).await.unwrap(), b"");

        // Multi-batch payload exceeding 32 packets, at exact size_limit.
        let payload: Vec<u8> = (0..(256 << 10)).map(|i| (i * 31) as u8).collect();
        let expected = payload.clone();
        let writer = tokio::spawn(async move {
            let mut send = host.open_uni().await.unwrap();
            send.write_all(&payload).await.unwrap();
            send.finish().unwrap();
            host
        });
        let mut recv = client.accept_uni().await.unwrap();
        let got = read_to_end_batched(&mut recv, expected.len(), 64 << 10)
            .await
            .unwrap();
        assert_eq!(got, expected);
        let host = writer.await.unwrap();

        // One byte over size_limit returns TooLong without reading past the limit.
        let over = vec![0xAB; 4096];
        let writer = tokio::spawn(async move {
            let mut send = host.open_uni().await.unwrap();
            let _ = send.write_all(&over).await;
            let _ = send.finish();
        });
        let mut recv = client.accept_uni().await.unwrap();
        let err = read_to_end_batched(&mut recv, 4095, 0).await.unwrap_err();
        assert!(matches!(err, quinn::ReadToEndError::TooLong));
        drop(recv);
        writer.await.unwrap();
    }
}
