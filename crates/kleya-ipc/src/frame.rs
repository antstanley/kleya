//! 4-byte big-endian length-prefixed UTF-8 JSON framing (`FRAME_MAX = 65_536`)
//! and ergonomic typed `BusClient`.

use crate::{
    protocol::{BusHello, BusRequest, BusResponse},
    socket::connect_verified,
};
use kleya_core::{limits::IPC_FRAME_BYTES_MAX, Error, Result};
use serde::{de::DeserializeOwned, Serialize};
use std::{io, path::Path};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::UnixStream,
};

/// Maximum encoded control frame size in bytes (`65_536`).
pub const FRAME_MAX: usize = IPC_FRAME_BYTES_MAX;

/// Size of the length that precedes each frame, in bytes.
const PREFIX_BYTES: usize = 4;

const _: () = assert!(FRAME_MAX == 65_536);
const _: () = assert!(FRAME_MAX < 1 << 24);

fn protocol_err(msg: &str) -> Error {
    Error::Io(io::Error::new(io::ErrorKind::InvalidData, msg))
}

/// Write a 4-byte big-endian length-prefixed UTF-8 JSON frame bounded by [`FRAME_MAX`].
pub async fn write_frame<W, T>(writer: &mut W, msg: &T) -> Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = serde_json::to_vec(msg).map_err(|_| protocol_err("cannot encode IPC frame"))?;
    if payload.is_empty() || payload.len() > FRAME_MAX {
        return Err(protocol_err("IPC frame exceeds FRAME_MAX or is empty"));
    }
    let len =
        u32::try_from(payload.len()).map_err(|_| protocol_err("IPC frame length overflow"))?;
    let mut framed = Vec::with_capacity(PREFIX_BYTES + payload.len());
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(&payload);
    assert_eq!(framed.len(), PREFIX_BYTES + payload.len());
    writer.write_all(&framed).await?;
    writer.flush().await?;
    Ok(())
}

/// Read a 4-byte big-endian length-prefixed UTF-8 JSON frame bounded by [`FRAME_MAX`].
///
/// A read that is dropped before it ends loses the bytes that it has taken, and the stream is
/// out of step afterwards. Use a [`FrameReader`] if the stream is read again after that.
pub async fn read_frame<R, T>(reader: &mut R) -> Result<T>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    FrameReader::default().read(reader).await
}

/// Read a length-prefixed JSON frame when the first length byte has already been read.
///
/// `kleya/core/1` reads the first byte of the controller's opening under a shorter limit than
/// the rest of the frame. That byte is always `0x00`, because a frame holds at most
/// [`FRAME_MAX`] bytes, so any other opening is refused before more is read.
pub async fn read_frame_after<R, T>(first: u8, reader: &mut R) -> Result<T>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let mut frames = FrameReader {
        received: vec![first],
    };
    frames.read(reader).await
}

/// Reads the frames of one stream, and keeps what it has of a frame if a read is dropped.
///
/// The next [`FrameReader::read`] goes on from there. That makes it safe to read in a `select!`
/// that is repeated, and to read the stream again after a time limit.
#[derive(Debug, Default)]
pub struct FrameReader {
    /// Length prefix and payload of the frame that has not arrived whole. Never more than that.
    received: Vec<u8>,
}

impl FrameReader {
    /// Read the next frame, bounded by [`FRAME_MAX`]. Takes no byte that follows it.
    ///
    /// After an invalid length every later read fails too.
    pub async fn read<R, T>(&mut self, reader: &mut R) -> Result<T>
    where
        R: AsyncRead + Unpin,
        T: DeserializeOwned,
    {
        loop {
            let missing = self.missing()?;
            if missing == 0 {
                break;
            }
            self.received.reserve(missing);
            let mut rest = (&mut *reader).take(missing as u64);
            // A dropped `read_buf` has taken nothing. What it has taken is in `received`.
            if rest.read_buf(&mut self.received).await? == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "early eof").into());
            }
        }
        let frame = std::mem::take(&mut self.received);
        assert!(frame.len() > PREFIX_BYTES && frame.len() <= PREFIX_BYTES + FRAME_MAX);
        let text = std::str::from_utf8(&frame[PREFIX_BYTES..])
            .map_err(|_| protocol_err("IPC frame is not UTF-8"))?;
        serde_json::from_str(text).map_err(|_| protocol_err("invalid IPC JSON payload"))
    }

    /// Bytes to wait for: the rest of the prefix, then the rest of the payload.
    fn missing(&self) -> Result<usize> {
        let invalid = || protocol_err("invalid IPC frame length");
        if self.received.first().is_some_and(|first| *first != 0) {
            return Err(invalid());
        }
        let Some(prefix) = self.received.first_chunk::<PREFIX_BYTES>() else {
            return Ok(PREFIX_BYTES - self.received.len());
        };
        let len = u32::from_be_bytes(*prefix) as usize;
        if len == 0 || len > FRAME_MAX {
            return Err(invalid());
        }
        assert!(self.received.len() <= PREFIX_BYTES + len);
        Ok(PREFIX_BYTES + len - self.received.len())
    }
}

/// Connected and greeted client on `kleyad.sock`.
pub struct BusClient {
    stream: UnixStream,
}

impl BusClient {
    /// Connect to `socket_path`, verify peer UID, and send [`BusHello`].
    pub async fn connect(socket_path: &Path, hello: &BusHello) -> Result<Self> {
        hello.validate()?;
        let mut stream = connect_verified(socket_path).await?;
        write_frame(&mut stream, hello).await?;
        Ok(Self { stream })
    }

    /// Wrap an already-connected `UnixStream` (for tests or pre-connected sockets).
    #[must_use]
    pub fn from_stream(stream: UnixStream) -> Self {
        Self { stream }
    }

    /// Send a [`BusRequest`] frame.
    pub async fn send(&mut self, req: &BusRequest) -> Result<()> {
        write_frame(&mut self.stream, req).await
    }

    /// Receive the next [`BusResponse`] frame.
    pub async fn recv(&mut self) -> Result<BusResponse> {
        read_frame(&mut self.stream).await
    }

    /// Send one [`BusRequest`] and read one [`BusResponse`].
    pub async fn request(&mut self, req: &BusRequest) -> Result<BusResponse> {
        self.send(req).await?;
        self.recv().await
    }

    /// Split into owned read/write halves for concurrent send and notification loops.
    #[must_use]
    pub fn into_split(
        self,
    ) -> (
        tokio::net::unix::OwnedReadHalf,
        tokio::net::unix::OwnedWriteHalf,
    ) {
        self.stream.into_split()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{BusClientKind, BusErrorCode};
    use kleya_core::IpcVersion;
    use std::time::Duration;
    use tokio::time::timeout;

    #[tokio::test]
    async fn frame_roundtrip_and_bounds() -> Result<()> {
        let hello = BusHello {
            ipc_version: IpcVersion::V1,
            client_kind: BusClientKind::Cli,
            revision: "deadbeef1234".into(),
        };
        let mut buf = Vec::new();
        write_frame(&mut buf, &hello).await?;
        let decoded: BusHello = read_frame(&mut &buf[..]).await?;
        assert_eq!(decoded, hello);

        // Zero-length rejected
        assert!(read_frame::<_, BusHello>(&mut &0u32.to_be_bytes()[..])
            .await
            .is_err());

        // Over FRAME_MAX rejected on read
        let too_big = u32::try_from(FRAME_MAX + 1).unwrap().to_be_bytes();
        assert!(read_frame::<_, BusHello>(&mut &too_big[..]).await.is_err());

        // Over FRAME_MAX rejected on write
        let huge = BusResponse::Error {
            code: BusErrorCode::Invalid,
            reason: "x".repeat(FRAME_MAX),
        };
        assert!(write_frame(&mut Vec::new(), &huge).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn read_frame_after_preserves_first_byte() -> Result<()> {
        let req = BusRequest::HostInfo;
        let mut buf = Vec::new();
        write_frame(&mut buf, &req).await?;
        let first = buf[0];
        assert_eq!(first, 0);
        let decoded: BusRequest = read_frame_after(first, &mut &buf[1..]).await?;
        assert_eq!(decoded, req);

        // No valid frame starts with another byte, whatever follows it.
        for bad in [0x01, 0xFF] {
            let refused = read_frame_after::<_, BusRequest>(bad, &mut &buf[1..]).await;
            assert!(refused.is_err());
        }
        Ok(())
    }

    /// Two frames, the second of which has the largest payload, and their encoding.
    async fn two_frames() -> Result<([BusResponse; 2], Vec<u8>)> {
        let error = |length| BusResponse::Error {
            code: BusErrorCode::Invalid,
            reason: "x".repeat(length),
        };
        let mut empty = Vec::new();
        write_frame(&mut empty, &error(0)).await?;
        let largest = FRAME_MAX - (empty.len() - PREFIX_BYTES);
        let frames = [error(3), error(largest)];
        let mut encoded = Vec::new();
        for frame in &frames {
            write_frame(&mut encoded, frame).await?;
        }
        Ok((frames, encoded))
    }

    #[tokio::test]
    async fn a_read_that_is_dropped_anywhere_goes_on_where_it_was() -> Result<()> {
        let (frames, encoded) = two_frames().await?;
        let second = encoded.len() - PREFIX_BYTES - FRAME_MAX;
        let cuts = (0..=second + 8).chain([encoded.len() - 1]);
        for cut in cuts {
            let (mut near, mut far) = tokio::io::duplex(2 * encoded.len());
            let mut reader = FrameReader::default();
            let mut read: Vec<BusResponse> = Vec::new();
            far.write_all(&encoded[..cut]).await?;
            // Each round drops a read that has taken all there is.
            while let Ok(frame) = timeout(Duration::ZERO, reader.read(&mut near)).await {
                read.push(frame?);
            }
            assert_eq!(read.len(), usize::from(cut >= second), "{cut}");
            far.write_all(&encoded[cut..]).await?;
            while read.len() < frames.len() {
                read.push(reader.read(&mut near).await?);
            }
            assert_eq!(read, frames, "{cut}");
            assert_eq!(reader.received, Vec::<u8>::new());
        }
        Ok(())
    }

    fn failed_with(read: Result<BusResponse>) -> io::ErrorKind {
        match read {
            Err(Error::Io(e)) => e.kind(),
            other => panic!("expected an I/O error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_reader_does_not_get_over_an_invalid_length_or_the_end() -> Result<()> {
        let (_, encoded) = two_frames().await?;
        let too_long = u32::try_from(FRAME_MAX + 1).unwrap().to_be_bytes();
        for prefix in [[0; 4], [1, 0, 0, 1], too_long] {
            let stream = [&prefix, &encoded[..]].concat();
            let (mut rest, mut reader) = (&stream[..], FrameReader::default());
            for _ in 0..2 {
                let refused = reader.read::<_, BusResponse>(&mut rest).await;
                assert_eq!(
                    failed_with(refused),
                    io::ErrorKind::InvalidData,
                    "{prefix:?}"
                );
            }
            assert_eq!(rest, encoded);
        }
        for cut in [0, 1, PREFIX_BYTES, PREFIX_BYTES + 1] {
            let ended = read_frame::<_, BusResponse>(&mut &encoded[..cut]).await;
            assert_eq!(failed_with(ended), io::ErrorKind::UnexpectedEof, "{cut}");
        }
        Ok(())
    }
}
