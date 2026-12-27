//! Single `iroh` 1.7 `Endpoint` configuration, receive limits before and after authentication,
//! TLS 1.3 `EXPORTER-kleya-cap-v1` channel binding, `EndpointAddr` hint construction, and
//! heartbeats.

use crate::storage::failure;
use iroh::{
    endpoint::{
        presets, Builder, ConnectOptions, Connection, PortmapperConfig, QuicTransportConfig, VarInt,
    },
    Endpoint, EndpointAddr, EndpointId, RelayUrl, SecretKey,
};
use kleya_core::{
    limits::{
        AUTHENTICATED_STREAMS_MAX, UNAUTHENTICATED_BI_STREAMS_MAX,
        UNAUTHENTICATED_RECEIVE_WINDOW_BYTES, UNAUTHENTICATED_UNI_STREAMS_MAX,
    },
    AlpnName, Blake3Digest, Error, IrohEndpointId, Result,
};
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Per-stream QUIC receive window (64 MiB).
pub const STREAM_RECEIVE_WINDOW: u32 = 64 * 1024 * 1024;

/// QUIC receive window of an authenticated connection (136 MiB = 2 * 64 MiB + 8 MiB headroom).
pub const CONNECTION_RECEIVE_WINDOW: u32 = STREAM_RECEIVE_WINDOW * 2 + (STREAM_RECEIVE_WINDOW / 8);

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
const _: () = assert!(UNAUTHENTICATED_RECEIVE_WINDOW_BYTES < CONNECTION_RECEIVE_WINDOW);
const _: () = assert!(CLOSE_DRAIN_TIMEOUT.as_secs() == 3);

fn channel_err(reason: impl std::fmt::Display) -> Error {
    std::io::Error::new(
        std::io::ErrorKind::ConnectionAborted,
        format!("iroh transport channel interrupted: {reason}"),
    )
    .into()
}

fn limited_config(window_bytes: u32, bi_streams: u32, uni_streams: u32) -> QuicTransportConfig {
    assert!(window_bytes > 0);
    assert!(bi_streams > 0);
    QuicTransportConfig::builder()
        .stream_receive_window(VarInt::from_u32(STREAM_RECEIVE_WINDOW))
        .receive_window(VarInt::from_u32(window_bytes))
        .send_window(SEND_WINDOW)
        .max_concurrent_bidi_streams(VarInt::from_u32(bi_streams))
        .max_concurrent_uni_streams(VarInt::from_u32(uni_streams))
        .datagram_receive_buffer_size(None)
        .build()
}

/// `QuicTransportConfig` of an authenticated peer (64 MiB stream / 136 MiB conn / 128 MiB send).
#[must_use]
pub fn transport_config() -> QuicTransportConfig {
    limited_config(
        CONNECTION_RECEIVE_WINDOW,
        AUTHENTICATED_STREAMS_MAX,
        AUTHENTICATED_STREAMS_MAX,
    )
}

/// `QuicTransportConfig` of a peer that is not authenticated (64 KiB conn, one stream). The
/// stream window cannot be changed later, so it is already that of [`transport_config`].
#[must_use]
pub fn restricted_transport_config() -> QuicTransportConfig {
    limited_config(
        UNAUTHENTICATED_RECEIVE_WINDOW_BYTES,
        UNAUTHENTICATED_BI_STREAMS_MAX,
        UNAUTHENTICATED_UNI_STREAMS_MAX,
    )
}

/// Give the peer of an open connection the receive limits of [`transport_config`]. Call it only
/// once the peer is authenticated. Repeating it changes nothing.
pub fn raise_receive_limits(conn: &Connection) {
    let streams = VarInt::from_u32(AUTHENTICATED_STREAMS_MAX);
    conn.set_receive_window(VarInt::from_u32(CONNECTION_RECEIVE_WINDOW));
    conn.set_max_concurrent_bi_streams(streams);
    conn.set_max_concurrent_uni_streams(streams);
}

/// Bind a single `iroh` 1.7 `Endpoint` with Kleya's accepted ALPNs. Every connection starts with
/// [`restricted_transport_config`], except those that [`dial_alpn`] opens.
///
/// When `loopback_only` is `false`, uses `presets::N0` (relay-only discovery).
/// When `loopback_only` is `true` (tests), uses `presets::Minimal` with zero external relays and
/// binds `127.0.0.1` only. No other host reaches it, it reaches no other host, and it does not ask
/// the router for a port.
pub async fn bind_endpoint(
    key: SecretKey,
    alpns: Vec<Vec<u8>>,
    loopback_only: bool,
) -> Result<Endpoint> {
    let mut builder = addressed_builder(loopback_only)?
        .secret_key(key)
        .transport_config(restricted_transport_config());
    if !alpns.is_empty() {
        builder = builder.alpns(alpns);
    }
    builder.bind().await.map_err(channel_err)
}

/// The addresses of an endpoint, and how it finds others.
fn addressed_builder(loopback_only: bool) -> Result<Builder> {
    if !loopback_only {
        return Ok(Endpoint::builder(presets::N0));
    }
    Endpoint::builder(presets::Minimal)
        .clear_ip_transports()
        // It would look for a router by multicast from every interface, and tell peers the
        // address that the router gives.
        .portmapper_config(PortmapperConfig::Disabled)
        .bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .map_err(channel_err)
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

/// Dial a dedicated per-ALPN QUIC connection on the shared `Endpoint`. TLS proves that the peer
/// holds the dialed `EndpointId`, so it has the limits of [`transport_config`] from the start.
pub async fn dial_alpn(
    endpoint: &Endpoint,
    addr: impl Into<EndpointAddr>,
    alpn: &AlpnName,
) -> Result<Connection> {
    let options = ConnectOptions::new().with_transport_config(transport_config());
    let connecting = endpoint
        .connect_with_opts(addr, alpn.as_bytes(), options)
        .await
        .map_err(channel_err)?;
    connecting.await.map_err(channel_err)
}

/// Dial like [`dial_alpn`], but leave the peer with [`restricted_transport_config`].
pub async fn dial_alpn_restricted(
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
    use std::future::Future;

    /// Long enough for a loopback round trip, so that what has not happened by then waits.
    const SILENCE: Duration = Duration::from_millis(300);
    const ANSWER_LIMIT: Duration = Duration::from_secs(5);

    async fn waits(action: impl Future) -> bool {
        tokio::time::timeout(SILENCE, action).await.is_err()
    }

    async fn proceeds<T, E>(action: impl Future<Output = std::result::Result<T, E>>) -> bool {
        matches!(tokio::time::timeout(ANSWER_LIMIT, action).await, Ok(Ok(_)))
    }

    #[tokio::test]
    async fn an_endpoint_for_loopback_has_no_other_address() -> Result<()> {
        let endpoint = bind_endpoint(SecretKey::generate(), vec![], true).await?;
        let bound = endpoint.bound_sockets();
        assert_eq!(bound.len(), 1, "{bound:?}");
        assert!(bound[0].ip().is_loopback(), "{bound:?}");
        // What a peer is told: one address that it can dial, and no relay.
        let told = endpoint.addr();
        assert_eq!(told.ip_addrs().collect::<Vec<_>>(), [&bound[0]]);
        assert_eq!(told.relay_urls().count(), 0);
        close_endpoint(&endpoint).await;
        Ok(())
    }

    /// Only the settings show it: what a router answers depends on the network of the test.
    #[test]
    fn only_an_endpoint_for_loopback_asks_no_router_for_a_port() -> Result<()> {
        for (loopback_only, setting) in [(true, "Disabled"), (false, "Enabled")] {
            let settings = format!("{:?}", addressed_builder(loopback_only)?);
            let expected = format!("portmapper_config: {setting}");
            assert!(settings.contains(&expected), "{settings}");
        }
        Ok(())
    }

    /// Two endpoints with one connection from the second to the first: `(dialed, accepted)`.
    async fn connected(restricted: bool) -> Result<([Endpoint; 2], Connection, Connection)> {
        let alpn = AlpnName::space_v1();
        let a = bind_endpoint(SecretKey::generate(), vec![alpn.as_bytes().to_vec()], true).await?;
        let b = bind_endpoint(SecretKey::generate(), vec![], true).await?;
        let dial = async {
            if restricted {
                dial_alpn_restricted(&b, a.addr(), &alpn).await
            } else {
                dial_alpn(&b, a.addr(), &alpn).await
            }
        };
        let (dialed, accepted) = tokio::try_join!(dial, async {
            let incoming = a.accept().await.ok_or_else(|| failure("closed"))?;
            incoming.await.map_err(channel_err)
        })?;
        Ok(([a, b], dialed, accepted))
    }

    #[tokio::test]
    async fn unauthenticated_peer_may_have_64_kib_and_one_stream_in_flight() -> Result<()> {
        const WINDOW: usize = UNAUTHENTICATED_RECEIVE_WINDOW_BYTES as usize;
        let (endpoints, peer, accepted) = connected(false).await?;
        assert_eq!(peer.max_datagram_size(), None);
        let data = vec![1; 2 * WINDOW];
        let (mut tx, _rx) = peer.open_bi().await.map_err(channel_err)?;
        assert!(proceeds(tx.write_all(&data[..WINDOW - 1])).await);
        assert!(proceeds(tx.write_all(&[1])).await);
        assert!(waits(tx.write_all(&[1])).await);
        assert!(waits(peer.open_bi()).await);
        assert!(waits(peer.open_uni()).await);

        raise_receive_limits(&accepted);
        raise_receive_limits(&accepted);
        assert!(proceeds(tx.write_all(&data)).await);
        assert_eq!(peer.max_datagram_size(), None);
        let mut open = Vec::new();
        for _ in 1..AUTHENTICATED_STREAMS_MAX {
            open.push(tokio::time::timeout(ANSWER_LIMIT, peer.open_bi()).await);
        }
        assert!(open.iter().all(|opened| matches!(opened, Ok(Ok(_)))));
        assert!(waits(peer.open_bi()).await);
        assert!(proceeds(peer.open_uni()).await);
        for endpoint in &endpoints {
            close_endpoint(endpoint).await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn dialed_peer_is_restricted_only_for_a_restricted_dial() -> Result<()> {
        for restricted in [false, true] {
            let (endpoints, dialed, peer) = connected(restricted).await?;
            assert_eq!(peer.max_datagram_size(), None);
            // The peer learns of the dialer's limits with the end of the handshake.
            assert_eq!(waits(peer.open_uni()).await, restricted);
            let _first = peer.open_bi().await.map_err(channel_err)?;
            assert_eq!(waits(peer.open_bi()).await, restricted);
            assert!(dialed.close_reason().is_none());
            for endpoint in &endpoints {
                close_endpoint(endpoint).await;
            }
        }
        Ok(())
    }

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
