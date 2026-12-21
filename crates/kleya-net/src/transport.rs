//! Single `iroh` 1.7 `Endpoint` configuration, TLS 1.3 `EXPORTER-kleya-cap-v1`
//! channel binding, `EndpointAddr` hint construction, and heartbeats.

use crate::storage::failure;
use iroh::{
    endpoint::{presets, Connection, QuicTransportConfig, VarInt},
    Endpoint, EndpointAddr, EndpointId, RelayUrl, SecretKey,
};
use kleya_core::{AlpnName, Blake3Digest, Error, IrohEndpointId, Result};
use std::{net::SocketAddr, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Per-stream QUIC receive window (64 MiB).
pub const STREAM_RECEIVE_WINDOW: u32 = 64 * 1024 * 1024;

/// Whole-connection QUIC receive window (136 MiB = 2 * 64 MiB + 8 MiB headroom).
pub const CONNECTION_RECEIVE_WINDOW: u32 =
    STREAM_RECEIVE_WINDOW * 2 + (STREAM_RECEIVE_WINDOW / 8);

/// Whole-connection QUIC send window (128 MiB).
pub const SEND_WINDOW: u64 = 128 * 1024 * 1024;

/// Maximum time spent draining closed connections on endpoint shutdown (3 seconds).
pub const CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_secs(3);

/// RFC 5705 / TLS 1.3 exporter label binding capability handshakes to the outer QUIC channel.
pub const CHANNEL_BINDING_LABEL: &[u8] = b"EXPORTER-kleya-cap-v1";

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const HEARTBEAT_SILENCE: Duration = Duration::from_secs(30);

const _: () = assert!(STREAM_RECEIVE_WINDOW == 67_108_864);
const _: () = assert!(CONNECTION_RECEIVE_WINDOW == 142_606_336);
const _: () = assert!(SEND_WINDOW == 134_217_728);
const _: () = assert!(CLOSE_DRAIN_TIMEOUT.as_secs() == 3);

fn channel_err<T>(_: T) -> Error {
    std::io::Error::new(
        std::io::ErrorKind::ConnectionAborted,
        "iroh transport channel interrupted",
    )
    .into()
}

/// Build the canonical Kleya `QuicTransportConfig` (64 MiB stream / 136 MiB conn / 128 MiB send).
#[must_use]
pub fn transport_config() -> QuicTransportConfig {
    QuicTransportConfig::builder()
        .stream_receive_window(VarInt::from_u32(STREAM_RECEIVE_WINDOW))
        .receive_window(VarInt::from_u32(CONNECTION_RECEIVE_WINDOW))
        .send_window(SEND_WINDOW)
        .build()
}

/// Bind a single `iroh` 1.7 `Endpoint` with Kleya's transport windows and accepted ALPNs.
///
/// When `loopback_only` is `false`, uses `presets::N0` (relay-only discovery).
/// When `loopback_only` is `true` (tests), uses `presets::Minimal` with zero external relays.
pub async fn bind_endpoint(
    key: SecretKey,
    alpns: Vec<Vec<u8>>,
    loopback_only: bool,
) -> Result<Endpoint> {
    let mut builder = if loopback_only {
        Endpoint::builder(presets::Minimal)
    } else {
        Endpoint::builder(presets::N0)
    }
    .secret_key(key)
    .transport_config(transport_config());
    if !alpns.is_empty() {
        builder = builder.alpns(alpns);
    }
    builder.bind().await.map_err(channel_err)
}

/// Build an [`EndpointAddr`] from a validated [`IrohEndpointId`] plus optional relay URL
/// and direct socket address hints.
pub fn build_endpoint_addr(
    peer: &IrohEndpointId,
    relay_url: Option<&str>,
    direct_addrs: &[String],
) -> Result<EndpointAddr> {
    let raw = peer.to_bytes()?;
    let id = EndpointId::from_bytes(&raw).map_err(|_| Error::ConfigInvalid {
        reason: "invalid iroh endpoint public key".into(),
    })?;
    let mut addr = EndpointAddr::new(id);
    if let Some(url_str) = relay_url {
        let relay: RelayUrl = url_str.parse().map_err(|_| Error::ConfigInvalid {
            reason: format!("invalid relay_url hint '{url_str}'"),
        })?;
        addr = addr.with_relay_url(relay);
    }
    for sock_str in direct_addrs {
        let sock: SocketAddr = sock_str.parse().map_err(|_| Error::ConfigInvalid {
            reason: format!("invalid direct_addr hint '{sock_str}'"),
        })?;
        addr = addr.with_ip_addr(sock);
    }
    Ok(addr)
}

/// Dial a dedicated per-ALPN QUIC connection on the shared `Endpoint`.
pub async fn dial_alpn(
    endpoint: &Endpoint,
    addr: impl Into<EndpointAddr>,
    alpn: &AlpnName,
) -> Result<Connection> {
    endpoint
        .connect(addr, alpn.as_bytes())
        .await
        .map_err(channel_err)
}

/// Export the 32-byte TLS 1.3 channel binding (`EXPORTER-kleya-cap-v1`) for a QUIC connection.
pub fn export_channel_binding(conn: &Connection) -> Result<Blake3Digest> {
    let mut out = [0u8; 32];
    conn.export_keying_material(&mut out, CHANNEL_BINDING_LABEL, b"")
        .map_err(|_| failure("failed to export TLS 1.3 channel_binding"))?;
    Ok(Blake3Digest::from_bytes(&out))
}

/// Close an endpoint bounded by [`CLOSE_DRAIN_TIMEOUT`] (3 seconds).
pub async fn close_endpoint(endpoint: &Endpoint) {
    let _ = tokio::time::timeout(CLOSE_DRAIN_TIMEOUT, endpoint.close()).await;
}

/// Run a dedicated bidirectional heartbeat stream (10-second interval, 30-second silence bound).
pub async fn heartbeat(conn: &Connection, controller: bool) -> Result<()> {
    let expired = || failure("core heartbeat expired");
    let (mut tx, mut rx) = tokio::time::timeout(HEARTBEAT_SILENCE, async {
        if controller {
            conn.open_bi().await
        } else {
            conn.accept_bi().await
        }
    })
    .await
    .map_err(|_| expired())?
    .map_err(channel_err)?;

    let send = async {
        loop {
            tx.write_u8(1).await?;
            tokio::time::sleep(HEARTBEAT_INTERVAL).await;
        }
    };
    let receive = async {
        loop {
            let b = tokio::time::timeout(HEARTBEAT_SILENCE, rx.read_u8())
                .await
                .map_err(|_| expired())??;
            if b != 1 {
                return Err(failure("invalid heartbeat byte"));
            }
        }
    };
    tokio::select! {
        res = send => res,
        res = receive => res,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn channel_binding_matches_on_both_ends_and_differs_across_connections() -> Result<()> {
        let alpn = AlpnName::space_v1();
        let a = bind_endpoint(SecretKey::generate(), vec![alpn.as_bytes().to_vec()], true).await?;
        let b = bind_endpoint(SecretKey::generate(), vec![], true).await?;

        let hints: Vec<String> = a
            .bound_sockets()
            .into_iter()
            .filter(SocketAddr::is_ipv4)
            .map(|s| format!("127.0.0.1:{}", s.port()))
            .collect();
        let peer_id = IrohEndpointId::from_bytes(a.id().as_bytes());
        let first_addr = build_endpoint_addr(&peer_id, None, &hints)?;
        let second_addr = build_endpoint_addr(&peer_id, None, &hints)?;

        let (c1, s1) = tokio::try_join!(dial_alpn(&b, first_addr, &alpn), async {
            a.accept()
                .await
                .ok_or_else(|| failure("closed"))?
                .await
                .map_err(channel_err)
        })?;
        let client_binding_1 = export_channel_binding(&c1)?;
        let server_binding_1 = export_channel_binding(&s1)?;
        assert_eq!(client_binding_1, server_binding_1);

        let (c2, s2) = tokio::try_join!(dial_alpn(&b, second_addr, &alpn), async {
            a.accept()
                .await
                .ok_or_else(|| failure("closed"))?
                .await
                .map_err(channel_err)
        })?;
        let client_binding_2 = export_channel_binding(&c2)?;
        let server_binding_2 = export_channel_binding(&s2)?;
        assert_eq!(client_binding_2, server_binding_2);
        assert_ne!(client_binding_1, client_binding_2);

        close_endpoint(&b).await;
        close_endpoint(&a).await;
        Ok(())
    }
}
