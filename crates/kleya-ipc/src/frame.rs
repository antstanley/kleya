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
    let mut framed = Vec::with_capacity(4 + payload.len());
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(&payload);
    assert_eq!(framed.len(), 4 + payload.len());
    writer.write_all(&framed).await?;
    writer.flush().await?;
    Ok(())
}

/// Read a 4-byte big-endian length-prefixed UTF-8 JSON frame bounded by [`FRAME_MAX`].
pub async fn read_frame<R, T>(reader: &mut R) -> Result<T>
where
    R: AsyncRead + Unpin,
    T: DeserializeOwned,
{
    let first = reader.read_u8().await?;
    read_frame_after(first, reader).await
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
    if first != 0 {
        return Err(protocol_err("invalid IPC frame length"));
    }
    let mut rest = [0u8; 3];
    reader.read_exact(&mut rest).await?;
    let len = u32::from_be_bytes([first, rest[0], rest[1], rest[2]]) as usize;
    if len == 0 || len > FRAME_MAX {
        return Err(protocol_err("invalid IPC frame length"));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).await?;
    let text = std::str::from_utf8(&buf).map_err(|_| protocol_err("IPC frame is not UTF-8"))?;
    assert_eq!(text.len(), len);
    serde_json::from_str(text).map_err(|_| protocol_err("invalid IPC JSON payload"))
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
}
