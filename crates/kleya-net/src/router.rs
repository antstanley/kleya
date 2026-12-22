//! Per-ALPN QUIC connection isolation, opaque 32-byte `route_key` 1-RTT multiplexing,
//! `paired-controller-only` enforcement, `DialPeer`, and `kleyad.sock` bus server.

use crate::{
    dials::{admit_or_retry, Source, STALE_DIAL_TIMEOUT},
    identity::{random_32, HostIdentity},
    storage::failure,
    streams::{serve_streams, BridgedStream, StreamBridge},
    transport::{build_endpoint_addr, dial_alpn, export_channel_binding},
};
use async_trait::async_trait;
use iroh::{
    endpoint::{Connection, Incoming},
    Endpoint, EndpointId,
};
use kleya_core::{
    AlpnName, Blake3Digest, CapabilityName, Error, IpcVersion, IrohEndpointId, Result,
};
use kleya_ipc::{
    read_frame, write_frame, BusClientKind, BusErrorCode, BusHello, BusRequest, BusResponse,
    CapabilityAuthPolicy, CapabilityDescriptor, CoreFrame, HostBinding, PrivateUnixListener,
    RemoteCoreOptions, StreamDirection, KLEYAD_SOCKET_NAME, KLEYAD_STREAMS_SOCKET_NAME,
};
use std::{
    collections::{BTreeSet, HashMap},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, PoisonError,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;

const ROUTE_KEY_READ_TIMEOUT: Duration = Duration::from_secs(5);
const CAPABILITY_CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
const UNAUTHORIZED_CLOSE_CODE: u32 = 4;
const UNKNOWN_ROUTE_CLOSE_CODE: u32 = 5;

/// What a remote Node answered to a `BusRequest::RemoteCoreRequest`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteCoreAnswer {
    /// Binding after the session, with the values an enrollment or recovery committed.
    pub binding: HostBinding,
    /// The Node's answer to the frame.
    pub frame: CoreFrame,
    /// Build revision the Node's `kleyad` announced on that session, or `unknown`.
    pub node_revision: String,
}

/// Hook implemented by `kleyad` (`kleya-daemon`) to handle `kleya/core/1` sessions
/// and `BusRequest::RemoteCoreRequest` without coupling `kleya-net` to daemon CLI/update logic.
#[async_trait]
pub trait CoreSessionHandler: Send + Sync {
    /// Handle an incoming QUIC connection on ALPN `kleya/core/1` with its classified [`Source`].
    async fn handle_incoming_core(&self, source: Source, conn: Connection, router: Arc<BusRouter>);

    /// Execute a `BusRequest::RemoteCoreRequest` from the local CLI against a remote Node.
    async fn handle_remote_core_request(
        &self,
        binding: HostBinding,
        frame: CoreFrame,
        options: RemoteCoreOptions,
        router: Arc<BusRouter>,
    ) -> std::result::Result<RemoteCoreAnswer, (BusErrorCode, String)>;
}

struct RegisteredCapability {
    epoch: u64,
    descriptor: CapabilityDescriptor,
    route_key: Option<[u8; 32]>,
    notify_tx: mpsc::UnboundedSender<BusResponse>,
}

struct ActiveSession {
    conn: Connection,
    pending_outbound_route_key: Option<[u8; 32]>,
    next_stream_id: u64,
    owner_capability: Option<(CapabilityName, String)>,
    owner_cli_client_id: Option<u64>,
}

/// Cached `(relay_url, direct_addrs)` connection hints for a remote peer.
pub type PeerAddrHints = (Option<String>, Vec<String>);

/// Shared state for per-ALPN capability routing, peer authorization, and session tracking.
pub struct BusRouter {
    endpoint: Endpoint,
    identity: Arc<HostIdentity>,
    revision: String,
    stream_bridge: Arc<StreamBridge>,
    capabilities: Mutex<HashMap<(CapabilityName, String), RegisteredCapability>>,
    /// Peers currently authenticated on one or more active paired `kleya/core/1` sessions -> `(refcount, peer PQC digest)`.
    paired_peers: Mutex<HashMap<EndpointId, (usize, Blake3Digest)>>,
    sessions: Mutex<HashMap<String, ActiveSession>>,
    peer_hints: Mutex<HashMap<EndpointId, PeerAddrHints>>,
    last_activity: Mutex<Instant>,
    active_bus_clients: AtomicUsize,
    next_client_seq: AtomicU64,
    next_reg_epoch: AtomicU64,
    next_session_seq: AtomicU64,
}

impl BusRouter {
    /// Create a new [`BusRouter`] owning the single host `iroh::Endpoint`.
    #[must_use]
    pub fn new(endpoint: Endpoint, identity: Arc<HostIdentity>, revision: String) -> Self {
        let router = Self {
            endpoint,
            identity,
            revision,
            stream_bridge: Arc::new(StreamBridge::new()),
            capabilities: Mutex::new(HashMap::new()),
            paired_peers: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            peer_hints: Mutex::new(HashMap::new()),
            last_activity: Mutex::new(Instant::now()),
            active_bus_clients: AtomicUsize::new(0),
            next_client_seq: AtomicU64::new(1),
            next_reg_epoch: AtomicU64::new(1),
            next_session_seq: AtomicU64::new(1),
        };
        router.sync_endpoint_alpns();
        router
    }

    /// Borrow the underlying single `iroh::Endpoint`.
    #[must_use]
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// Borrow the durable host identity.
    #[must_use]
    pub fn identity(&self) -> &HostIdentity {
        &self.identity
    }

    /// Borrow the running revision string.
    #[must_use]
    pub fn revision(&self) -> &str {
        &self.revision
    }

    /// Borrow the `kleyad-streams.sock` stream bridge.
    #[must_use]
    pub fn stream_bridge(&self) -> &Arc<StreamBridge> {
        &self.stream_bridge
    }

    /// Record fresh activity on this router (resets workstation inactivity timer).
    pub fn touch_activity(&self) {
        *self
            .last_activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Instant::now();
    }

    /// Elapsed duration since the most recent bus or session activity.
    #[must_use]
    pub fn idle_elapsed(&self) -> Duration {
        let last = *self
            .last_activity
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Instant::now().saturating_duration_since(last)
    }

    /// Number of currently registered capability instances.
    #[must_use]
    pub fn registered_capability_count(&self) -> usize {
        self.capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Number of active routed capability sessions.
    #[must_use]
    pub fn active_session_count(&self) -> usize {
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Number of active local connections on `kleyad.sock`.
    #[must_use]
    pub fn active_bus_client_count(&self) -> usize {
        self.active_bus_clients.load(Ordering::Relaxed)
    }

    /// Record optional relay and direct address hints for `peer` (used by `DialPeer` and offline tests).
    pub fn set_peer_addr_hints(
        &self,
        peer: EndpointId,
        relay_url: Option<String>,
        direct_addrs: Vec<String>,
    ) {
        if relay_url.is_some() || !direct_addrs.is_empty() {
            self.peer_hints
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(peer, (relay_url, direct_addrs));
        }
    }

    /// Retrieve cached relay and direct address hints for `peer`, if any.
    #[must_use]
    pub fn peer_addr_hints(&self, peer: &EndpointId) -> Option<PeerAddrHints> {
        self.peer_hints
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(peer)
            .cloned()
    }

    /// Mark a remote peer as actively authenticated on a paired `kleya/core/1` session (refcounted).
    pub fn mark_peer_paired(&self, peer: EndpointId, peer_pqc: Blake3Digest) {
        let mut map = self
            .paired_peers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match map.get_mut(&peer) {
            Some((count, existing_pqc)) => {
                *count += 1;
                *existing_pqc = peer_pqc;
            }
            None => {
                map.insert(peer, (1, peer_pqc));
            }
        }
    }

    /// Decrement the active paired `kleya/core/1` session count for `peer`, removing when zero.
    pub fn unmark_peer_paired(&self, peer: &EndpointId) {
        let mut map = self
            .paired_peers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let remove = match map.get_mut(peer) {
            Some((count, _)) if *count > 1 => {
                *count -= 1;
                false
            }
            Some(_) => true,
            None => false,
        };
        if remove {
            map.remove(peer);
        }
    }

    /// Immediately revoke `peer` regardless of refcount and close all active capability sessions
    /// associated with `peer` (`01-identity-and-enrollment.md` revocation contract).
    pub fn revoke_peer(&self, peer: &EndpointId) {
        self.paired_peers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(peer);
        let mut to_close = Vec::new();
        {
            let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            sessions.retain(|_, session| {
                if &session.conn.remote_id() == peer {
                    to_close.push(session.conn.clone());
                    false
                } else {
                    true
                }
            });
        }
        for conn in to_close {
            conn.close(UNAUTHORIZED_CLOSE_CODE.into(), b"revoked");
        }
    }

    /// Check whether `peer` currently holds an active post-quantum-authenticated `kleya/core/1` session.
    #[must_use]
    pub fn verified_paired_pqc(&self, peer: &EndpointId) -> Option<Blake3Digest> {
        self.paired_peers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(peer)
            .map(|(_, pqc)| pqc.clone())
    }

    /// Return all currently registered [`CapabilityDescriptor`]s.
    #[must_use]
    pub fn list_capabilities(&self) -> Vec<CapabilityDescriptor> {
        let map = self
            .capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut list: Vec<_> = map.values().map(|r| r.descriptor.clone()).collect();
        list.sort_by(|a, b| {
            a.capability
                .cmp(&b.capability)
                .then_with(|| a.instance.cmp(&b.instance))
        });
        list
    }

    /// Look up the registered capability descriptor for `(capability, instance)`.
    #[must_use]
    pub fn find_capability(
        &self,
        capability: &CapabilityName,
        instance: &str,
    ) -> Option<CapabilityDescriptor> {
        self.find_capability_with_epoch(capability, instance)
            .map(|(_, desc)| desc)
    }

    /// Look up `(registration_epoch, descriptor)` for `(capability, instance)`.
    #[must_use]
    pub fn find_capability_with_epoch(
        &self,
        capability: &CapabilityName,
        instance: &str,
    ) -> Option<(u64, CapabilityDescriptor)> {
        self.capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(capability.clone(), instance.to_owned()))
            .map(|r| (r.epoch, r.descriptor.clone()))
    }

    /// Register a capability daemon and refresh `Endpoint::set_alpns`.
    pub fn register_capability(
        &self,
        descriptor: CapabilityDescriptor,
        notify_tx: mpsc::UnboundedSender<BusResponse>,
    ) -> std::result::Result<(), (BusErrorCode, String)> {
        if let Err(e) = descriptor.validate() {
            return Err((BusErrorCode::Invalid, e.to_string()));
        }
        if descriptor.alpn.as_str() == kleya_core::model::primitives::ALPN_CORE_V1 {
            return Err((
                BusErrorCode::Invalid,
                "kleya/core/1 is reserved for kleyad".into(),
            ));
        }
        let route_key = match &descriptor.route_key {
            Some(rk) => Some(
                rk.to_bytes()
                    .map_err(|e| (BusErrorCode::Invalid, e.to_string()))?,
            ),
            None => None,
        };

        let mut map = self
            .capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let key = (descriptor.capability.clone(), descriptor.instance.clone());
        if map.contains_key(&key) {
            return Err((
                BusErrorCode::Busy,
                format!("capability {}/{} already registered", key.0, key.1),
            ));
        }
        for existing in map.values() {
            if existing.descriptor.alpn == descriptor.alpn {
                if existing.route_key.is_none() || route_key.is_none() {
                    return Err((
                        BusErrorCode::Busy,
                        format!(
                            "ALPN {} cannot mix or duplicate single-instance (route_key=null) registrations",
                            descriptor.alpn
                        ),
                    ));
                }
                if existing.route_key == route_key {
                    return Err((
                        BusErrorCode::Busy,
                        format!("duplicate route_key on ALPN {}", descriptor.alpn),
                    ));
                }
            }
        }

        let epoch = self.next_reg_epoch.fetch_add(1, Ordering::Relaxed);
        map.insert(
            key,
            RegisteredCapability {
                epoch,
                descriptor,
                route_key,
                notify_tx,
            },
        );
        drop(map);
        self.touch_activity();
        self.sync_endpoint_alpns();
        Ok(())
    }

    /// Unregister a capability instance, close its active sessions, and refresh `Endpoint::set_alpns`.
    pub fn unregister_capability(&self, capability: &CapabilityName, instance: &str) -> bool {
        let key = (capability.clone(), instance.to_owned());
        let removed = self
            .capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key)
            .is_some();
        if removed {
            self.close_sessions_for_capability(&key);
            self.touch_activity();
            self.sync_endpoint_alpns();
        }
        removed
    }

    fn close_sessions_for_capability(&self, cap_key: &(CapabilityName, String)) {
        let mut to_close = Vec::new();
        {
            let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            sessions.retain(|_, s| {
                if s.owner_capability.as_ref() == Some(cap_key) {
                    to_close.push(s.conn.clone());
                    false
                } else {
                    true
                }
            });
        }
        for conn in to_close {
            conn.close(0u32.into(), b"capability unregistered");
        }
    }

    fn close_sessions_for_cli_client(&self, client_id: u64) {
        let mut to_close = Vec::new();
        {
            let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            sessions.retain(|_, s| {
                if s.owner_cli_client_id == Some(client_id) {
                    to_close.push(s.conn.clone());
                    false
                } else {
                    true
                }
            });
        }
        for conn in to_close {
            conn.close(0u32.into(), b"cli disconnected");
        }
    }

    fn sync_endpoint_alpns(&self) {
        let mut alpns: BTreeSet<Vec<u8>> = BTreeSet::new();
        alpns.insert(AlpnName::core_v1().as_bytes().to_vec());
        let map = self
            .capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for reg in map.values() {
            alpns.insert(reg.descriptor.alpn.as_bytes().to_vec());
        }
        drop(map);
        self.endpoint.set_alpns(alpns.into_iter().collect());
    }

    /// Build a `BusResponse::HostInfo` response for this daemon.
    #[must_use]
    pub fn host_info(&self) -> BusResponse {
        BusResponse::HostInfo {
            endpoint_id: self.identity.endpoint_id(),
            pqc_digest: self.identity.pqc_digest(),
            fingerprint: self.identity.fingerprint(),
            revision: self.revision.clone(),
        }
    }

    /// Dial a remote peer on a dedicated per-ALPN QUIC connection with optional `route_key`
    /// and explicit relay/direct address hints.
    #[allow(clippy::too_many_arguments)]
    pub async fn dial_peer(
        self: &Arc<Self>,
        peer: IrohEndpointId,
        alpn: AlpnName,
        route_key: Option<Blake3Digest>,
        relay_url: Option<String>,
        direct_addrs: Vec<String>,
        owner_notify: mpsc::UnboundedSender<BusResponse>,
        owner_cli_client_id: Option<u64>,
        owner_capability: Option<(CapabilityName, String)>,
    ) -> std::result::Result<BusResponse, (BusErrorCode, String)> {
        if alpn.as_str() == kleya_core::model::primitives::ALPN_CORE_V1 {
            return Err((
                BusErrorCode::Invalid,
                "kleya/core/1 is reserved for kleyad; use RemoteCoreRequest".into(),
            ));
        }
        let rk_bytes = match route_key {
            Some(rk) => Some(
                rk.to_bytes()
                    .map_err(|e| (BusErrorCode::Invalid, e.to_string()))?,
            ),
            None => None,
        };
        let addr = build_endpoint_addr(&peer, relay_url.as_deref(), &direct_addrs)
            .map_err(|e| (BusErrorCode::Invalid, e.to_string()))?;
        self.set_peer_addr_hints(addr.id, relay_url, direct_addrs);
        let conn = dial_alpn(&self.endpoint, addr, &alpn)
            .await
            .map_err(|e| (BusErrorCode::Io, e.to_string()))?;
        let channel_binding =
            export_channel_binding(&conn).map_err(|e| (BusErrorCode::Io, e.to_string()))?;
        let verified_peer_pqc = self.verified_paired_pqc(&conn.remote_id());
        let session_id = self.allocate_session_id();
        self.touch_activity();

        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                session_id.clone(),
                ActiveSession {
                    conn: conn.clone(),
                    pending_outbound_route_key: rk_bytes,
                    next_stream_id: 1,
                    owner_capability,
                    owner_cli_client_id,
                },
            );

        self.spawn_inbound_stream_acceptors(session_id.clone(), conn, owner_notify);

        Ok(BusResponse::SessionOpened {
            session_id,
            peer,
            channel_binding,
            verified_peer_pqc,
        })
    }

    /// Open a new bidirectional or unidirectional stream on an active session and return
    /// a [`BusResponse::StreamReady`] carrying a single-use [`kleya_ipc::StreamClaimToken`].
    pub async fn open_stream(
        &self,
        session_id: &str,
        direction: StreamDirection,
        role: Option<u8>,
    ) -> std::result::Result<BusResponse, (BusErrorCode, String)> {
        let (conn, stream_id, route_key_prefix) = {
            let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(session) = sessions.get_mut(session_id) else {
                return Err((
                    BusErrorCode::NotFound,
                    format!("unknown session {session_id}"),
                ));
            };
            let id = session.next_stream_id;
            session.next_stream_id += 1;
            let rk = if direction == StreamDirection::Bi {
                session.pending_outbound_route_key.take()
            } else {
                None
            };
            (session.conn.clone(), id, rk)
        };

        let bridged = match direction {
            StreamDirection::Bi => {
                let (mut tx, rx) = conn
                    .open_bi()
                    .await
                    .map_err(|e| (BusErrorCode::Io, e.to_string()))?;
                if let Some(rk) = route_key_prefix {
                    tx.write_all(&rk)
                        .await
                        .map_err(|e| (BusErrorCode::Io, e.to_string()))?;
                }
                BridgedStream::Bi(tx, rx)
            }
            StreamDirection::Uni => {
                let mut tx = conn
                    .open_uni()
                    .await
                    .map_err(|e| (BusErrorCode::Io, e.to_string()))?;
                if let Some(r) = role {
                    tx.write_u8(r)
                        .await
                        .map_err(|e| (BusErrorCode::Io, e.to_string()))?;
                }
                BridgedStream::UniSend(tx)
            }
        };

        let claim_token = self
            .stream_bridge
            .register(bridged)
            .map_err(|e| (BusErrorCode::Io, e.to_string()))?;

        Ok(BusResponse::StreamReady {
            session_id: session_id.to_owned(),
            stream_id,
            direction,
            role,
            claim_token,
        })
    }

    /// Close an active session by ID.
    pub fn close_session(&self, session_id: &str) -> bool {
        let removed = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(session_id);
        if let Some(session) = removed {
            session.conn.close(0u32.into(), b"closed");
            true
        } else {
            false
        }
    }

    fn allocate_session_id(&self) -> String {
        let seq = self.next_session_seq.fetch_add(1, Ordering::Relaxed);
        let rand_suffix =
            random_32().map_or_else(|_| "0000000000000000".into(), |b| hex::encode(&b[..8]));
        format!("sess-{seq}-{rand_suffix}")
    }

    /// Handle one newly accepted QUIC connection by ALPN, auth policy, and optional `route_key`.
    pub async fn dispatch_incoming_connection(
        self: &Arc<Self>,
        incoming: Incoming,
        core_handler: Option<Arc<dyn CoreSessionHandler>>,
    ) {
        let Some((source, admitted)) = admit_or_retry(incoming) else {
            return;
        };
        let Ok(Ok(conn)) = tokio::time::timeout(STALE_DIAL_TIMEOUT, admitted).await else {
            return;
        };
        let alpn = conn.alpn().to_vec();
        if alpn == AlpnName::core_v1().as_bytes() {
            if let Some(handler) = core_handler {
                handler
                    .handle_incoming_core(source, conn, Arc::clone(self))
                    .await;
            }
            return;
        }
        self.route_capability_connection(conn, &alpn).await;
    }

    #[allow(clippy::type_complexity)]
    async fn resolve_multiplexed_target(
        &self,
        conn: &Connection,
        alpn: &[u8],
        all_paired_only: bool,
    ) -> Option<(
        (CapabilityName, String),
        CapabilityAuthPolicy,
        mpsc::UnboundedSender<BusResponse>,
        Option<(iroh::endpoint::SendStream, iroh::endpoint::RecvStream)>,
    )> {
        if all_paired_only && self.verified_paired_pqc(&conn.remote_id()).is_none() {
            conn.close(
                UNAUTHORIZED_CLOSE_CODE.into(),
                b"paired controller required",
            );
            return None;
        }
        let first_bi = tokio::time::timeout(ROUTE_KEY_READ_TIMEOUT, conn.accept_bi()).await;
        let Ok(Ok((tx, mut rx))) = first_bi else {
            conn.close(UNKNOWN_ROUTE_CLOSE_CODE.into(), b"missing route_key stream");
            return None;
        };
        let mut rk = [0u8; 32];
        let read = tokio::time::timeout(ROUTE_KEY_READ_TIMEOUT, rx.read_exact(&mut rk)).await;
        if !matches!(read, Ok(Ok(()))) {
            conn.close(UNKNOWN_ROUTE_CLOSE_CODE.into(), b"invalid route_key prefix");
            return None;
        }
        let found = {
            let map = self
                .capabilities
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            map.iter()
                .find(|(_, r)| r.descriptor.alpn.as_bytes() == alpn && r.route_key == Some(rk))
                .map(|(k, r)| (k.clone(), r.descriptor.auth_policy, r.notify_tx.clone()))
        };
        let Some((cap_key, policy, notify_tx)) = found else {
            conn.close(UNKNOWN_ROUTE_CLOSE_CODE.into(), b"unknown route_key");
            return None;
        };
        Some((cap_key, policy, notify_tx, Some((tx, rx))))
    }

    #[allow(clippy::type_complexity)]
    async fn resolve_capability_target(
        &self,
        conn: &Connection,
        alpn: &[u8],
    ) -> Option<(
        (CapabilityName, String),
        CapabilityAuthPolicy,
        mpsc::UnboundedSender<BusResponse>,
        Option<(iroh::endpoint::SendStream, iroh::endpoint::RecvStream)>,
    )> {
        enum Lookup {
            None,
            Single {
                cap_key: (CapabilityName, String),
                policy: CapabilityAuthPolicy,
                notify_tx: mpsc::UnboundedSender<BusResponse>,
            },
            Multiplexed {
                all_paired_only: bool,
            },
        }

        let lookup = {
            let map = self
                .capabilities
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut matched = Lookup::None;
            let mut all_paired_only = true;
            for (cap_key, reg) in map.iter() {
                if reg.descriptor.alpn.as_bytes() == alpn {
                    if reg.descriptor.auth_policy != CapabilityAuthPolicy::PairedControllerOnly {
                        all_paired_only = false;
                    }
                    if reg.route_key.is_none() {
                        matched = Lookup::Single {
                            cap_key: cap_key.clone(),
                            policy: reg.descriptor.auth_policy,
                            notify_tx: reg.notify_tx.clone(),
                        };
                        break;
                    }
                    matched = Lookup::Multiplexed { all_paired_only };
                }
            }
            if let Lookup::Multiplexed { .. } = matched {
                matched = Lookup::Multiplexed { all_paired_only };
            }
            matched
        };

        match lookup {
            Lookup::None => {
                conn.close(UNKNOWN_ROUTE_CLOSE_CODE.into(), b"unregistered alpn");
                None
            }
            Lookup::Single {
                cap_key,
                policy,
                notify_tx,
            } => Some((cap_key, policy, notify_tx, None)),
            Lookup::Multiplexed { all_paired_only } => {
                self.resolve_multiplexed_target(conn, alpn, all_paired_only)
                    .await
            }
        }
    }

    async fn route_capability_connection(self: &Arc<Self>, conn: Connection, alpn: &[u8]) {
        let Some((cap_key, policy, notify_tx, initial_bi)) =
            self.resolve_capability_target(&conn, alpn).await
        else {
            return;
        };

        // Enforce paired-controller-only BEFORE notifying the capability!
        let peer_ep = conn.remote_id();
        let verified_peer_pqc = self.verified_paired_pqc(&peer_ep);
        if policy == CapabilityAuthPolicy::PairedControllerOnly && verified_peer_pqc.is_none() {
            conn.close(
                UNAUTHORIZED_CLOSE_CODE.into(),
                b"paired controller required",
            );
            return;
        }

        let Ok(channel_binding) = export_channel_binding(&conn) else {
            conn.close(1u32.into(), b"channel binding failed");
            return;
        };
        let session_id = self.allocate_session_id();
        let peer = IrohEndpointId::from_bytes(peer_ep.as_bytes());
        self.touch_activity();

        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                session_id.clone(),
                ActiveSession {
                    conn: conn.clone(),
                    pending_outbound_route_key: None,
                    next_stream_id: 1,
                    owner_capability: Some(cap_key),
                    owner_cli_client_id: None,
                },
            );

        if notify_tx
            .send(BusResponse::SessionOpened {
                session_id: session_id.clone(),
                peer,
                channel_binding,
                verified_peer_pqc,
            })
            .is_err()
        {
            self.close_session(&session_id);
            return;
        }

        // If a route_key prefix was consumed from the first bi stream, deliver it immediately
        // as stream_id 0 without leaking the 32-byte route_key into the capability stream.
        if let Some((tx, rx)) = initial_bi {
            if let Ok(claim_token) = self.stream_bridge.register(BridgedStream::Bi(tx, rx)) {
                let _ = notify_tx.send(BusResponse::StreamReady {
                    session_id: session_id.clone(),
                    stream_id: 0,
                    direction: StreamDirection::Bi,
                    role: None,
                    claim_token,
                });
            }
        }

        self.spawn_inbound_stream_acceptors(session_id, conn, notify_tx);
    }

    fn spawn_inbound_stream_acceptors(
        self: &Arc<Self>,
        session_id: String,
        conn: Connection,
        notify_tx: mpsc::UnboundedSender<BusResponse>,
    ) {
        let router = Arc::clone(self);
        let bi_conn = conn.clone();
        let bi_sess = session_id.clone();
        let bi_tx = notify_tx.clone();
        tokio::spawn(async move {
            let mut stream_seq: u64 = 1;
            while let Ok((tx, rx)) = bi_conn.accept_bi().await {
                let Ok(claim_token) = router.stream_bridge.register(BridgedStream::Bi(tx, rx))
                else {
                    break;
                };
                if bi_tx
                    .send(BusResponse::StreamReady {
                        session_id: bi_sess.clone(),
                        stream_id: stream_seq,
                        direction: StreamDirection::Bi,
                        role: None,
                        claim_token,
                    })
                    .is_err()
                {
                    break;
                }
                stream_seq += 1;
            }
            router.close_session(&bi_sess);
        });

        let router_uni = Arc::clone(self);
        tokio::spawn(async move {
            let mut stream_seq: u64 = 1_000_000;
            while let Ok(rx) = conn.accept_uni().await {
                let Ok(claim_token) = router_uni
                    .stream_bridge
                    .register(BridgedStream::UniRecv(rx))
                else {
                    break;
                };
                if notify_tx
                    .send(BusResponse::StreamReady {
                        session_id: session_id.clone(),
                        stream_id: stream_seq,
                        direction: StreamDirection::Uni,
                        role: None,
                        claim_token,
                    })
                    .is_err()
                {
                    break;
                }
                stream_seq += 1;
            }
        });
    }
}

/// Complete local Unix-socket bus server (`kleyad.sock` + `kleyad-streams.sock`) + `iroh` accept loop.
pub struct BusServer {
    router: Arc<BusRouter>,
    control_listener: Arc<PrivateUnixListener>,
    streams_listener: Arc<PrivateUnixListener>,
    core_handler: Option<Arc<dyn CoreSessionHandler>>,
}

impl BusServer {
    /// Bind `kleyad.sock` and `kleyad-streams.sock` inside `run_dir` (`0700` / `0600`).
    pub fn bind(
        run_dir: &std::path::Path,
        router: Arc<BusRouter>,
        core_handler: Option<Arc<dyn CoreSessionHandler>>,
    ) -> Result<Self> {
        let control_listener =
            Arc::new(PrivateUnixListener::bind(run_dir.join(KLEYAD_SOCKET_NAME))?);
        let streams_listener = Arc::new(PrivateUnixListener::bind(
            run_dir.join(KLEYAD_STREAMS_SOCKET_NAME),
        )?);
        Ok(Self {
            router,
            control_listener,
            streams_listener,
            core_handler,
        })
    }

    /// Borrow the bound `kleyad.sock` path.
    #[must_use]
    pub fn control_socket_path(&self) -> PathBuf {
        self.control_listener.path().to_path_buf()
    }

    /// Borrow the bound `kleyad-streams.sock` path.
    #[must_use]
    pub fn streams_socket_path(&self) -> PathBuf {
        self.streams_listener.path().to_path_buf()
    }

    /// Borrow the underlying [`BusRouter`].
    #[must_use]
    pub fn router(&self) -> &Arc<BusRouter> {
        &self.router
    }

    /// Serve `kleyad.sock`, `kleyad-streams.sock`, and incoming `iroh` QUIC connections
    /// until `cancel` is triggered.
    pub async fn run(self, cancel: CancellationToken) -> Result<()> {
        let streams_task = serve_streams(
            Arc::clone(&self.streams_listener),
            Arc::clone(self.router.stream_bridge()),
            cancel.clone(),
        );

        let iroh_router = Arc::clone(&self.router);
        let iroh_handler = self.core_handler.clone();
        let iroh_cancel = cancel.clone();
        let iroh_task = async move {
            loop {
                let incoming = tokio::select! {
                    () = iroh_cancel.cancelled() => return Ok::<_, Error>(()),
                    next = iroh_router.endpoint().accept() => next,
                };
                let Some(incoming) = incoming else {
                    return Ok(());
                };
                let r = Arc::clone(&iroh_router);
                let h = iroh_handler.clone();
                tokio::spawn(async move {
                    r.dispatch_incoming_connection(incoming, h).await;
                });
            }
        };

        let control_router = Arc::clone(&self.router);
        let control_handler = self.core_handler.clone();
        let control_cancel = cancel.clone();
        let control_listener = Arc::clone(&self.control_listener);
        let control_task = async move {
            loop {
                let stream = tokio::select! {
                    () = control_cancel.cancelled() => return Ok::<_, Error>(()),
                    accepted = control_listener.accept() => accepted?,
                };
                let r = Arc::clone(&control_router);
                let h = control_handler.clone();
                tokio::spawn(async move {
                    handle_bus_client(stream, r, h).await;
                });
            }
        };

        tokio::try_join!(streams_task, iroh_task, control_task)?;
        Ok(())
    }
}

fn handle_register_request(
    descriptor: CapabilityDescriptor,
    client_kind: BusClientKind,
    router: &BusRouter,
    notify_tx: &mpsc::UnboundedSender<BusResponse>,
    owned_caps: &mut Vec<(CapabilityName, String)>,
) -> BusResponse {
    if client_kind != BusClientKind::Capability {
        return BusResponse::Error {
            code: BusErrorCode::Unauthorized,
            reason: "only capability clients may register capabilities".into(),
        };
    }
    let key = (descriptor.capability.clone(), descriptor.instance.clone());
    match router.register_capability(descriptor, notify_tx.clone()) {
        Ok(()) => {
            owned_caps.push(key);
            BusResponse::Ok
        }
        Err((code, reason)) => BusResponse::Error { code, reason },
    }
}

async fn dispatch_bus_request(
    req: BusRequest,
    client_id: u64,
    client_kind: BusClientKind,
    router: &Arc<BusRouter>,
    core_handler: Option<&Arc<dyn CoreSessionHandler>>,
    notify_tx: &mpsc::UnboundedSender<BusResponse>,
    owned_caps: &mut Vec<(CapabilityName, String)>,
) -> BusResponse {
    router.touch_activity();
    if let Err(e) = req.validate() {
        return BusResponse::Error {
            code: BusErrorCode::Invalid,
            reason: e.to_string(),
        };
    }
    match req {
        BusRequest::RegisterCapability { descriptor } => {
            handle_register_request(descriptor, client_kind, router, notify_tx, owned_caps)
        }
        BusRequest::UnregisterCapability {
            capability,
            instance,
        } => {
            owned_caps.retain(|(c, i)| !(c == &capability && i == &instance));
            if router.unregister_capability(&capability, &instance) {
                BusResponse::Ok
            } else {
                BusResponse::Error {
                    code: BusErrorCode::NotFound,
                    reason: format!("capability {capability}/{instance} not registered"),
                }
            }
        }
        BusRequest::ListCapabilities => BusResponse::Capabilities {
            capabilities: router.list_capabilities(),
        },
        BusRequest::HostInfo => router.host_info(),
        BusRequest::DialPeer {
            peer,
            alpn,
            route_key,
            relay_url,
            direct_addrs,
        } => {
            let cli_owner = (client_kind == BusClientKind::Cli).then_some(client_id);
            let cap_owner = owned_caps.first().cloned();
            router
                .dial_peer(
                    peer,
                    alpn,
                    route_key,
                    relay_url,
                    direct_addrs,
                    notify_tx.clone(),
                    cli_owner,
                    cap_owner,
                )
                .await
                .unwrap_or_else(|(code, reason)| BusResponse::Error { code, reason })
        }
        BusRequest::CloseSession { session_id } => {
            if router.close_session(&session_id) {
                BusResponse::Ok
            } else {
                BusResponse::Error {
                    code: BusErrorCode::NotFound,
                    reason: format!("unknown session {session_id}"),
                }
            }
        }
        BusRequest::OpenStream {
            session_id,
            direction,
            role,
        } => router
            .open_stream(&session_id, direction, role)
            .await
            .unwrap_or_else(|(code, reason)| BusResponse::Error { code, reason }),
        BusRequest::RemoteCoreRequest {
            binding,
            frame,
            options,
        } => handle_remote_core_bus_request(*binding, frame, *options, router, core_handler).await,
    }
}

async fn handle_remote_core_bus_request(
    binding: HostBinding,
    frame: CoreFrame,
    options: RemoteCoreOptions,
    router: &Arc<BusRouter>,
    core_handler: Option<&Arc<dyn CoreSessionHandler>>,
) -> BusResponse {
    match core_handler {
        Some(handler) => handler
            .handle_remote_core_request(binding, frame, options, Arc::clone(router))
            .await
            .map_or_else(
                |(code, reason)| BusResponse::Error { code, reason },
                |answer| BusResponse::RemoteCoreReply {
                    frame: answer.frame,
                    node_revision: answer.node_revision,
                    binding: Some(Box::new(answer.binding)),
                },
            ),
        None => BusResponse::Error {
            code: BusErrorCode::NotFound,
            reason: "remote core request handler unavailable".into(),
        },
    }
}

async fn handle_bus_client(
    stream: UnixStream,
    router: Arc<BusRouter>,
    core_handler: Option<Arc<dyn CoreSessionHandler>>,
) {
    let client_id = router.next_client_seq.fetch_add(1, Ordering::Relaxed);
    router.active_bus_clients.fetch_add(1, Ordering::Relaxed);
    router.touch_activity();

    let (mut reader, mut writer) = stream.into_split();
    let Ok(hello) = read_frame::<_, BusHello>(&mut reader).await else {
        router.active_bus_clients.fetch_sub(1, Ordering::Relaxed);
        return;
    };
    if hello.validate().is_err() || hello.ipc_version != IpcVersion::V1 {
        let _ = write_frame(
            &mut writer,
            &BusResponse::Error {
                code: BusErrorCode::Invalid,
                reason: "unsupported ipc_version or invalid BusHello".into(),
            },
        )
        .await;
        router.active_bus_clients.fetch_sub(1, Ordering::Relaxed);
        return;
    }

    let (notify_tx, mut notify_rx) = mpsc::unbounded_channel::<BusResponse>();
    let writer_task = tokio::spawn(async move {
        while let Some(resp) = notify_rx.recv().await {
            if write_frame(&mut writer, &resp).await.is_err() {
                break;
            }
        }
    });

    let mut owned_caps: Vec<(CapabilityName, String)> = Vec::new();
    while let Ok(req) = read_frame::<_, BusRequest>(&mut reader).await {
        let reply = dispatch_bus_request(
            req,
            client_id,
            hello.client_kind,
            &router,
            core_handler.as_ref(),
            &notify_tx,
            &mut owned_caps,
        )
        .await;
        if notify_tx.send(reply).is_err() {
            break;
        }
    }

    // Kernel EOF cleanup: immediately unregister all capabilities and close CLI sessions owned by this connection.
    for (cap, instance) in owned_caps {
        router.unregister_capability(&cap, &instance);
    }
    if hello.client_kind == BusClientKind::Cli {
        router.close_sessions_for_cli_client(client_id);
    }
    router.active_bus_clients.fetch_sub(1, Ordering::Relaxed);
    router.touch_activity();
    drop(notify_tx);
    let _ = writer_task.await;
}

/// Forward an opaque `CoreFrame::CapabilityControl` payload verbatim to a registered
/// capability's `0600` control socket and return the raw reply bytes (bounded by `FRAME_MAX` and 30s timeout).
pub async fn forward_capability_control(
    control_socket: &std::path::Path,
    payload: &[u8],
) -> Result<Vec<u8>> {
    if payload.is_empty() || payload.len() > kleya_ipc::FRAME_MAX {
        return Err(failure("capability control payload exceeds FRAME_MAX"));
    }
    let len = u32::try_from(payload.len()).map_err(|_| failure("payload length overflow"))?;
    tokio::time::timeout(CAPABILITY_CONTROL_TIMEOUT, async {
        let mut stream = kleya_ipc::connect_verified(control_socket).await?;
        stream.write_all(&len.to_be_bytes()).await?;
        stream.write_all(payload).await?;
        stream.flush().await?;

        let reply_len = stream.read_u32().await? as usize;
        if reply_len == 0 || reply_len > kleya_ipc::FRAME_MAX {
            return Err(failure("capability control reply exceeds FRAME_MAX"));
        }
        let mut reply = vec![0u8; reply_len];
        stream.read_exact(&mut reply).await?;
        Ok(reply)
    })
    .await
    .map_err(|_| failure("capability control socket timed out"))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{bind_endpoint, close_endpoint};
    use kleya_ipc::{claim_stream, BusClient};
    use std::net::SocketAddr;

    async fn spawn_test_bus(
        run_dir: &std::path::Path,
    ) -> Result<(
        Arc<BusRouter>,
        PathBuf,
        PathBuf,
        Vec<String>,
        CancellationToken,
        tokio::task::JoinHandle<Result<()>>,
    )> {
        let id = Arc::new(HostIdentity::generate_ephemeral()?);
        let ep = bind_endpoint(id.transport.clone(), vec![], true).await?;
        let addrs: Vec<String> = ep
            .bound_sockets()
            .into_iter()
            .filter(SocketAddr::is_ipv4)
            .map(|s| format!("127.0.0.1:{}", s.port()))
            .collect();
        let router = Arc::new(BusRouter::new(ep, id, "testrev".into()));
        let server = BusServer::bind(run_dir, Arc::clone(&router), None)?;
        let ctrl_sock = server.control_socket_path();
        let streams_sock = server.streams_socket_path();
        let cancel = CancellationToken::new();
        let handle = tokio::spawn(server.run(cancel.clone()));
        Ok((router, ctrl_sock, streams_sock, addrs, cancel, handle))
    }

    async fn register_space_instance(
        sock: &std::path::Path,
        instance: &str,
        route_key: Blake3Digest,
    ) -> Result<BusClient> {
        let hello = BusHello {
            ipc_version: IpcVersion::V1,
            client_kind: BusClientKind::Capability,
            revision: "testrev".into(),
        };
        let mut client = BusClient::connect(sock, &hello).await?;
        assert_eq!(
            client
                .request(&BusRequest::RegisterCapability {
                    descriptor: CapabilityDescriptor {
                        capability: CapabilityName::new("spaces")?,
                        instance: instance.into(),
                        alpn: AlpnName::space_v1(),
                        route_key: Some(route_key),
                        auth_policy: CapabilityAuthPolicy::CapabilityE2e,
                        control_socket: format!("/tmp/{instance}.sock"),
                        revision: "testrev".into(),
                        ipc_version: IpcVersion::V1,
                    },
                })
                .await?,
            BusResponse::Ok
        );
        Ok(client)
    }

    #[tokio::test]
    async fn route_key_multiplexes_two_instances_on_same_alpn_and_preserves_channel_binding(
    ) -> Result<()> {
        let tmp_a = tempfile::tempdir_in("/tmp")?;
        let tmp_b = tempfile::tempdir_in("/tmp")?;
        let (router_a, sock_a, streams_a, addrs_a, cancel_a, h_a) =
            spawn_test_bus(&tmp_a.path().join("run")).await?;
        let (router_b, sock_b, streams_b, _addrs_b, cancel_b, h_b) =
            spawn_test_bus(&tmp_b.path().join("run")).await?;

        let rk_alpha = Blake3Digest::from_bytes(&blake3::derive_key("test-route", b"alpha"));
        let rk_beta = Blake3Digest::from_bytes(&blake3::derive_key("test-route", b"beta"));
        let mut cap_alpha = register_space_instance(&sock_a, "alpha", rk_alpha).await?;
        let mut cap_beta = register_space_instance(&sock_a, "beta", rk_beta.clone()).await?;

        let hello_cap = BusHello {
            ipc_version: IpcVersion::V1,
            client_kind: BusClientKind::Capability,
            revision: "testrev".into(),
        };
        let mut dialer = BusClient::connect(&sock_b, &hello_cap).await?;
        let BusResponse::SessionOpened {
            session_id,
            channel_binding: dialer_cb,
            ..
        } = dialer
            .request(&BusRequest::DialPeer {
                peer: router_a.identity().endpoint_id(),
                alpn: AlpnName::space_v1(),
                route_key: Some(rk_beta),
                relay_url: None,
                direct_addrs: addrs_a,
            })
            .await?
        else {
            return Err(failure("expected SessionOpened"));
        };

        let BusResponse::StreamReady {
            claim_token: dial_token,
            ..
        } = dialer
            .request(&BusRequest::OpenStream {
                session_id,
                direction: StreamDirection::Bi,
                role: None,
            })
            .await?
        else {
            return Err(failure("expected StreamReady"));
        };

        let BusResponse::SessionOpened {
            channel_binding: beta_cb,
            ..
        } = cap_beta.recv().await?
        else {
            return Err(failure("expected beta SessionOpened"));
        };
        assert_eq!(dialer_cb, beta_cb);

        let BusResponse::StreamReady {
            claim_token: beta_token,
            ..
        } = cap_beta.recv().await?
        else {
            return Err(failure("expected beta StreamReady"));
        };

        let mut u_dial = claim_stream(&streams_b, &dial_token).await?;
        let mut u_beta = claim_stream(&streams_a, &beta_token).await?;
        u_dial.write_all(b"secret-for-beta").await?;
        u_dial.shutdown().await?;
        let mut got = Vec::new();
        u_beta.read_to_end(&mut got).await?;
        assert_eq!(got, b"secret-for-beta");

        assert!(
            tokio::time::timeout(Duration::from_millis(100), cap_alpha.recv())
                .await
                .is_err()
        );
        drop(cap_alpha);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(router_a.list_capabilities().len(), 1);

        cancel_a.cancel();
        cancel_b.cancel();
        let _ = h_a.await;
        let _ = h_b.await;
        close_endpoint(router_a.endpoint()).await;
        close_endpoint(router_b.endpoint()).await;
        Ok(())
    }

    #[tokio::test]
    async fn paired_controller_only_rejects_unpaired_peer_and_admits_paired_peer() -> Result<()> {
        let tmp_a = tempfile::tempdir_in("/tmp")?;
        let tmp_b = tempfile::tempdir_in("/tmp")?;
        let (router_a, sock_a, _streams_a, addrs_a, cancel_a, h_a) =
            spawn_test_bus(&tmp_a.path().join("run")).await?;
        let (router_b, sock_b, _streams_b, _addrs_b, cancel_b, h_b) =
            spawn_test_bus(&tmp_b.path().join("run")).await?;

        let hello_cap = BusHello {
            ipc_version: IpcVersion::V1,
            client_kind: BusClientKind::Capability,
            revision: "testrev".into(),
        };
        let mut noded = BusClient::connect(&sock_a, &hello_cap).await?;
        assert_eq!(
            noded
                .request(&BusRequest::RegisterCapability {
                    descriptor: CapabilityDescriptor {
                        capability: CapabilityName::new("nodes")?,
                        instance: "default".into(),
                        alpn: AlpnName::node_v1(),
                        route_key: None,
                        auth_policy: CapabilityAuthPolicy::PairedControllerOnly,
                        control_socket: "/tmp/nodes.sock".into(),
                        revision: "testrev".into(),
                        ipc_version: IpcVersion::V1,
                    },
                })
                .await?,
            BusResponse::Ok
        );

        // Unpaired peer B dials kleya/node/1 -> must NOT notify noded
        let mut dialer = BusClient::connect(&sock_b, &hello_cap).await?;
        let _ = dialer
            .request(&BusRequest::DialPeer {
                peer: router_a.identity().endpoint_id(),
                alpn: AlpnName::node_v1(),
                route_key: None,
                relay_url: None,
                direct_addrs: addrs_a.clone(),
            })
            .await?;
        assert!(
            tokio::time::timeout(Duration::from_millis(200), noded.recv())
                .await
                .is_err(),
            "unpaired peer must never reach paired-controller-only capability"
        );

        // Mark peer B as paired via kleya/core/1 -> now noded receives SessionOpened with verified_peer_pqc!
        let peer_pqc = router_b.identity().pqc_digest();
        router_a.mark_peer_paired(router_b.identity().iroh_id(), peer_pqc.clone());
        let _ = dialer
            .request(&BusRequest::DialPeer {
                peer: router_a.identity().endpoint_id(),
                alpn: AlpnName::node_v1(),
                route_key: None,
                relay_url: None,
                direct_addrs: addrs_a,
            })
            .await?;
        let resp = tokio::time::timeout(Duration::from_secs(5), noded.recv())
            .await
            .map_err(|_| failure("timed out waiting for SessionOpened"))??;
        match resp {
            BusResponse::SessionOpened {
                verified_peer_pqc, ..
            } => assert_eq!(verified_peer_pqc, Some(peer_pqc)),
            other => {
                return Err(Error::Io(std::io::Error::other(format!(
                    "unexpected response: {other:?}"
                ))));
            }
        }

        cancel_a.cancel();
        cancel_b.cancel();
        let _ = h_a.await;
        let _ = h_b.await;
        close_endpoint(router_a.endpoint()).await;
        close_endpoint(router_b.endpoint()).await;
        Ok(())
    }
}
