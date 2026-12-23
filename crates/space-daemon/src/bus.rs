//! `kleyad.sock` capability-bus helpers: host identity lookup, capability descriptor,
//! outbound `DialPeer` sessions, and stream claiming on `kleyad-streams.sock`.
//!
//! Design note: the registration connection only ever carries notifications after its
//! `RegisterCapability` reply (inbound `SessionOpened` / `StreamReady`), and each outbound
//! dial uses its own bus connection on which the remote listener never opens streams back.
//! This keeps request replies and asynchronous notifications unambiguous on every socket.

use crate::limits::{DAEMON_REVISION, UNSOLICITED_BUS_FRAMES_MAX};
use kleya_core::{AlpnName, CapabilityName, IpcVersion};
use kleya_ipc::{
    claim_stream, BusClient, BusClientKind, BusHello, BusRequest, BusResponse,
    CapabilityAuthPolicy, CapabilityDescriptor, StreamDirection, KLEYAD_SOCKET_NAME,
    KLEYAD_STREAMS_SOCKET_NAME,
};
use space_core::{
    model::{Blake3Digest, IrohEndpointId, SpaceName},
    Result, SpaceError,
};
use std::path::{Path, PathBuf};
use tokio::net::UnixStream;

/// Paths to the local `kleyad` control and stream-bridge sockets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KleyadSockets {
    /// `kleyad.sock` (`0600`).
    pub control: PathBuf,
    /// `kleyad-streams.sock` (`0600`).
    pub streams: PathBuf,
}

impl KleyadSockets {
    /// Default socket paths inside a `kleyad` runtime directory.
    #[must_use]
    pub fn in_run_dir(run_dir: &Path) -> Self {
        Self {
            control: run_dir.join(KLEYAD_SOCKET_NAME),
            streams: run_dir.join(KLEYAD_STREAMS_SOCKET_NAME),
        }
    }
}

/// Map a `kleya-core` error from the bus client into a [`SpaceError`].
#[must_use]
pub fn bus_err(err: &kleya_core::Error) -> SpaceError {
    SpaceError::Io(std::io::Error::other(format!("kleyad bus: {err}")))
}

fn unexpected(resp: &BusResponse) -> SpaceError {
    match resp {
        BusResponse::Error { code, reason } => SpaceError::Io(std::io::Error::other(format!(
            "kleyad bus error {code:?}: {reason}"
        ))),
        other => SpaceError::Io(std::io::Error::other(format!(
            "unexpected kleyad bus response: {other:?}"
        ))),
    }
}

/// `BusHello` sent by `kleya-spaced` on every `kleyad.sock` connection.
#[must_use]
pub fn capability_hello() -> BusHello {
    BusHello {
        ipc_version: IpcVersion::V1,
        client_kind: BusClientKind::Capability,
        revision: DAEMON_REVISION.to_owned(),
    }
}

/// Convert a `space-core` endpoint identifier into its `kleya-core` bus form.
#[must_use]
pub fn to_bus_endpoint(id: &IrohEndpointId) -> kleya_core::IrohEndpointId {
    kleya_core::IrohEndpointId::from_bytes(id.as_bytes())
}

/// Convert a `kleya-core` bus endpoint identifier into its `space-core` form.
pub fn from_bus_endpoint(id: &kleya_core::IrohEndpointId) -> Result<IrohEndpointId> {
    let raw = id.to_bytes().map_err(|e| bus_err(&e))?;
    Ok(IrohEndpointId::from_bytes(raw))
}

/// Convert a `kleya-core` bus digest into raw bytes.
pub fn from_bus_digest(d: &kleya_core::Blake3Digest) -> Result<[u8; 32]> {
    d.to_bytes().map_err(|e| bus_err(&e))
}

/// Build the `spaces` capability descriptor registered with `kleyad`.
pub fn space_descriptor(
    space: &SpaceName,
    route_key: &[u8; 32],
    control_socket: &Path,
) -> Result<CapabilityDescriptor> {
    let capability = CapabilityName::new("spaces").map_err(|e| bus_err(&e))?;
    let descriptor = CapabilityDescriptor {
        capability,
        instance: space.as_str().to_owned(),
        alpn: AlpnName::space_v1(),
        route_key: Some(kleya_core::Blake3Digest::from_bytes(route_key)),
        auth_policy: CapabilityAuthPolicy::CapabilityE2e,
        control_socket: control_socket.display().to_string(),
        revision: DAEMON_REVISION.to_owned(),
        ipc_version: IpcVersion::V1,
    };
    descriptor.validate().map_err(|e| bus_err(&e))?;
    Ok(descriptor)
}

/// Query local `kleyad` for this host's `iroh` endpoint identifier (`BusRequest::HostInfo`).
pub async fn query_host_endpoint(sockets: &KleyadSockets) -> Result<IrohEndpointId> {
    let mut client = BusClient::connect(&sockets.control, &capability_hello())
        .await
        .map_err(|e| bus_err(&e))?;
    match client
        .request(&BusRequest::HostInfo)
        .await
        .map_err(|e| bus_err(&e))?
    {
        BusResponse::HostInfo { endpoint_id, .. } => from_bus_endpoint(&endpoint_id),
        other => Err(unexpected(&other)),
    }
}

/// Connect and register the `spaces` capability, returning the live registration client.
pub async fn register(
    sockets: &KleyadSockets,
    descriptor: CapabilityDescriptor,
) -> Result<BusClient> {
    let mut client = BusClient::connect(&sockets.control, &capability_hello())
        .await
        .map_err(|e| bus_err(&e))?;
    match client
        .request(&BusRequest::RegisterCapability { descriptor })
        .await
        .map_err(|e| bus_err(&e))?
    {
        BusResponse::Ok => Ok(client),
        other => Err(unexpected(&other)),
    }
}

/// Explicitly unregister the `spaces` capability instance on `kleyad.sock` (best effort).
pub async fn unregister(sockets: &KleyadSockets, space: &SpaceName) -> Result<()> {
    let capability = CapabilityName::new("spaces").map_err(|e| bus_err(&e))?;
    let mut client = BusClient::connect(&sockets.control, &capability_hello())
        .await
        .map_err(|e| bus_err(&e))?;
    match client
        .request(&BusRequest::UnregisterCapability {
            capability,
            instance: space.as_str().to_owned(),
        })
        .await
        .map_err(|e| bus_err(&e))?
    {
        BusResponse::Ok | BusResponse::Error { .. } => Ok(()),
        other => Err(unexpected(&other)),
    }
}

/// Tell `kleyad` that the peer of an inbound session is authenticated, so that it raises the
/// receive limits of the connection. Fails if `kleyad` has closed the session meanwhile.
pub async fn report_authenticated(sockets: &KleyadSockets, session_id: &str) -> Result<()> {
    let mut client = BusClient::connect(&sockets.control, &capability_hello())
        .await
        .map_err(|e| bus_err(&e))?;
    let request = BusRequest::SessionAuthenticated {
        session_id: session_id.to_owned(),
    };
    match client.request(&request).await.map_err(|e| bus_err(&e))? {
        BusResponse::Ok => Ok(()),
        other => Err(unexpected(&other)),
    }
}

/// Close inbound sessions on `kleyad`. Those that it has closed already are skipped.
pub async fn close_sessions(sockets: &KleyadSockets, session_ids: Vec<String>) -> Result<()> {
    if session_ids.is_empty() {
        return Ok(());
    }
    let mut client = BusClient::connect(&sockets.control, &capability_hello())
        .await
        .map_err(|e| bus_err(&e))?;
    for session_id in session_ids {
        let request = BusRequest::CloseSession { session_id };
        client.request(&request).await.map_err(|e| bus_err(&e))?;
    }
    Ok(())
}

/// Outbound `kleya/space/1` QUIC session owned by a dedicated bus connection.
pub struct DialedSession {
    client: BusClient,
    streams_socket: PathBuf,
    /// `kleyad` session handle.
    pub session_id: String,
    /// Authenticated remote transport endpoint (untrusted until the inner handshake).
    pub peer: IrohEndpointId,
    /// 32-byte TLS 1.3 exporter value (`EXPORTER-kleya-cap-v1`).
    pub channel_binding: [u8; 32],
}

impl DialedSession {
    /// Dial `peer` on `kleya/space/1` with the Space's opaque `route_key`.
    pub async fn dial(
        sockets: &KleyadSockets,
        peer: &IrohEndpointId,
        route_key: &[u8; 32],
        relay_url: Option<String>,
        direct_addrs: Vec<String>,
    ) -> Result<Self> {
        let mut client = BusClient::connect(&sockets.control, &capability_hello())
            .await
            .map_err(|e| bus_err(&e))?;
        let resp = client
            .request(&BusRequest::DialPeer {
                peer: to_bus_endpoint(peer),
                alpn: AlpnName::space_v1(),
                route_key: Some(kleya_core::Blake3Digest::from_bytes(route_key)),
                relay_url,
                direct_addrs,
            })
            .await
            .map_err(|e| bus_err(&e))?;
        let BusResponse::SessionOpened {
            session_id,
            peer: opened_peer,
            channel_binding,
            ..
        } = resp
        else {
            return Err(unexpected(&resp));
        };
        let opened = from_bus_endpoint(&opened_peer)?;
        if opened != *peer {
            return Err(SpaceError::Unauthorized {
                reason: "kleyad opened a session to an unexpected endpoint".into(),
            });
        }
        Ok(Self {
            client,
            streams_socket: sockets.streams.clone(),
            session_id,
            peer: opened,
            channel_binding: from_bus_digest(&channel_binding)?,
        })
    }

    /// Open a new role-tagged bidirectional stream and claim it on `kleyad-streams.sock`,
    /// ignoring any unsolicited inbound stream notifications sent by a misbehaving peer.
    pub async fn open_bi(&mut self, role: u8) -> Result<UnixStream> {
        self.client
            .send(&BusRequest::OpenStream {
                session_id: self.session_id.clone(),
                direction: StreamDirection::Bi,
                role: Some(role),
            })
            .await
            .map_err(|e| bus_err(&e))?;
        for _ in 0..UNSOLICITED_BUS_FRAMES_MAX {
            let resp = self.client.recv().await.map_err(|e| bus_err(&e))?;
            match resp {
                BusResponse::StreamReady {
                    session_id,
                    direction: StreamDirection::Bi,
                    role: Some(got_role),
                    claim_token,
                    ..
                } if session_id == self.session_id && got_role == role => {
                    return claim_stream(&self.streams_socket, &claim_token)
                        .await
                        .map_err(|e| bus_err(&e));
                }
                BusResponse::StreamReady { role: None, .. } => {
                    // Discard unsolicited inbound stream notification on an outbound dial socket.
                }
                other => return Err(unexpected(&other)),
            }
        }
        Err(SpaceError::Io(std::io::Error::other(
            "exceeded unsolicited bus notification bound during OpenStream",
        )))
    }

    /// Close the QUIC session on `kleyad` (best effort).
    pub async fn close(&mut self) {
        let _ = self
            .client
            .request(&BusRequest::CloseSession {
                session_id: self.session_id.clone(),
            })
            .await;
    }
}

/// Raw `BLAKE3` route key bytes for a bus-encoded descriptor field.
pub fn descriptor_route_key(desc: &CapabilityDescriptor) -> Result<Option<Blake3Digest>> {
    desc.route_key
        .as_ref()
        .map(|rk| from_bus_digest(rk).map(Blake3Digest::from_bytes))
        .transpose()
}
