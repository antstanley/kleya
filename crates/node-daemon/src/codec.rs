//! Optional zstd level-1 streaming framing for `kleya/node/1` payload streams.
//!
//! Each compressed stream is one standard zstd frame with an 8 MiB maximum
//! decoder window (`WINDOW_LOG_MAX = 23`), so truncated frames and memory-bomb
//! window declarations fail closed.

use async_compression::{
    tokio::{bufread::ZstdDecoder, write::ZstdEncoder},
    zstd::DParameter,
    Level,
};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};

/// Compressed bytes buffered from the transport per read (`64 KiB`).
const BUFFER: usize = 64 * 1024;
/// Refuse frames declaring a window larger than `8 MiB` (`2^23`).
const WINDOW_LOG_MAX: u32 = 23;

const _: () = assert!(WINDOW_LOG_MAX == 23);

/// Wrap `stream` in a zstd level-1 encoder when `zstd` is true.
pub fn writer<'a, W: AsyncWrite + Unpin + Send + 'a>(
    stream: W,
    zstd: bool,
) -> Box<dyn AsyncWrite + Unpin + Send + 'a> {
    if zstd {
        Box::new(ZstdEncoder::with_quality(stream, Level::Fastest))
    } else {
        Box::new(stream)
    }
}

/// Wrap `stream` in a window-bounded zstd decoder when `zstd` is true.
pub fn reader<'a, R: AsyncRead + Unpin + Send + 'a>(
    stream: R,
    zstd: bool,
) -> Box<dyn AsyncRead + Unpin + Send + 'a> {
    if zstd {
        let limit = [DParameter::window_log_max(WINDOW_LOG_MAX)];
        let stream = BufReader::with_capacity(BUFFER, stream);
        Box::new(ZstdDecoder::with_params(stream, &limit))
    } else {
        Box::new(stream)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn binary_data_survives_flush_and_truncation_fails() -> std::io::Result<()> {
        let mut data: Vec<u8> = (0..=u8::MAX).cycle().take(70_000).collect();
        data.extend(std::iter::repeat_n(0, 100_000));

        for zstd in [false, true] {
            let (near, far) = tokio::io::duplex(4096);
            let payload = data.clone();
            let send = async move {
                let mut tx = writer(near, zstd);
                for chunk in payload.chunks(7919) {
                    tx.write_all(chunk).await?;
                }
                tx.shutdown().await
            };
            let recv = async {
                let mut out = Vec::new();
                reader(far, zstd).read_to_end(&mut out).await?;
                Ok::<_, std::io::Error>(out)
            };
            let ((), out) = tokio::try_join!(send, recv)?;
            assert_eq!(out, data);
        }

        // Truncated zstd frame must fail.
        let mut wire = Vec::new();
        let mut tx = writer(&mut wire, true);
        tx.write_all(b"line one\n").await?;
        tx.flush().await?;
        drop(tx);
        let mut out = Vec::new();
        assert!(reader(&wire[..], true).read_to_end(&mut out).await.is_err());
        Ok(())
    }
}
