//! Optional zstd framing for one payload stream. A compressed stream is one
//! standard zstd frame, so any bytes pass through and the frame's end mark
//! tells a complete stream from one cut short. The sender flushes a block
//! whenever its source has nothing more ready, which keeps a line of output
//! or a typed line of input from waiting for the next.
use async_compression::{
    tokio::{bufread::ZstdDecoder, write::ZstdEncoder},
    Level,
};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};

/// Compressed bytes read from the transport at a time.
const BUFFER: usize = 64 * 1024;

/// The sending half. Shutting it down ends the frame and then the stream.
pub fn writer<'a, W: AsyncWrite + Unpin + 'a>(
    stream: W,
    zstd: bool,
) -> Box<dyn AsyncWrite + Unpin + 'a> {
    if zstd {
        Box::new(ZstdEncoder::with_quality(stream, Level::Fastest))
    } else {
        Box::new(stream)
    }
}

/// The receiving half. A stream cut short of its frame end is an error.
pub fn reader<'a, R: AsyncRead + Unpin + 'a>(
    stream: R,
    zstd: bool,
) -> Box<dyn AsyncRead + Unpin + 'a> {
    if zstd {
        Box::new(ZstdDecoder::new(BufReader::with_capacity(BUFFER, stream)))
    } else {
        Box::new(stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn sample() -> Vec<u8> {
        // Every byte value, runs a compressor shortens and bytes it cannot.
        let mut data: Vec<u8> = (0..=u8::MAX).cycle().take(70_000).collect();
        data.extend(std::iter::repeat_n(0, 200_000));
        let mut state = 0x9e37_79b9_u32;
        data.extend((0..150_000).map(|_| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            state.to_be_bytes()[0]
        }));
        data
    }

    #[tokio::test]
    async fn binary_data_survives_in_both_modes() -> std::io::Result<()> {
        for zstd in [false, true] {
            let data = sample();
            let (near, far) = tokio::io::duplex(4096);
            let send = async {
                let mut tx = writer(near, zstd);
                for part in data.chunks(7919) {
                    tx.write_all(part).await?;
                }
                tx.shutdown().await
            };
            let receive = async {
                let mut seen = Vec::new();
                reader(far, zstd).read_to_end(&mut seen).await?;
                Ok(seen)
            };
            let ((), seen) = tokio::try_join!(send, receive)?;
            assert!(seen == data);
        }
        Ok(())
    }

    #[tokio::test]
    async fn compressible_data_is_smaller_on_the_wire_and_empty_streams_end() -> std::io::Result<()>
    {
        let mut wire = Vec::new();
        let mut tx = writer(&mut wire, true);
        tx.write_all(&vec![b'a'; 100_000]).await?;
        tx.shutdown().await?;
        drop(tx);
        assert!(wire.len() < 1000);
        let mut seen = Vec::new();
        reader(&wire[..], true).read_to_end(&mut seen).await?;
        assert_eq!(seen.len(), 100_000);
        let mut empty = Vec::new();
        let mut tx = writer(&mut empty, true);
        tx.shutdown().await?;
        drop(tx);
        assert!(reader(&empty[..], true)
            .read_to_end(&mut seen)
            .await
            .is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn a_flush_delivers_what_was_written_before_the_stream_ends() -> std::io::Result<()> {
        let (near, far) = tokio::io::duplex(4096);
        let mut tx = writer(near, true);
        let mut rx = reader(far, true);
        for line in [&b"first\n"[..], b"second\n"] {
            tx.write_all(line).await?;
            tx.flush().await?;
            let mut seen = vec![0; line.len()];
            rx.read_exact(&mut seen).await?;
            assert_eq!(seen, line);
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_truncated_frame_is_an_error_not_a_short_stream() -> std::io::Result<()> {
        let mut wire = Vec::new();
        let mut tx = writer(&mut wire, true);
        tx.write_all(&sample()).await?;
        tx.shutdown().await?;
        drop(tx);
        wire.truncate(wire.len() / 2);
        let mut seen = Vec::new();
        assert!(reader(&wire[..], true)
            .read_to_end(&mut seen)
            .await
            .is_err());
        Ok(())
    }
}
