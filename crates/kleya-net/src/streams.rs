//! `kleyad-streams.sock` 1:1 QUIC-to-`UnixStream` claim-token stream bridge.
//!
//! Each QUIC stream receives a single-use 32-byte [`StreamClaimToken`] valid for
//! 10 seconds, rejected on expiry or replay, and bridged with 256 KiB copy buffers
//! in 100% safe Rust.

use crate::identity::random_32;
use iroh::endpoint::{RecvStream, SendStream};
use kleya_core::{
    limits::{STREAM_CLAIM_TTL_SECONDS, STREAM_COPY_BUF_BYTES},
    Result,
};
use kleya_ipc::{PrivateUnixListener, StreamClaimToken};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
};
use tokio_util::sync::CancellationToken;

const CLAIM_TTL: Duration = Duration::from_secs(STREAM_CLAIM_TTL_SECONDS);
const CLAIM_READ_TIMEOUT: Duration = Duration::from_secs(5);
const CLAIM_ACCEPTED: u8 = 0;
const CLAIM_REJECTED: u8 = 1;
/// Upper bound on concurrently unclaimed QUIC stream tokens to prevent memory exhaustion.
pub const PENDING_STREAM_CLAIMS_MAX: usize = 4096;

const _: () = assert!(STREAM_COPY_BUF_BYTES == 256 * 1024);
const _: () = assert!(PENDING_STREAM_CLAIMS_MAX >= 64);

/// A QUIC stream awaiting its single-use claim on `kleyad-streams.sock`.
pub enum BridgedStream {
    /// Bidirectional QUIC stream.
    Bi(SendStream, RecvStream),
    /// Outbound unidirectional QUIC stream (local writes -> remote reads).
    UniSend(SendStream),
    /// Inbound unidirectional QUIC stream (remote writes -> local reads).
    UniRecv(RecvStream),
}

struct PendingClaim {
    created_at: Instant,
    stream: BridgedStream,
}

/// Registry of unclaimed single-use QUIC stream tokens.
#[derive(Default)]
pub struct StreamBridge {
    pending: Mutex<HashMap<[u8; 32], PendingClaim>>,
}

impl StreamBridge {
    /// Construct a new empty stream bridge.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a QUIC stream and return its single-use 32-byte [`StreamClaimToken`].
    /// Expired unclaimed tokens are pruned automatically.
    pub fn register(&self, stream: BridgedStream) -> Result<StreamClaimToken> {
        let now = Instant::now();
        let token_bytes = random_32()?;
        let mut map = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        prune_expired(&mut map, now);
        if map.len() >= PENDING_STREAM_CLAIMS_MAX {
            return Err(crate::storage::failure(
                "pending stream claim table saturated",
            ));
        }
        map.insert(
            token_bytes,
            PendingClaim {
                created_at: now,
                stream,
            },
        );
        Ok(StreamClaimToken::from_bytes(&token_bytes))
    }

    /// Atomically consume a single-use claim token if present and within its 10-second TTL.
    #[must_use]
    pub fn take(&self, token: &[u8; 32]) -> Option<BridgedStream> {
        let now = Instant::now();
        let mut map = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        prune_expired(&mut map, now);
        map.remove(token).map(|p| p.stream)
    }

    /// Number of currently pending (unclaimed) streams.
    #[must_use]
    pub fn pending_count(&self) -> usize {
        let now = Instant::now();
        let mut map = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        prune_expired(&mut map, now);
        map.len()
    }
}

fn prune_expired(map: &mut HashMap<[u8; 32], PendingClaim>, now: Instant) {
    map.retain(|_, entry| now.saturating_duration_since(entry.created_at) < CLAIM_TTL);
}

/// Accept verified same-UID connections on `kleyad-streams.sock`, validate each 32-byte
/// single-use claim token, send a 1-byte ack (`0x00` ok / `0x01` rejected), and relay
/// data using 256 KiB copy buffers until EOF or cancellation.
pub async fn serve_streams(
    listener: Arc<PrivateUnixListener>,
    bridge: Arc<StreamBridge>,
    cancel: CancellationToken,
) -> Result<()> {
    loop {
        let stream = tokio::select! {
            () = cancel.cancelled() => return Ok(()),
            accepted = listener.accept() => accepted?,
        };
        let bridge = Arc::clone(&bridge);
        tokio::spawn(async move {
            let _ = handle_claim(stream, &bridge).await;
        });
    }
}

async fn handle_claim(mut unix: UnixStream, bridge: &StreamBridge) -> Result<()> {
    let mut token = [0u8; 32];
    let read = tokio::time::timeout(CLAIM_READ_TIMEOUT, unix.read_exact(&mut token)).await;
    if !matches!(read, Ok(Ok(_))) {
        return Ok(());
    }
    let Some(bridged) = bridge.take(&token) else {
        let _ = unix.write_u8(CLAIM_REJECTED).await;
        let _ = unix.shutdown().await;
        return Ok(());
    };
    unix.write_u8(CLAIM_ACCEPTED).await?;
    relay_stream(unix, bridged).await;
    Ok(())
}

async fn relay_stream(unix: UnixStream, bridged: BridgedStream) {
    match bridged {
        BridgedStream::Bi(mut q_tx, q_rx) => {
            let (u_rx, mut u_tx) = unix.into_split();
            let mut u_reader = BufReader::with_capacity(STREAM_COPY_BUF_BYTES, u_rx);
            let mut q_reader = BufReader::with_capacity(STREAM_COPY_BUF_BYTES, q_rx);

            let up = async {
                let _ = tokio::io::copy_buf(&mut u_reader, &mut q_tx).await;
                let _ = q_tx.finish();
            };
            let down = async {
                let _ = tokio::io::copy_buf(&mut q_reader, &mut u_tx).await;
                let _ = u_tx.shutdown().await;
            };
            tokio::join!(up, down);
        }
        BridgedStream::UniSend(mut q_tx) => {
            let mut u_reader = BufReader::with_capacity(STREAM_COPY_BUF_BYTES, unix);
            let _ = tokio::io::copy_buf(&mut u_reader, &mut q_tx).await;
            let _ = q_tx.finish();
        }
        BridgedStream::UniRecv(q_rx) => {
            let mut unix = unix;
            let mut q_reader = BufReader::with_capacity(STREAM_COPY_BUF_BYTES, q_rx);
            let _ = tokio::io::copy_buf(&mut q_reader, &mut unix).await;
            let _ = unix.shutdown().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{bind_endpoint, close_endpoint, dial_alpn};
    use iroh::SecretKey;
    use kleya_core::AlpnName;
    use kleya_ipc::claim_stream;

    #[tokio::test]
    async fn claim_token_bridges_bi_stream_and_rejects_replay() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let sock = tmp.path().join("run").join("kleyad-streams.sock");
        let listener = Arc::new(PrivateUnixListener::bind(sock.clone())?);
        let bridge = Arc::new(StreamBridge::new());
        let cancel = CancellationToken::new();

        let server_task = tokio::spawn(serve_streams(
            Arc::clone(&listener),
            Arc::clone(&bridge),
            cancel.clone(),
        ));

        let alpn = AlpnName::node_v1();
        let ep_a =
            bind_endpoint(SecretKey::generate(), vec![alpn.as_bytes().to_vec()], true).await?;
        let ep_b = bind_endpoint(SecretKey::generate(), vec![], true).await?;
        let mut addr = iroh::EndpointAddr::new(ep_a.id());
        for s in ep_a.bound_sockets() {
            if s.is_ipv4() {
                addr = addr.with_ip_addr(([127, 0, 0, 1], s.port()).into());
            }
        }
        let (c_conn, s_conn) = tokio::try_join!(dial_alpn(&ep_b, addr, &alpn), async {
            ep_a.accept()
                .await
                .ok_or_else(|| crate::storage::failure("closed"))?
                .await
                .map_err(|_| crate::storage::failure("accept"))
        })?;

        let (mut c_tx, mut c_rx) = c_conn
            .open_bi()
            .await
            .map_err(|_| crate::storage::failure("open_bi"))?;
        c_tx.write_all(b"hello-via-bridge")
            .await
            .map_err(|_| crate::storage::failure("write"))?;
        c_tx.finish()
            .map_err(|_| crate::storage::failure("finish"))?;

        let (s_tx, s_rx) = s_conn
            .accept_bi()
            .await
            .map_err(|_| crate::storage::failure("accept_bi"))?;
        let token = bridge.register(BridgedStream::Bi(s_tx, s_rx))?;

        let mut claimed = claim_stream(&sock, &token).await?;
        // Replay MUST be rejected
        assert!(claim_stream(&sock, &token).await.is_err());

        let mut received = Vec::new();
        claimed.read_to_end(&mut received).await?;
        assert_eq!(received, b"hello-via-bridge");
        claimed.write_all(b"pong").await?;
        claimed.shutdown().await?;

        let reply = c_rx
            .read_to_end(1024)
            .await
            .map_err(|_| crate::storage::failure("read_to_end"))?;
        assert_eq!(reply, b"pong");

        cancel.cancel();
        let _ = server_task.await;
        close_endpoint(&ep_b).await;
        close_endpoint(&ep_a).await;
        Ok(())
    }
}
