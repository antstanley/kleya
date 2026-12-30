//! Per-ALPN QUIC connection isolation, opaque 32-byte `route_key` 1-RTT multiplexing,
//! `paired-controller-only` enforcement, `DialPeer`, and `kleyad.sock` bus server.

use crate::{
    dials::{
        admit_or_retry, Attempt, Attempts, Place, Queue, Source, STALE_DIAL_TIMEOUT,
        UNAUTHORIZED_CLOSE_CODE,
    },
    identity::{random_32, HostIdentity},
    leaving::{attend, departed, Attended, Commitments},
    peers::{ActiveSession, CoreRegistration, PeerRole, Peers, Unauthenticated},
    storage::failure,
    streams::{serve_streams, BridgedStream, StreamBridge},
    transport::{build_endpoint_addr, dial_alpn, export_channel_binding, raise_receive_limits},
};
use async_trait::async_trait;
use iroh::{
    endpoint::{Connection, Incoming, RecvStream, SendStream},
    Endpoint, EndpointId,
};
use kleya_core::{
    limits::{
        BUS_WRITE_TIMEOUT_SECONDS, HANDSHAKING_DIALS_MAX, ROUTE_KEY_READ_TIMEOUT_SECONDS,
        SESSION_AUTH_TIMEOUT_SECONDS, UNAUTHENTICATED_PRUNE_INTERVAL_SECONDS,
        UNAUTHENTICATED_SESSIONS_MAX,
    },
    AlpnName, Blake3Digest, CapabilityName, IpcVersion, IrohEndpointId, Result,
};
use kleya_ipc::{
    read_frame, write_frame, BusClientKind, BusErrorCode, BusHello, BusRequest, BusResponse,
    CapabilityAuthPolicy, CapabilityDescriptor, CoreFrame, HostBinding, PrivateUnixListener,
    RemoteCoreOptions, StreamDirection, KLEYAD_SOCKET_NAME, KLEYAD_STREAMS_SOCKET_NAME,
};
use std::{
    collections::{BTreeSet, HashMap},
    future::IntoFuture,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, PoisonError,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{unix::OwnedReadHalf, UnixStream},
    sync::mpsc,
};
use tokio_util::sync::CancellationToken;

const ROUTE_KEY_READ_TIMEOUT: Duration = Duration::from_secs(ROUTE_KEY_READ_TIMEOUT_SECONDS);
const SESSION_AUTH_TIMEOUT: Duration = Duration::from_secs(SESSION_AUTH_TIMEOUT_SECONDS);
const PRUNE_INTERVAL: Duration = Duration::from_secs(UNAUTHENTICATED_PRUNE_INTERVAL_SECONDS);
const BUS_WRITE_TIMEOUT: Duration = Duration::from_secs(BUS_WRITE_TIMEOUT_SECONDS);
const CAPABILITY_CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
// A controller hears of an unmount that failed on its Node before it stops waiting itself.
const _: () = assert!(
    kleya_core::limits::TERMINATE_UNMOUNT_TIMEOUT_SECONDS > CAPABILITY_CONTROL_TIMEOUT.as_secs()
);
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

/// Result of a `BusRequest::RevokeHost`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokedHost {
    /// The revoked binding as stored.
    pub binding: HostBinding,
    /// Connections to the Node that were closed.
    pub closed_sessions: u64,
}

/// Hook implemented by `kleyad` (`kleya-daemon`) to handle `kleya/core/1` sessions
/// and `BusRequest::RemoteCoreRequest` without coupling `kleya-net` to daemon CLI/update logic.
#[async_trait]
pub trait CoreSessionHandler: Send + Sync {
    /// Handle an incoming QUIC connection on ALPN `kleya/core/1` with its classified [`Source`].
    async fn handle_incoming_core(&self, source: Source, conn: Connection, router: Arc<BusRouter>);

    /// Whether this host is a Node whose controller has revoked it. A capability that registers is
    /// told so.
    fn is_controller_revoked(&self) -> bool {
        false
    }

    /// Close the unauthenticated `kleya/core/1` connections that are past their age limit at
    /// `now`. [`BusServer::run`] calls it every second.
    fn prune_incoming_core(&self, now: tokio::time::Instant);

    /// Execute a `BusRequest::RevokeHost`: revoke a Node on this host without contacting it.
    /// Runs to its end also if the client leaves.
    async fn handle_revoke_host(
        &self,
        binding: HostBinding,
        router: Arc<BusRouter>,
    ) -> std::result::Result<RevokedHost, (BusErrorCode, String)>;

    /// Execute a `BusRequest::RemoteCoreRequest` from the local CLI against a remote Node.
    ///
    /// Dropped at an `await` if the client leaves, unless it holds one of its `commitments`.
    async fn handle_remote_core_request(
        &self,
        binding: HostBinding,
        frame: CoreFrame,
        options: RemoteCoreOptions,
        router: Arc<BusRouter>,
        commitments: Commitments,
    ) -> std::result::Result<RemoteCoreAnswer, (BusErrorCode, String)>;
}

/// One registration of a capability. The same capability registered again is another one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    /// Capability name and instance ID.
    key: (CapabilityName, String),
    /// Unique among the registrations of a [`BusRouter`].
    epoch: u64,
}

struct RegisteredCapability {
    epoch: u64,
    descriptor: CapabilityDescriptor,
    route_key: Option<[u8; 32]>,
    notify_tx: mpsc::UnboundedSender<BusResponse>,
}

/// Cached `(relay_url, direct_addrs)` connection hints for a remote peer.
pub type PeerAddrHints = (Option<String>, Vec<String>);

/// Shared state for per-ALPN capability routing, peer authorization, and session tracking.
pub struct BusRouter {
    endpoint: Endpoint,
    identity: Arc<HostIdentity>,
    revision: String,
    stream_bridge: Arc<StreamBridge>,
    /// Dials of each source that ended unauthenticated.
    attempts: Attempts,
    /// QUIC handshakes in progress.
    handshaking: Queue<CancellationToken>,
    /// Incoming `capability-e2e` connections not yet reported as authenticated.
    unauthenticated: Queue<Connection>,
    capabilities: Mutex<HashMap<(CapabilityName, String), RegisteredCapability>>,
    /// Peer roles, capability sessions, and revoked Nodes.
    peers: Peers,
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
            attempts: Attempts::default(),
            handshaking: Queue::new(HANDSHAKING_DIALS_MAX, STALE_DIAL_TIMEOUT),
            unauthenticated: Queue::new(UNAUTHENTICATED_SESSIONS_MAX, SESSION_AUTH_TIMEOUT),
            capabilities: Mutex::new(HashMap::new()),
            peers: Peers::default(),
            peer_hints: Mutex::new(HashMap::new()),
            last_activity: Mutex::new(Instant::now()),
            active_bus_clients: AtomicUsize::new(0),
            next_client_seq: AtomicU64::new(1),
            next_reg_epoch: AtomicU64::new(1),
            next_session_seq: AtomicU64::new(1),
        };
        router.sync_endpoint_alpns(&HashMap::new());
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
        self.peers.lock().sessions.len()
    }

    /// Number of registered `kleya/core/1` sessions.
    #[must_use]
    pub fn core_session_count(&self) -> usize {
        self.peers.lock().core_session_count()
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

    /// Give the peer of an authenticated `kleya/core/1` session its role until the returned
    /// registration is dropped or the peer is revoked, and raise the receive limits of the
    /// connection. `None` for a Node that is revoked.
    #[must_use]
    pub fn register_core_session(
        &self,
        conn: &Connection,
        role: PeerRole,
    ) -> Option<CoreRegistration> {
        let registration = self.peers.register(conn.clone(), role)?;
        raise_receive_limits(conn);
        Some(registration)
    }

    /// Close unauthenticated connections that are past the age limit of their queue at `now`.
    fn prune_unauthenticated(&self, now: tokio::time::Instant) {
        self.attempts.prune(now);
        self.handshaking.prune(now);
        self.unauthenticated.prune(now);
        self.stream_bridge.prune();
    }

    /// Whether `peer` holds the role `controller` now.
    #[must_use]
    pub fn is_controller(&self, peer: &EndpointId) -> bool {
        self.peers.lock().holds_controller(*peer)
    }

    /// Whether `peer` is a revoked Node, whatever other role it holds.
    #[must_use]
    pub fn is_revoked_node(&self, peer: &EndpointId) -> bool {
        self.peers.lock().revoked.contains(peer)
    }

    /// Refuse Nodes that were revoked before this process started.
    pub fn refuse_nodes(&self, revoked: impl IntoIterator<Item = EndpointId>) {
        self.peers.lock().revoked.extend(revoked);
    }

    /// Stop refusing a Node that has been paired again.
    pub fn accept_node(&self, peer: &EndpointId) {
        self.peers.lock().revoked.remove(peer);
    }

    /// Refuse `peer` from now on, close every session with it, whichever side opened it, and
    /// return the number of connections closed.
    pub fn revoke_node(&self, peer: &EndpointId) -> usize {
        let conns = {
            let mut peers = self.peers.lock();
            peers.revoked.insert(*peer);
            peers.take_peer(*peer)
        };
        close_revoked(conns)
    }

    /// End the role of this host's controller and close every session with it, except the
    /// connection `keep`, which the caller still needs for its answer.
    pub fn revoke_controller(&self, peer: &EndpointId, keep: Option<&Connection>) -> usize {
        let mut conns = self.peers.lock().take_peer(*peer);
        conns.retain(|conn| keep.is_none_or(|kept| kept.stable_id() != conn.stable_id()));
        close_revoked(conns)
    }

    /// Tell every capability that serves only the paired controller that this has revoked the
    /// host. Other capabilities may not know the notice, and do not need it.
    pub fn tell_controller_revoked(&self) {
        let map = self
            .capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        for registered in map.values().filter(|it| serves_controller(&it.descriptor)) {
            // One that has left learns it when it registers again.
            let _ = registered.notify_tx.send(BusResponse::ControllerRevoked);
        }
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
    ) -> std::result::Result<Registration, (BusErrorCode, String)> {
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
        let registration = Registration { key, epoch };
        map.insert(
            registration.key.clone(),
            RegisteredCapability {
                epoch,
                descriptor,
                route_key,
                notify_tx,
            },
        );
        self.sync_endpoint_alpns(&map);
        drop(map);
        self.touch_activity();
        Ok(registration)
    }

    /// Unregister a capability instance, whoever has registered it, close its active sessions, and
    /// refresh `Endpoint::set_alpns`.
    pub fn unregister_capability(&self, capability: &CapabilityName, instance: &str) -> bool {
        let key = (capability.clone(), instance.to_owned());
        let found = self.find_capability_with_epoch(capability, instance);
        found.is_some_and(|(epoch, _)| self.end_registration(&Registration { key, epoch }))
    }

    /// Whether nobody has ended `registration`.
    fn is_registered(&self, registration: &Registration) -> bool {
        let (capability, instance) = &registration.key;
        let present = self.find_capability_with_epoch(capability, instance);
        present.is_some_and(|(epoch, _)| epoch == registration.epoch)
    }

    /// End `registration` and close its sessions. A later registration of the same capability
    /// stays, with its sessions. Returns whether this one was still there.
    fn end_registration(&self, registration: &Registration) -> bool {
        let mut map = self
            .capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let present = map.get(&registration.key);
        let is_present = present.is_some_and(|present| present.epoch == registration.epoch);
        if is_present {
            map.remove(&registration.key);
            self.sync_endpoint_alpns(&map);
        }
        drop(map);
        // Also without the registration: its client could still dial after somebody ended it.
        self.close_sessions_for_registration(registration);
        if is_present {
            self.touch_activity();
        }
        is_present
    }

    fn close_sessions_for_registration(&self, registration: &Registration) {
        let owned = |s: &ActiveSession| s.owner_registration.as_ref() == Some(registration);
        let conns = self.peers.lock().take_sessions(owned);
        for conn in conns {
            conn.close(0u32.into(), b"capability unregistered");
        }
    }

    fn close_sessions_for_cli_client(&self, client_id: u64) {
        let owned = |s: &ActiveSession| s.owner_cli_client_id == Some(client_id);
        let conns = self.peers.lock().take_sessions(owned);
        for conn in conns {
            conn.close(0u32.into(), b"cli disconnected");
        }
    }

    /// Serve `kleya/core/1` and the ALPNs of the capabilities in `registered`. The caller holds the
    /// lock of the map. Otherwise two changes at once could leave the endpoint with the older set,
    /// which refuses every dial to a registered capability.
    fn sync_endpoint_alpns(
        &self,
        registered: &HashMap<(CapabilityName, String), RegisteredCapability>,
    ) {
        let mut alpns: BTreeSet<Vec<u8>> = BTreeSet::new();
        alpns.insert(AlpnName::core_v1().as_bytes().to_vec());
        for capability in registered.values() {
            alpns.insert(capability.descriptor.alpn.as_bytes().to_vec());
        }
        assert!(alpns.len() <= registered.len() + 1);
        self.endpoint.set_alpns(alpns.into_iter().collect());
    }

    /// Build a `BusResponse::HostInfo` response for this daemon.
    #[must_use]
    pub fn host_info(&self) -> BusResponse {
        let addr = self.endpoint.addr();
        let relay_url = addr.relay_urls().next().map(ToString::to_string);
        BusResponse::HostInfo {
            relay_url,
            direct_addrs: addr.ip_addrs().map(ToString::to_string).collect(),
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
        owner_registration: Option<Registration>,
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
        if self.peers.lock().refuses(addr.id) {
            return Err(revoked_node());
        }
        self.set_peer_addr_hints(addr.id, relay_url, direct_addrs);
        let conn = dial_alpn(&self.endpoint, addr, &alpn)
            .await
            .map_err(|e| (BusErrorCode::Io, e.to_string()))?;
        let channel_binding =
            export_channel_binding(&conn).map_err(|e| (BusErrorCode::Io, e.to_string()))?;
        let session_id = self.allocate_session_id();
        self.touch_activity();
        let session = ActiveSession {
            conn: conn.clone(),
            pending_outbound_route_key: rk_bytes,
            next_stream_id: 1,
            owner_registration,
            owner_cli_client_id,
            unauthenticated: None,
            relays: CancellationToken::new(),
        };
        let relays = session.relays.clone();
        // The Node may have been revoked during the dial. This host accepts only the outcome of
        // its own dial here, so the policy of the capability is that of the remote host.
        let Ok(verified_peer_pqc) =
            self.admit_session(&session_id, session, CapabilityAuthPolicy::CapabilityE2e)
        else {
            conn.close(UNAUTHORIZED_CLOSE_CODE.into(), b"revoked");
            return Err(revoked_node());
        };

        self.spawn_inbound_stream_acceptors(session_id.clone(), conn, relays, owner_notify);

        Ok(BusResponse::SessionOpened {
            session_id,
            peer,
            channel_binding,
            verified_peer_pqc,
        })
    }

    /// Insert a capability session if its peer is admitted, and return the digest pinned for a
    /// peer that is this host's Node. The check and the insertion happen under one lock.
    fn admit_session(
        &self,
        session_id: &str,
        session: ActiveSession,
        policy: CapabilityAuthPolicy,
    ) -> std::result::Result<Option<Blake3Digest>, NotAdmitted> {
        let peer = session.conn.remote_id();
        let mut peers = self.peers.lock();
        if !peers.admits(peer, policy) {
            return Err(NotAdmitted);
        }
        let replaced = peers.sessions.insert(session_id.to_owned(), session);
        assert!(replaced.is_none());
        Ok(peers.node_pqc(peer))
    }

    /// Open a new bidirectional or unidirectional stream on an active session and return
    /// a [`BusResponse::StreamReady`] carrying a single-use [`kleya_ipc::StreamClaimToken`].
    pub async fn open_stream(
        &self,
        session_id: &str,
        direction: StreamDirection,
        role: Option<u8>,
    ) -> std::result::Result<BusResponse, (BusErrorCode, String)> {
        let (conn, stream_id, relays) = {
            let mut peers = self.peers.lock();
            let Some(session) = peers.sessions.get_mut(session_id) else {
                return Err((
                    BusErrorCode::NotFound,
                    format!("unknown session {session_id}"),
                ));
            };
            let id = session.next_stream_id;
            session.next_stream_id += 1;
            (session.conn.clone(), id, session.relays.clone())
        };

        let bridged = match direction {
            StreamDirection::Bi => {
                let (mut tx, rx) = conn
                    .open_bi()
                    .await
                    .map_err(|e| (BusErrorCode::Io, e.to_string()))?;
                // Taken only now: a client that leaves while no stream opens must not take the
                // key with it, which the first stream of the session has to carry.
                if let Some(rk) = self.take_route_key(session_id) {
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
            .register(bridged, relays)
            .map_err(|e| (BusErrorCode::Io, e.to_string()))?;

        Ok(BusResponse::StreamReady {
            session_id: session_id.to_owned(),
            stream_id,
            direction,
            role,
            claim_token,
        })
    }

    fn take_route_key(&self, session_id: &str) -> Option<[u8; 32]> {
        let mut peers = self.peers.lock();
        let session = peers.sessions.get_mut(session_id)?;
        session.pending_outbound_route_key.take()
    }

    /// Close an active session by ID.
    pub fn close_session(&self, session_id: &str) -> bool {
        let removed = self.peers.lock().sessions.remove(session_id);
        if let Some(session) = removed {
            session.conn.close(0u32.into(), b"closed");
            true
        } else {
            false
        }
    }

    /// Raise the receive limits of a session whose peer the capability has authenticated.
    /// Repeating it, or calling it for a session with raised limits, changes nothing.
    fn authenticate_session(
        &self,
        session_id: &str,
    ) -> std::result::Result<(), (BusErrorCode, String)> {
        let mut peers = self.peers.lock();
        let session = peers.sessions.get_mut(session_id);
        let live = session.filter(|s| s.conn.close_reason().is_none());
        let unknown = || {
            let reason = format!("unknown session {session_id}");
            (BusErrorCode::NotFound, reason)
        };
        let session = live.ok_or_else(unknown)?;
        if let Some(unauthenticated) = session.unauthenticated.take() {
            if !unauthenticated.authenticated() {
                return Err(unknown());
            }
            raise_receive_limits(&session.conn);
        }
        assert!(session.unauthenticated.is_none());
        Ok(())
    }

    fn allocate_session_id(&self) -> String {
        let seq = self.next_session_seq.fetch_add(1, Ordering::Relaxed);
        let rand_suffix =
            random_32().map_or_else(|_| "0000000000000000".into(), |b| hex::encode(&b[..8]));
        format!("sess-{seq}-{rand_suffix}")
    }

    /// Decide on one incoming dial without waiting: ask for address validation, or complete the
    /// QUIC handshake and route the connection in a task of its own.
    fn accept_dial(
        self: &Arc<Self>,
        incoming: Incoming,
        core_handler: Option<Arc<dyn CoreSessionHandler>>,
    ) {
        let Some((source, admitted)) = admit_or_retry(incoming) else {
            return;
        };
        if !self.attempts.admits(&source, tokio::time::Instant::now()) {
            admitted.ignore();
            return;
        }
        let attempt = self.attempts.begin(source.clone());
        let stop = CancellationToken::new();
        let place = self.handshaking.enter(source.clone(), stop.clone());
        let router = Arc::clone(self);
        tokio::spawn(async move {
            let connected = tokio::select! {
                biased;
                connected = admitted.into_future() => connected,
                () = stop.cancelled() => return,
            };
            let Ok(conn) = connected else {
                return;
            };
            if place.leave() {
                router
                    .route_connection(source, attempt, conn, core_handler)
                    .await;
            } else {
                conn.close(UNAUTHORIZED_CLOSE_CODE.into(), b"dropped");
            }
        });
    }

    /// Route one new QUIC connection by ALPN, auth policy, and optional `route_key`.
    async fn route_connection(
        self: &Arc<Self>,
        source: Source,
        attempt: Attempt,
        conn: Connection,
        core_handler: Option<Arc<dyn CoreSessionHandler>>,
    ) {
        let alpn = conn.alpn().to_vec();
        if alpn != AlpnName::core_v1().as_bytes() {
            self.route_capability_connection(source, attempt, conn, &alpn)
                .await;
        } else if let Some(handler) = core_handler {
            // Parked and held sessions make these few, so every one of them counts.
            drop(attempt);
            handler
                .handle_incoming_core(source, conn, Arc::clone(self))
                .await;
        }
    }

    /// Read the `route_key` that opens the first stream of `conn` and find its registrant.
    async fn resolve_multiplexed_target(&self, conn: &Connection, alpn: &[u8]) -> Option<Target> {
        let mut route_key = [0u8; 32];
        let opening = tokio::time::timeout(ROUTE_KEY_READ_TIMEOUT, async {
            let (tx, mut rx) = conn.accept_bi().await.ok()?;
            rx.read_exact(&mut route_key).await.ok()?;
            Some((tx, rx))
        });
        let Ok(Some(opening)) = opening.await else {
            conn.close(UNKNOWN_ROUTE_CLOSE_CODE.into(), b"missing route_key");
            return None;
        };
        let target = {
            let map = self
                .capabilities
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            map.iter()
                .find(|(_, r)| {
                    r.descriptor.alpn.as_bytes() == alpn && r.route_key == Some(route_key)
                })
                .map(|(key, r)| Target::new(key, r, Some(opening)))
        };
        if target.is_none() {
            conn.close(UNKNOWN_ROUTE_CLOSE_CODE.into(), b"unknown route_key");
        }
        target
    }

    /// Find the capability that an incoming connection is for. A connection whose peer the
    /// capability must authenticate has a place in the queue for as long as it is `Target::place`.
    async fn resolve_capability_target(
        &self,
        source: Source,
        conn: &Connection,
        alpn: &[u8],
    ) -> Option<Target> {
        let (single, all_paired_only) = {
            let map = self
                .capabilities
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let on_alpn = || {
                map.iter()
                    .filter(|(_, r)| r.descriptor.alpn.as_bytes() == alpn)
            };
            if on_alpn().next().is_none() {
                conn.close(UNKNOWN_ROUTE_CLOSE_CODE.into(), b"unregistered alpn");
                return None;
            }
            let paired = CapabilityAuthPolicy::PairedControllerOnly;
            let single = on_alpn().find(|(_, r)| r.route_key.is_none());
            (
                single.map(|(key, r)| Target::new(key, r, None)),
                on_alpn().all(|(_, r)| r.descriptor.auth_policy == paired),
            )
        };
        if all_paired_only && !self.is_controller(&conn.remote_id()) {
            conn.close(
                UNAUTHORIZED_CLOSE_CODE.into(),
                b"paired controller required",
            );
            return None;
        }
        let place = (!all_paired_only).then(|| self.unauthenticated.enter(source, conn.clone()));
        let target = match single {
            Some(target) => target,
            None => self.resolve_multiplexed_target(conn, alpn).await?,
        };
        Some(Target { place, ..target })
    }

    async fn route_capability_connection(
        self: &Arc<Self>,
        source: Source,
        attempt: Attempt,
        conn: Connection,
        alpn: &[u8],
    ) {
        if self.peers.lock().refuses(conn.remote_id()) {
            conn.close(UNAUTHORIZED_CLOSE_CODE.into(), b"revoked");
            return;
        }
        let Some(target) = self.resolve_capability_target(source, &conn, alpn).await else {
            return;
        };
        let Ok(channel_binding) = export_channel_binding(&conn) else {
            conn.close(1u32.into(), b"channel binding failed");
            return;
        };
        let session_id = self.allocate_session_id();
        self.touch_activity();
        let by_capability = target.policy == CapabilityAuthPolicy::CapabilityE2e;
        assert!(!by_capability || target.place.is_some());
        let relays = CancellationToken::new();
        let (unauthenticated, attempt) = match target.place.filter(|_| by_capability) {
            Some(place) => (Some(Unauthenticated::new(place, attempt, &relays)), None),
            None => (None, Some(attempt)),
        };
        let session = ActiveSession {
            conn: conn.clone(),
            pending_outbound_route_key: None,
            next_stream_id: 1,
            owner_registration: Some(target.registration),
            owner_cli_client_id: None,
            unauthenticated,
            relays: relays.clone(),
        };
        // Enforce the policy and any revocation BEFORE notifying the capability!
        let Ok(verified_peer_pqc) = self.admit_session(&session_id, session, target.policy) else {
            let reason: &[u8] = match target.policy {
                CapabilityAuthPolicy::PairedControllerOnly => b"paired controller required",
                CapabilityAuthPolicy::CapabilityE2e => b"revoked",
            };
            conn.close(UNAUTHORIZED_CLOSE_CODE.into(), reason);
            return;
        };
        if let Some(attempt) = attempt {
            attempt.succeed();
            raise_receive_limits(&conn);
        }
        let opened = BusResponse::SessionOpened {
            session_id: session_id.clone(),
            peer: IrohEndpointId::from_bytes(conn.remote_id().as_bytes()),
            channel_binding,
            verified_peer_pqc,
        };
        let stream = target.opening.map(|(tx, rx)| BridgedStream::Bi(tx, rx));
        self.announce_session(session_id, conn, opened, stream, relays, target.notify_tx);
    }

    /// Tell a capability about a new session and, from then on, about each stream of its peer.
    fn announce_session(
        self: &Arc<Self>,
        session_id: String,
        conn: Connection,
        opened: BusResponse,
        opening: Option<BridgedStream>,
        relays: CancellationToken,
        notify_tx: mpsc::UnboundedSender<BusResponse>,
    ) {
        if notify_tx.send(opened).is_err() {
            self.close_session(&session_id);
            return;
        }
        // If a route_key prefix was consumed from the first bi stream, deliver it immediately
        // as stream_id 0 without leaking the 32-byte route_key into the capability stream.
        if let Some(stream) = opening {
            if let Ok(claim_token) = self.stream_bridge.register(stream, relays.clone()) {
                let _ = notify_tx.send(BusResponse::StreamReady {
                    session_id: session_id.clone(),
                    stream_id: 0,
                    direction: StreamDirection::Bi,
                    role: None,
                    claim_token,
                });
            }
        }
        self.spawn_inbound_stream_acceptors(session_id, conn, relays, notify_tx);
    }

    fn spawn_inbound_stream_acceptors(
        self: &Arc<Self>,
        session_id: String,
        conn: Connection,
        relays: CancellationToken,
        notify_tx: mpsc::UnboundedSender<BusResponse>,
    ) {
        let router = Arc::clone(self);
        let bi_relays = relays.clone();
        let bi_conn = conn.clone();
        let bi_sess = session_id.clone();
        let bi_tx = notify_tx.clone();
        tokio::spawn(async move {
            let mut stream_seq: u64 = 1;
            while let Ok((tx, rx)) = bi_conn.accept_bi().await {
                let stream = BridgedStream::Bi(tx, rx);
                let Ok(claim_token) = router.stream_bridge.register(stream, bi_relays.clone())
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
                    .register(BridgedStream::UniRecv(rx), relays.clone())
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

/// The capability that an incoming connection is for.
struct Target {
    registration: Registration,
    policy: CapabilityAuthPolicy,
    notify_tx: mpsc::UnboundedSender<BusResponse>,
    /// First stream of the connection, if its `route_key` has been read from it.
    opening: Option<(SendStream, RecvStream)>,
    /// Place in the queue of unauthenticated connections.
    place: Option<Place<Connection>>,
}

impl Target {
    fn new(
        key: &(CapabilityName, String),
        registered: &RegisteredCapability,
        opening: Option<(SendStream, RecvStream)>,
    ) -> Self {
        Self {
            registration: Registration {
                key: key.clone(),
                epoch: registered.epoch,
            },
            policy: registered.descriptor.auth_policy,
            notify_tx: registered.notify_tx.clone(),
            opening,
            place: None,
        }
    }
}

/// The peer of a new capability session may not have it.
#[derive(Debug)]
struct NotAdmitted;

/// Close the connections of a revoked peer and count those that were still open.
fn close_revoked(conns: Vec<Connection>) -> usize {
    let total = conns.len();
    let mut closed = 0;
    for conn in conns {
        if conn.close_reason().is_none() {
            conn.close(UNAUTHORIZED_CLOSE_CODE.into(), b"revoked");
            closed += 1;
        }
    }
    assert!(closed <= total);
    closed
}

fn revoked_node() -> (BusErrorCode, String) {
    let reason = "the Node has been revoked on this host";
    (BusErrorCode::Unauthorized, reason.into())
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
    /// until `cancel` is triggered. The endpoint must stay open until then.
    pub async fn run(self, cancel: CancellationToken) -> Result<()> {
        let streams_task = serve_streams(
            Arc::clone(&self.streams_listener),
            Arc::clone(self.router.stream_bridge()),
            cancel.clone(),
        );
        tokio::try_join!(
            streams_task,
            self.serve_dials(&cancel),
            self.serve_clients(&cancel),
            self.prune_unauthenticated(&cancel),
        )?;
        Ok(())
    }

    async fn serve_dials(&self, cancel: &CancellationToken) -> Result<()> {
        loop {
            let incoming = tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                next = self.router.endpoint().accept() => next,
            };
            let Some(incoming) = incoming else {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                // Without its endpoint this process would look healthy but be unreachable.
                return Err(failure("the network endpoint closed unexpectedly"));
            };
            self.router.accept_dial(incoming, self.core_handler.clone());
        }
    }

    async fn serve_clients(&self, cancel: &CancellationToken) -> Result<()> {
        loop {
            let stream = tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                stream = self.control_listener.accept() => stream,
            };
            let router = Arc::clone(&self.router);
            tokio::spawn(handle_bus_client(stream, router, self.core_handler.clone()));
        }
    }

    /// Close unauthenticated connections at their age limit, also when no other dial arrives.
    async fn prune_unauthenticated(&self, cancel: &CancellationToken) -> Result<()> {
        loop {
            tokio::select! {
                () = cancel.cancelled() => return Ok(()),
                () = tokio::time::sleep(PRUNE_INTERVAL) => {}
            }
            let now = tokio::time::Instant::now();
            self.router.prune_unauthenticated(now);
            if let Some(handler) = &self.core_handler {
                handler.prune_incoming_core(now);
            }
        }
    }
}

/// Whether only the paired controller of this host reaches the capability.
fn serves_controller(descriptor: &CapabilityDescriptor) -> bool {
    descriptor.auth_policy == CapabilityAuthPolicy::PairedControllerOnly
}

fn handle_register_request(
    descriptor: CapabilityDescriptor,
    client_kind: BusClientKind,
    router: &BusRouter,
    notify_tx: &mpsc::UnboundedSender<BusResponse>,
    owned: &mut Vec<Registration>,
) -> BusResponse {
    if client_kind != BusClientKind::Capability {
        return BusResponse::Error {
            code: BusErrorCode::Unauthorized,
            reason: "only capability clients may register capabilities".into(),
        };
    }
    match router.register_capability(descriptor, notify_tx.clone()) {
        Ok(registration) => {
            owned.push(registration);
            BusResponse::Ok
        }
        Err((code, reason)) => BusResponse::Error { code, reason },
    }
}

/// One client of the bus, and what its requests need.
struct BusClientPeer {
    id: u64,
    kind: BusClientKind,
    router: Arc<BusRouter>,
    core_handler: Option<Arc<dyn CoreSessionHandler>>,
    notify_tx: mpsc::UnboundedSender<BusResponse>,
}

impl BusClientPeer {
    /// Carry out one request. If the client leaves, this is dropped at an `await` that comes
    /// while none of `commitments` is held. Every request says in
    /// `03-capability-bus-ipc.md` ("Clients that leave") which of its parts these are.
    async fn dispatch(
        &self,
        req: BusRequest,
        owned: &mut Vec<Registration>,
        commitments: &Commitments,
    ) -> BusResponse {
        self.router.touch_activity();
        if let Err(e) = req.validate() {
            return BusResponse::Error {
                code: BusErrorCode::Invalid,
                reason: e.to_string(),
            };
        }
        match req {
            BusRequest::DialPeer { .. } => {
                // One that has ended stays in the list until the client leaves. A session that
                // belonged to it would outlast the end of the present one.
                let present = owned.iter().find(|it| self.router.is_registered(it));
                let registration = present.or(owned.last()).cloned();
                self.dial_peer(req, registration).await
            }
            BusRequest::OpenStream {
                session_id,
                direction,
                role,
            } => self
                .router
                .open_stream(&session_id, direction, role)
                .await
                .unwrap_or_else(|(code, reason)| BusResponse::Error { code, reason }),
            BusRequest::RemoteCoreRequest {
                binding,
                frame,
                options,
            } => {
                let handler = self.core_handler.as_ref();
                let request = (*binding, frame, *options);
                handle_remote_core_bus_request(request, &self.router, handler, commitments).await
            }
            BusRequest::RevokeHost { binding } => {
                let _whole = commitments.begin();
                let handler = self.core_handler.as_ref();
                handle_revoke_host_bus_request(*binding, &self.router, handler).await
            }
            local => self.dispatch_local(local, owned),
        }
    }

    /// Carry out a request that waits for nothing.
    fn dispatch_local(&self, req: BusRequest, owned: &mut Vec<Registration>) -> BusResponse {
        let router = &self.router;
        let found = |is_found: bool, reason: String| {
            let code = BusErrorCode::NotFound;
            if is_found {
                BusResponse::Ok
            } else {
                BusResponse::Error { code, reason }
            }
        };
        match req {
            BusRequest::RegisterCapability { descriptor } => {
                handle_register_request(descriptor, self.kind, router, &self.notify_tx, owned)
            }
            BusRequest::UnregisterCapability {
                capability,
                instance,
            } => {
                let removed = router.unregister_capability(&capability, &instance);
                let reason = format!("capability {capability}/{instance} not registered");
                found(removed, reason)
            }
            BusRequest::ListCapabilities => BusResponse::Capabilities {
                capabilities: router.list_capabilities(),
            },
            BusRequest::HostInfo => router.host_info(),
            BusRequest::CloseSession { session_id } => {
                let closed = router.close_session(&session_id);
                found(closed, format!("unknown session {session_id}"))
            }
            BusRequest::SessionAuthenticated { session_id } => {
                handle_session_authenticated(&session_id, self.kind, router)
            }
            BusRequest::DialPeer { .. }
            | BusRequest::OpenStream { .. }
            | BusRequest::RemoteCoreRequest { .. }
            | BusRequest::RevokeHost { .. } => BusResponse::Error {
                code: BusErrorCode::Invalid,
                reason: "not a local request".into(),
            },
        }
    }

    async fn dial_peer(
        &self,
        req: BusRequest,
        owner_registration: Option<Registration>,
    ) -> BusResponse {
        let BusRequest::DialPeer {
            peer,
            alpn,
            route_key,
            relay_url,
            direct_addrs,
        } = req
        else {
            let reason = "not a dial".into();
            let code = BusErrorCode::Invalid;
            return BusResponse::Error { code, reason };
        };
        let owner_client = (self.kind == BusClientKind::Cli).then_some(self.id);
        self.router
            .dial_peer(
                peer,
                alpn,
                route_key,
                relay_url,
                direct_addrs,
                self.notify_tx.clone(),
                owner_client,
                owner_registration,
            )
            .await
            .unwrap_or_else(|(code, reason)| BusResponse::Error { code, reason })
    }

    /// Carry out the requests of the client, one after another, until it has left and no request
    /// of it is unread, or until `kleyad` gives it up because it does not read its answers.
    async fn serve(&self, reader: &mut OwnedReadHalf, owned: &mut Vec<Registration>) {
        loop {
            let req = tokio::select! {
                req = read_frame::<_, BusRequest>(reader) => req,
                () = self.notify_tx.closed() => break,
            };
            let Ok(req) = req else {
                break;
            };
            let registers_for_controller = matches!(
                &req,
                BusRequest::RegisterCapability { descriptor } if serves_controller(descriptor)
            );
            let commitments = Commitments::default();
            let request = self.dispatch(req, owned, &commitments);
            // What the client sent before it left can still be a revocation, so its requests are
            // read to the end.
            let reply = match attend(request, &commitments, departed(reader.as_ref())).await {
                Attended::Answered(reply) => reply,
                Attended::Unheard(BusResponse::SessionOpened { session_id, .. }) => {
                    // A session that nobody has heard of would stay open for ever.
                    self.router.close_session(&session_id);
                    continue;
                }
                Attended::Unheard(_) | Attended::Dropped => continue,
            };
            let is_registered = registers_for_controller && reply == BusResponse::Ok;
            if self.notify_tx.send(reply).is_err() {
                break;
            }
            // Behind the reply, for which the client waits. It can have been stopped when the
            // revocation came.
            let handler = self.core_handler.as_ref();
            if is_registered && handler.is_some_and(|it| it.is_controller_revoked()) {
                let _ = self.notify_tx.send(BusResponse::ControllerRevoked);
            }
        }
    }
}

fn handle_session_authenticated(
    session_id: &str,
    client_kind: BusClientKind,
    router: &BusRouter,
) -> BusResponse {
    if client_kind != BusClientKind::Capability {
        return BusResponse::Error {
            code: BusErrorCode::Unauthorized,
            reason: "only capability clients may report a session as authenticated".into(),
        };
    }
    router.authenticate_session(session_id).map_or_else(
        |(code, reason)| BusResponse::Error { code, reason },
        |()| BusResponse::Ok,
    )
}

async fn handle_revoke_host_bus_request(
    binding: HostBinding,
    router: &Arc<BusRouter>,
    core_handler: Option<&Arc<dyn CoreSessionHandler>>,
) -> BusResponse {
    let Some(handler) = core_handler else {
        return BusResponse::Error {
            code: BusErrorCode::NotFound,
            reason: "revocation handler unavailable".into(),
        };
    };
    handler
        .handle_revoke_host(binding, Arc::clone(router))
        .await
        .map_or_else(
            |(code, reason)| BusResponse::Error { code, reason },
            |revoked| BusResponse::HostRevoked {
                binding: Box::new(revoked.binding),
                closed_sessions: revoked.closed_sessions,
            },
        )
}

async fn handle_remote_core_bus_request(
    (binding, frame, options): (HostBinding, CoreFrame, RemoteCoreOptions),
    router: &Arc<BusRouter>,
    core_handler: Option<&Arc<dyn CoreSessionHandler>>,
    commitments: &Commitments,
) -> BusResponse {
    let (router, commitments) = (Arc::clone(router), commitments.clone());
    match core_handler {
        Some(handler) => handler
            .handle_remote_core_request(binding, frame, options, router, commitments)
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

/// Write what `kleyad` has to say to a client until the client leaves or stops reading.
///
/// Each dial of a stranger can add notifications, so the backlog of a client that does not read
/// must end: the caller ends the client once `outbox` is dropped.
async fn write_responses(
    mut writer: tokio::net::unix::OwnedWriteHalf,
    mut outbox: mpsc::UnboundedReceiver<BusResponse>,
) {
    while let Some(response) = outbox.recv().await {
        let write = write_frame(&mut writer, &response);
        match tokio::time::timeout(BUS_WRITE_TIMEOUT, write).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return,
            Err(_) => {
                tracing::warn!("a local client has stopped reading; closing its connection");
                return;
            }
        }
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

    let (notify_tx, notify_rx) = mpsc::unbounded_channel::<BusResponse>();
    let writer_task = tokio::spawn(write_responses(writer, notify_rx));
    let client = BusClientPeer {
        id: client_id,
        kind: hello.client_kind,
        router: Arc::clone(&router),
        core_handler,
        notify_tx,
    };
    let mut owned: Vec<Registration> = Vec::new();
    client.serve(&mut reader, &mut owned).await;

    // Kernel EOF cleanup: immediately end the registrations and close the CLI sessions of this connection.
    // Somebody can have ended them before, and the next daemon can have registered since.
    for registration in &owned {
        router.end_registration(registration);
    }
    if hello.client_kind == BusClientKind::Cli {
        router.close_sessions_for_cli_client(client_id);
    }
    router.active_bus_clients.fetch_sub(1, Ordering::Relaxed);
    router.touch_activity();
    drop(client);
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
    use kleya_core::Error;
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

    /// Hands every incoming `kleya/core/1` connection to a test.
    struct CoreConns(mpsc::UnboundedSender<Connection>);

    #[async_trait]
    impl CoreSessionHandler for CoreConns {
        async fn handle_incoming_core(&self, _: Source, conn: Connection, _: Arc<BusRouter>) {
            let _ = self.0.send(conn);
        }

        fn prune_incoming_core(&self, _: tokio::time::Instant) {}

        async fn handle_revoke_host(
            &self,
            _: HostBinding,
            _: Arc<BusRouter>,
        ) -> std::result::Result<RevokedHost, (BusErrorCode, String)> {
            Err((BusErrorCode::Invalid, "not under test".into()))
        }

        async fn handle_remote_core_request(
            &self,
            _: HostBinding,
            _: CoreFrame,
            _: RemoteCoreOptions,
            _: Arc<BusRouter>,
            _: Commitments,
        ) -> std::result::Result<RemoteCoreAnswer, (BusErrorCode, String)> {
            Err((BusErrorCode::Invalid, "not under test".into()))
        }
    }

    const ANSWER_LIMIT: Duration = Duration::from_secs(5);
    const SILENCE: Duration = Duration::from_millis(200);

    /// One host with a bus, whose incoming `kleya/core/1` connections go to the test.
    struct Host {
        router: Arc<BusRouter>,
        incoming: mpsc::UnboundedReceiver<Connection>,
        cancel: CancellationToken,
        serving: tokio::task::JoinHandle<Result<()>>,
        run: tempfile::TempDir,
    }

    impl Host {
        async fn start() -> Result<Self> {
            let run = tempfile::tempdir_in("/tmp")?;
            let id = Arc::new(HostIdentity::generate_ephemeral()?);
            let alpns = vec![AlpnName::core_v1().as_bytes().to_vec()];
            let ep = bind_endpoint(id.transport.clone(), alpns, true).await?;
            let router = Arc::new(BusRouter::new(ep, id, "testrev".into()));
            let (sender, incoming) = mpsc::unbounded_channel();
            let handler: Arc<dyn CoreSessionHandler> = Arc::new(CoreConns(sender));
            let server =
                BusServer::bind(&run.path().join("run"), Arc::clone(&router), Some(handler))?;
            let cancel = CancellationToken::new();
            let serving = tokio::spawn(server.run(cancel.clone()));
            Ok(Self {
                router,
                incoming,
                cancel,
                serving,
                run,
            })
        }

        fn peer(&self) -> EndpointId {
            self.router.identity().iroh_id()
        }

        /// Register a capability and return what the router tells it.
        fn register(
            &self,
            name: &str,
            instance: &str,
            route_key: Option<Blake3Digest>,
        ) -> Result<mpsc::UnboundedReceiver<BusResponse>> {
            let nodes = name == "nodes";
            let descriptor = CapabilityDescriptor {
                capability: CapabilityName::new(name)?,
                instance: instance.into(),
                alpn: if nodes {
                    AlpnName::node_v1()
                } else {
                    AlpnName::space_v1()
                },
                route_key,
                auth_policy: if nodes {
                    CapabilityAuthPolicy::PairedControllerOnly
                } else {
                    CapabilityAuthPolicy::CapabilityE2e
                },
                control_socket: format!("/tmp/{instance}.sock"),
                revision: "testrev".into(),
                ipc_version: IpcVersion::V1,
            };
            let (sender, heard) = mpsc::unbounded_channel();
            let registered = self.router.register_capability(descriptor, sender);
            registered.map_err(|(_, reason)| Error::Io(std::io::Error::other(reason)))?;
            Ok(heard)
        }

        async fn dial(&self, to: &Host, alpn: &AlpnName) -> Result<Connection> {
            let addr = to.router.endpoint().addr();
            crate::transport::dial_alpn(self.router.endpoint(), addr, alpn).await
        }

        /// Open a `kleya/core/1` connection to `to` and return both ends.
        async fn core_pair(&self, to: &mut Host) -> Result<(Connection, Connection)> {
            let dialed = self.dial(to, &AlpnName::core_v1()).await?;
            let accepted = tokio::time::timeout(ANSWER_LIMIT, to.incoming.recv()).await;
            Ok((dialed, accepted.unwrap().unwrap()))
        }

        async fn dial_peer(
            &self,
            to: &Host,
            alpn: AlpnName,
        ) -> std::result::Result<BusResponse, BusErrorCode> {
            let (notify, _) = mpsc::unbounded_channel();
            let sockets = to.router.endpoint().bound_sockets();
            let ipv4 = sockets.iter().filter(|s| s.is_ipv4());
            let addrs = ipv4.map(|s| format!("127.0.0.1:{}", s.port())).collect();
            let id = to.router.identity().endpoint_id();
            let dialed = self
                .router
                .dial_peer(id, alpn, None, None, addrs, notify, None, None);
            dialed.await.map_err(|(code, _)| code)
        }

        async fn stop(self) {
            self.cancel.cancel();
            let _ = self.serving.await;
            close_endpoint(self.router.endpoint()).await;
        }
    }

    /// Whether `peer` is admitted to the capability behind `heard`. A refusal must close the
    /// connection with code 4 and tell the capability nothing.
    async fn admitted(
        peer: &Host,
        host: &Host,
        alpn: &AlpnName,
        route_key: Option<&Blake3Digest>,
        heard: &mut mpsc::UnboundedReceiver<BusResponse>,
    ) -> Result<bool> {
        let conn = peer.dial(host, alpn).await?;
        let mut opening = None;
        if let Some(key) = route_key {
            if let Ok((mut tx, rx)) = conn.open_bi().await {
                let _ = tx.write_all(&key.to_bytes()?).await;
                opening = Some((tx, rx));
            }
        }
        let outcome = tokio::select! {
            told = heard.recv() => Ok(told.unwrap()),
            closed = conn.closed() => Err(closed),
            () = tokio::time::sleep(ANSWER_LIMIT) => unreachable!("neither admitted nor refused"),
        };
        drop(opening);
        match outcome {
            Ok(BusResponse::SessionOpened {
                verified_peer_pqc, ..
            }) => {
                let pinned = host.router.peers.lock().node_pqc(peer.peer());
                assert_eq!(verified_peer_pqc, pinned);
                conn.close(0u32.into(), b"done");
                // Skip what else the capability hears about this session.
                while tokio::time::timeout(SILENCE, heard.recv()).await.is_ok() {}
                Ok(true)
            }
            Ok(other) => unreachable!("unexpected message {other:?}"),
            Err(iroh::endpoint::ConnectionError::ApplicationClosed(close)) => {
                assert_eq!(close.error_code, UNAUTHORIZED_CLOSE_CODE.into());
                let told = tokio::time::timeout(SILENCE, heard.recv()).await;
                assert!(told.is_err(), "the capability heard {told:?}");
                Ok(false)
            }
            Err(other) => unreachable!("unexpected close {other:?}"),
        }
    }

    #[tokio::test]
    async fn paired_controller_only_rejects_unpaired_peer_and_admits_only_a_controller(
    ) -> Result<()> {
        let keys = [1, 2].map(|k| Blake3Digest::from_bytes(&[k; 32]));
        for route_key in [None, Some(&keys[0])] {
            let mut host = Host::start().await?;
            let peer = Host::start().await?;
            let node = AlpnName::node_v1();
            let mut heard = host.register("nodes", "default", route_key.cloned())?;
            // With a second instance the router cannot tell which one is meant from the ALPN.
            let _second = route_key
                .map(|_| host.register("nodes", "second", Some(keys[1].clone())))
                .transpose()?;
            assert!(!admitted(&peer, &host, &node, route_key, &mut heard).await?);

            // The role of a Node that this host controls is not enough.
            let (_far, conn) = peer.core_pair(&mut host).await?;
            let pqc = peer.router.identity().pqc_digest();
            let as_node = host
                .router
                .register_core_session(&conn, PeerRole::Node { pqc })
                .unwrap();
            assert!(!admitted(&peer, &host, &node, route_key, &mut heard).await?);

            // With both roles, access lasts as long as the controller session.
            let (_far, conn) = peer.core_pair(&mut host).await?;
            let role = host
                .router
                .register_core_session(&conn, PeerRole::Controller)
                .unwrap();
            assert!(admitted(&peer, &host, &node, route_key, &mut heard).await?);
            drop(role);
            assert!(!admitted(&peer, &host, &node, route_key, &mut heard).await?);
            assert!(as_node.is_active());

            // A registered session whose connection has closed grants nothing.
            let role = host
                .router
                .register_core_session(&conn, PeerRole::Controller)
                .unwrap();
            conn.close(0u32.into(), b"gone");
            assert!(role.is_active());
            assert!(!admitted(&peer, &host, &node, route_key, &mut heard).await?);
            host.stop().await;
            peer.stop().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn controller_is_admitted_with_and_without_a_route_key() -> Result<()> {
        let keys = [1, 2].map(|k| Blake3Digest::from_bytes(&[k; 32]));
        for route_key in [None, Some(&keys[0])] {
            let mut host = Host::start().await?;
            let peer = Host::start().await?;
            let mut heard = host.register("nodes", "default", route_key.cloned())?;
            let _second = route_key
                .map(|_| host.register("nodes", "second", Some(keys[1].clone())))
                .transpose()?;
            let (_far, first) = peer.core_pair(&mut host).await?;
            let (_far, second) = peer.core_pair(&mut host).await?;
            let router = &host.router;
            let kept = router.register_core_session(&first, PeerRole::Controller);
            let ended = router.register_core_session(&second, PeerRole::Controller);
            // The end of one session leaves the role of the other.
            drop(ended);
            assert!(kept.is_some());
            let node = AlpnName::node_v1();
            assert!(admitted(&peer, &host, &node, route_key, &mut heard).await?);
            host.stop().await;
            peer.stop().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn revoked_node_is_refused_everywhere_unless_it_is_the_controller() -> Result<()> {
        let mut host = Host::start().await?;
        let peer = Host::start().await?;
        let other = Host::start().await?;
        let space = AlpnName::space_v1();
        let mut heard = host.register("spaces", "demo", None)?;
        let _far = peer.register("spaces", "demo", None)?;
        assert!(admitted(&peer, &host, &space, None, &mut heard).await?);

        host.router.refuse_nodes([peer.peer()]);
        assert!(host.router.is_revoked_node(&peer.peer()));
        assert!(!admitted(&peer, &host, &space, None, &mut heard).await?);
        let refused = host.dial_peer(&peer, space.clone()).await;
        assert_eq!(refused.unwrap_err(), BusErrorCode::Unauthorized);
        assert!(admitted(&other, &host, &space, None, &mut heard).await?);

        let (_far, conn) = peer.core_pair(&mut host).await?;
        let pqc = peer.router.identity().pqc_digest();
        let as_node = PeerRole::Node { pqc };
        assert!(host.router.register_core_session(&conn, as_node).is_none());
        let role = host
            .router
            .register_core_session(&conn, PeerRole::Controller);
        assert!(role.is_some());
        assert!(admitted(&peer, &host, &space, None, &mut heard).await?);
        assert!(host.dial_peer(&peer, space.clone()).await.is_ok());
        drop(role);
        assert!(!admitted(&peer, &host, &space, None, &mut heard).await?);

        host.router.accept_node(&peer.peer());
        assert!(admitted(&peer, &host, &space, None, &mut heard).await?);
        for stopped in [host, peer, other] {
            stopped.stop().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn revoking_a_node_closes_every_kind_of_session_with_it_and_no_other() -> Result<()> {
        let mut host = Host::start().await?;
        let peer = Host::start().await?;
        let other = Host::start().await?;
        let space = AlpnName::space_v1();
        let mut heard = host.register("spaces", "demo", None)?;
        let _peer_hears = peer.register("spaces", "demo", None)?;

        let mut conns = Vec::new();
        for from in [&peer, &other] {
            conns.push(from.dial(&host, &space).await?);
            assert!(matches!(
                heard.recv().await,
                Some(BusResponse::SessionOpened { .. })
            ));
        }
        let mut roles = Vec::new();
        for (from, controls) in [(&peer, false), (&peer, true), (&other, false)] {
            let (far, conn) = from.core_pair(&mut host).await?;
            let pqc = from.router.identity().pqc_digest();
            let role = if controls {
                PeerRole::Controller
            } else {
                PeerRole::Node { pqc }
            };
            roles.push(host.router.register_core_session(&conn, role).unwrap());
            conns.push(far);
        }
        // A session this host opened reports the digest it pinned for its Node.
        let opened = host.dial_peer(&peer, space.clone()).await.unwrap();
        let BusResponse::SessionOpened {
            verified_peer_pqc, ..
        } = opened
        else {
            unreachable!("unexpected answer {opened:?}");
        };
        let pqc = peer.router.identity().pqc_digest();
        assert_eq!(verified_peer_pqc, Some(pqc));
        assert_eq!(host.router.active_session_count(), 3);
        assert_eq!(host.router.core_session_count(), 3);

        assert_eq!(host.router.revoke_node(&peer.peer()), 4);
        assert_eq!(host.router.active_session_count(), 1);
        assert_eq!(host.router.core_session_count(), 1);
        let active: Vec<bool> = roles.iter().map(CoreRegistration::is_active).collect();
        assert_eq!(active, [false, false, true]);
        for (conn, closes) in conns.iter().zip([true, false, true, true, false]) {
            let limit = if closes { ANSWER_LIMIT } else { SILENCE };
            let closed = tokio::time::timeout(limit, conn.closed()).await;
            assert_eq!(closed.is_ok(), closes);
        }
        assert_eq!(host.router.revoke_node(&peer.peer()), 0);
        for stopped in [host, peer, other] {
            stopped.stop().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn revoked_during_the_dial_is_refused_at_insertion() -> Result<()> {
        let mut host = Host::start().await?;
        let peer = Host::start().await?;
        let (_far, conn) = peer.core_pair(&mut host).await?;
        let session = |conn: &Connection| ActiveSession {
            conn: conn.clone(),
            pending_outbound_route_key: None,
            next_stream_id: 1,
            owner_registration: None,
            owner_cli_client_id: None,
            unauthenticated: None,
            relays: CancellationToken::new(),
        };
        let e2e = CapabilityAuthPolicy::CapabilityE2e;
        let router = &host.router;
        assert!(router.admit_session("one", session(&conn), e2e).is_ok());
        assert_eq!(router.revoke_node(&peer.peer()), 1);
        let (_far, late) = peer.core_pair(&mut host).await?;
        let router = &host.router;
        assert!(router.admit_session("two", session(&late), e2e).is_err());
        assert_eq!(router.active_session_count(), 0);
        host.stop().await;
        peer.stop().await;
        Ok(())
    }

    /// Whether the receive limits of an authenticated peer apply to the peer behind `conn`, on
    /// which it has one bidirectional stream open.
    async fn raised(conn: &Connection) -> bool {
        let limit = tokio::time::timeout(SILENCE, conn.open_uni()).await;
        let other = tokio::time::timeout(SILENCE, conn.open_bi()).await;
        assert_eq!(limit.is_ok(), other.is_ok());
        limit.is_ok_and(|opened| opened.is_ok())
    }

    async fn next_session(heard: &mut mpsc::UnboundedReceiver<BusResponse>) -> String {
        loop {
            let told = tokio::time::timeout(ANSWER_LIMIT, heard.recv()).await;
            if let BusResponse::SessionOpened { session_id, .. } = told.unwrap().unwrap() {
                return session_id;
            }
        }
    }

    fn error_code(answer: &BusResponse) -> Option<BusErrorCode> {
        match answer {
            BusResponse::Error { code, .. } => Some(*code),
            _ => None,
        }
    }

    #[tokio::test]
    async fn capability_report_raises_the_limits_of_its_session() -> Result<()> {
        let keys = [1, 2].map(|k| Blake3Digest::from_bytes(&[k; 32]));
        for route_key in [None, Some(&keys[0])] {
            let host = Host::start().await?;
            let peer = Host::start().await?;
            let mut heard = host.register("spaces", "demo", route_key.cloned())?;
            let conn = peer.dial(&host, &AlpnName::space_v1()).await?;
            let (mut tx, _rx) = conn.open_bi().await.unwrap();
            if let Some(key) = route_key {
                tx.write_all(&key.to_bytes()?).await.unwrap();
            }
            let session_id = next_session(&mut heard).await;
            assert_eq!(host.router.unauthenticated.len(), 1);

            let socket = host.run.path().join("run").join(KLEYAD_SOCKET_NAME);
            let mut clients = Vec::new();
            for client_kind in [BusClientKind::Cli, BusClientKind::Capability] {
                let hello = BusHello {
                    ipc_version: IpcVersion::V1,
                    client_kind,
                    revision: "testrev".into(),
                };
                clients.push(BusClient::connect(&socket, &hello).await?);
            }
            let report = |id: &str| BusRequest::SessionAuthenticated {
                session_id: id.into(),
            };
            let refused = clients[0].request(&report(&session_id)).await?;
            assert_eq!(error_code(&refused), Some(BusErrorCode::Unauthorized));
            let unknown = clients[1].request(&report("sess-none")).await?;
            assert_eq!(error_code(&unknown), Some(BusErrorCode::NotFound));
            assert!(!raised(&conn).await);
            assert_eq!(host.router.unauthenticated.len(), 1);

            for _ in 0..2 {
                let done = clients[1].request(&report(&session_id)).await?;
                assert_eq!(done, BusResponse::Ok);
                assert_eq!(host.router.unauthenticated.len(), 0);
            }
            assert!(raised(&conn).await);
            assert!(host.router.close_session(&session_id));
            let closed = clients[1].request(&report(&session_id)).await?;
            assert_eq!(error_code(&closed), Some(BusErrorCode::NotFound));
            host.stop().await;
            peer.stop().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn session_that_is_never_reported_is_closed_at_its_age_limit() -> Result<()> {
        let host = Host::start().await?;
        let peer = Host::start().await?;
        let mut heard = host.register("spaces", "demo", None)?;
        let space = AlpnName::space_v1();
        let before = tokio::time::Instant::now();
        let reported = peer.dial(&host, &space).await?;
        let session_id = next_session(&mut heard).await;
        assert!(host.router.authenticate_session(&session_id).is_ok());
        let silent = peer.dial(&host, &space).await?;
        let session_id = next_session(&mut heard).await;
        let after = tokio::time::Instant::now();

        let router = &host.router;
        router.prune_unauthenticated(before + SESSION_AUTH_TIMEOUT);
        assert_eq!(router.unauthenticated.len(), 1);
        router.prune_unauthenticated(after + SESSION_AUTH_TIMEOUT);
        assert_eq!(router.unauthenticated.len(), 0);
        let refused = router.authenticate_session(&session_id);
        assert_eq!(refused.unwrap_err().0, BusErrorCode::NotFound);
        let closed = tokio::time::timeout(ANSWER_LIMIT, silent.closed()).await;
        let Ok(iroh::endpoint::ConnectionError::ApplicationClosed(close)) = closed else {
            unreachable!("not closed by the host: {closed:?}");
        };
        assert_eq!(close.error_code, UNAUTHORIZED_CLOSE_CODE.into());
        assert!(raised(&reported).await);

        // A connection that has just closed is not authenticated, although its session is listed.
        let _brief = peer.dial(&host, &space).await?;
        let session_id = next_session(&mut heard).await;
        let router = &host.router;
        router.peers.lock().sessions[&session_id]
            .conn
            .close(0u32.into(), b"gone");
        let refused = router.authenticate_session(&session_id);
        assert_eq!(refused.unwrap_err().0, BusErrorCode::NotFound);
        host.stop().await;
        peer.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn running_server_ends_overdue_handshakes_without_another_dial() -> Result<()> {
        let host = Host::start().await?;
        tokio::time::pause();
        let began = tokio::time::Instant::now();
        let handshake = CancellationToken::new();
        let queue = &host.router.handshaking;
        let _place = queue.enter(Source::Other, handshake.clone());
        assert_eq!(queue.len(), 1);
        let ended = tokio::time::timeout(2 * STALE_DIAL_TIMEOUT, handshake.cancelled()).await;
        assert!(ended.is_ok());
        assert!(began.elapsed() >= STALE_DIAL_TIMEOUT);
        assert!(began.elapsed() <= STALE_DIAL_TIMEOUT + 2 * PRUNE_INTERVAL);
        assert_eq!(queue.len(), 0);
        tokio::time::resume();
        host.stop().await;
        Ok(())
    }

    async fn failed_dials(host: &Host, want: u32) -> Vec<(Source, u32)> {
        let reached = tokio::time::timeout(ANSWER_LIMIT, async {
            loop {
                let failed = host.router.attempts.failed();
                if failed.iter().map(|(_, count)| count).sum::<u32>() == want {
                    return failed;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        reached.await.unwrap()
    }

    /// A daemon that registers again does so on a new connection, while `kleyad` still removes the
    /// registration of the old one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn registered_alpn_is_served_after_registrations_change_at_the_same_time() -> Result<()> {
        const ROUNDS: u8 = 200;
        let host = Host::start().await?;
        let peer = Host::start().await?;
        let (spaces, space) = (CapabilityName::new("spaces")?, AlpnName::space_v1());
        let key = |round: u8| Some(Blake3Digest::from_bytes(&[round; 32]));
        let mut heard = host.register("spaces", "0", key(0))?;
        for round in 1..=ROUNDS {
            let (old, new) = ((round - 1).to_string(), round.to_string());
            let start = std::sync::Barrier::new(2);
            heard = std::thread::scope(|scope| {
                let removing = scope.spawn(|| {
                    start.wait();
                    host.router.unregister_capability(&spaces, &old)
                });
                start.wait();
                let registered = host.register("spaces", &new, key(round));
                assert!(removing.join().unwrap());
                registered
            })?;
            let dialed = peer.dial(&host, &space).await;
            assert!(dialed.is_ok(), "round {round}: {:?}", dialed.err());
        }
        drop(heard);
        host.stop().await;
        peer.stop().await;
        Ok(())
    }

    /// `kleya-spaced` ends its registration on a second connection. The next daemon can register
    /// before `kleyad` handles the end of the first one.
    #[tokio::test]
    async fn the_late_end_of_a_connection_leaves_the_registration_of_the_next_daemon() -> Result<()>
    {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let bus = spawn_test_bus(&tmp.path().join("run")).await?;
        let (router, control, _, _, cancel, server) = bus;
        let spaces = CapabilityName::new("spaces")?;
        let key = |byte: u8| Blake3Digest::from_bytes(&[byte; 32]);
        let has_clients = |count: usize| {
            let router = Arc::clone(&router);
            let reached = async move {
                while router.active_bus_clients.load(Ordering::Relaxed) != count {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            };
            tokio::time::timeout(ANSWER_LIMIT, reached)
        };

        let old = register_space_instance(&control, "work", key(1)).await?;
        assert!(router.unregister_capability(&spaces, "work"));
        let new = register_space_instance(&control, "work", key(2)).await?;
        let registered = router.find_capability_with_epoch(&spaces, "work");
        assert!(registered.is_some());

        drop(old);
        has_clients(1).await.unwrap();
        let after = router.find_capability_with_epoch(&spaces, "work");
        assert_eq!(after, registered, "the new registration has gone");

        // Its own connection still ends it.
        drop(new);
        has_clients(0).await.unwrap();
        assert_eq!(router.find_capability(&spaces, "work"), None);
        cancel.cancel();
        server.await.unwrap()
    }

    /// A daemon that registers again on its connection, and has two capabilities there.
    #[tokio::test]
    async fn a_session_dialled_after_a_second_registration_ends_with_that_one() -> Result<()> {
        let host = Host::start().await?;
        let peer = Host::start().await?;
        let _heard = peer.register("spaces", "work", None)?;
        let control = host.run.path().join("run").join(KLEYAD_SOCKET_NAME);
        let spaces = CapabilityName::new("spaces")?;
        let key = |byte: u8| Blake3Digest::from_bytes(&[byte; 32]);
        let mut daemon = register_space_instance(&control, "work", key(1)).await?;
        assert!(host.router.unregister_capability(&spaces, "work"));
        for (instance, byte) in [("work", 2), ("play", 3)] {
            let mut descriptor = host.router.find_capability(&spaces, "work");
            let registered = descriptor.get_or_insert_with(|| CapabilityDescriptor {
                capability: spaces.clone(),
                instance: String::new(),
                alpn: AlpnName::space_v1(),
                route_key: None,
                auth_policy: CapabilityAuthPolicy::CapabilityE2e,
                control_socket: "/tmp/work.sock".into(),
                revision: "testrev".into(),
                ipc_version: IpcVersion::V1,
            });
            registered.instance = instance.into();
            registered.route_key = Some(key(byte));
            let descriptor = registered.clone();
            let request = BusRequest::RegisterCapability { descriptor };
            assert_eq!(daemon.request(&request).await?, BusResponse::Ok);
        }

        let opened = daemon.request(&loopback_dial(&peer)).await?;
        let BusResponse::SessionOpened { session_id, .. } = opened else {
            unreachable!("the dial failed: {opened:?}");
        };
        let has_session = || {
            let peers = host.router.peers.lock();
            peers.sessions.contains_key(&session_id)
        };
        assert!(host.router.unregister_capability(&spaces, "play"));
        assert!(has_session(), "it belongs to the other capability");
        assert!(host.router.unregister_capability(&spaces, "work"));
        assert!(!has_session(), "it outlasts its registration");
        host.stop().await;
        peer.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn failed_dial_names_its_reason() -> Result<()> {
        let host = Host::start().await?;
        let peer = Host::start().await?;
        let refused = peer.dial(&host, &AlpnName::space_v1()).await;
        let reason = refused.unwrap_err().to_string();
        assert!(reason.contains("channel interrupted: "), "{reason}");
        assert!(reason.contains("known protocol"), "{reason}");
        host.stop().await;
        peer.stop().await;
        Ok(())
    }

    /// The QUIC library keeps a connection for a while after it has left every queue.
    #[tokio::test]
    async fn source_is_ignored_once_too_many_of_its_dials_ended_unauthenticated() -> Result<()> {
        let mut host = Host::start().await?;
        let peer = Host::start().await?;
        let (space, node) = (AlpnName::space_v1(), AlpnName::node_v1());
        assert!(peer.dial(&host, &space).await.is_err());
        assert_eq!(failed_dials(&host, 1).await.len(), 1);

        let mut heard = host.register("spaces", "demo", None)?;
        let mut told = host.register("nodes", "default", None)?;
        let reported = peer.dial(&host, &space).await?;
        let session_id = next_session(&mut heard).await;
        assert!(host.router.authenticate_session(&session_id).is_ok());
        let silent = peer.dial(&host, &space).await?;
        let _session = next_session(&mut heard).await;
        failed_dials(&host, 1).await;
        silent.close(0u32.into(), b"gone");
        failed_dials(&host, 2).await;
        assert!(!admitted(&peer, &host, &node, None, &mut told).await?);
        failed_dials(&host, 3).await;
        let (_far, conn) = peer.core_pair(&mut host).await?;
        failed_dials(&host, 4).await;
        let role = host
            .router
            .register_core_session(&conn, PeerRole::Controller);
        assert!(role.is_some());
        assert!(admitted(&peer, &host, &node, None, &mut told).await?);
        reported.close(0u32.into(), b"done");
        tokio::time::sleep(SILENCE).await;
        let (source, count) = failed_dials(&host, 4).await.remove(0);

        for _ in count..kleya_core::limits::FAILED_DIALS_PER_SOURCE_MAX {
            drop(host.router.attempts.begin(source.clone()));
        }
        let ignored = tokio::time::timeout(5 * SILENCE, peer.dial(&host, &space)).await;
        assert!(ignored.is_err());
        let later = Duration::from_secs(kleya_core::limits::FAILED_DIALS_PERIOD_SECONDS);
        host.router
            .prune_unauthenticated(tokio::time::Instant::now() + later);
        assert!(peer.dial(&host, &space).await.is_ok());
        host.stop().await;
        peer.stop().await;
        Ok(())
    }

    /// The notifications for a capability must not pile up while it reads nothing.
    #[tokio::test]
    async fn capability_that_stops_reading_is_dropped() -> Result<()> {
        const NOTICES: usize = 4_096;
        let host = Host::start().await?;
        let socket = host.run.path().join("run").join(KLEYAD_SOCKET_NAME);
        let mut deaf =
            register_space_instance(&socket, "deaf", Blake3Digest::from_bytes(&[1; 32])).await?;
        let key = (CapabilityName::new("spaces")?, "deaf".to_owned());
        let outbox = {
            let map = host.router.capabilities.lock().unwrap();
            map[&key].notify_tx.clone()
        };
        let notice = BusResponse::Error {
            code: BusErrorCode::Io,
            reason: "x".repeat(1_024),
        };
        for _ in 0..NOTICES {
            assert!(outbox.send(notice.clone()).is_ok());
        }
        tokio::time::sleep(SILENCE).await;
        assert!(!outbox.is_closed());
        assert_eq!(host.router.registered_capability_count(), 1);
        tokio::time::pause();
        let dropped = tokio::time::timeout(2 * BUS_WRITE_TIMEOUT, outbox.closed()).await;
        tokio::time::resume();
        assert!(dropped.is_ok());
        let unregistered = tokio::time::timeout(ANSWER_LIMIT, async {
            while host.router.registered_capability_count() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        assert!(unregistered.await.is_ok());
        // The client reads what was written and then learns that it was dropped.
        let mut read = 0;
        while deaf.recv().await.is_ok() {
            read += 1;
        }
        assert!(read > 0 && read < NOTICES);
        host.stop().await;
        Ok(())
    }

    /// Greet `host` as a local client of `kind`.
    async fn local_client(host: &Host, kind: BusClientKind) -> Result<BusClient> {
        let socket = host.run.path().join("run").join(KLEYAD_SOCKET_NAME);
        let hello = BusHello {
            ipc_version: IpcVersion::V1,
            client_kind: kind,
            revision: "testrev".into(),
        };
        BusClient::connect(&socket, &hello).await
    }

    fn loopback_dial(to: &Host) -> BusRequest {
        let sockets = to.router.endpoint().bound_sockets();
        let ipv4 = sockets.iter().filter(|s| s.is_ipv4());
        BusRequest::DialPeer {
            peer: to.router.identity().endpoint_id(),
            alpn: AlpnName::space_v1(),
            route_key: None,
            relay_url: None,
            direct_addrs: ipv4.map(|s| format!("127.0.0.1:{}", s.port())).collect(),
        }
    }

    /// Less than the 20 seconds after which a peer closes a session that is not authenticated, and
    /// the 30 after which QUIC gives up a peer that says nothing.
    const LEFT_LIMIT: Duration = Duration::from_secs(10);

    async fn is_left_alone(host: &Host) {
        let router = &host.router;
        let alone = tokio::time::timeout(LEFT_LIMIT, async {
            while router.active_bus_client_count() + router.active_session_count() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        assert!(
            alone.await.is_ok(),
            "a client or its session is still there"
        );
    }

    #[tokio::test]
    async fn dial_ends_with_the_client_that_asked_for_it() -> Result<()> {
        for kind in [BusClientKind::Cli, BusClientKind::Capability] {
            let (host, peer) = (Host::start().await?, Host::start().await?);
            // A machine that is gone: its address takes packets and answers none.
            let gone = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
            let mut dial = loopback_dial(&peer);
            if let BusRequest::DialPeer { direct_addrs, .. } = &mut dial {
                *direct_addrs = vec![gone.local_addr()?.to_string()];
            }
            let mut client = local_client(&host, kind).await?;
            client.send(&dial).await?;
            let mut packet = [0; 1];
            let dialed = tokio::time::timeout(LEFT_LIMIT, gone.recv(&mut packet));
            assert!(dialed.await.unwrap().is_ok());
            drop(client);
            is_left_alone(&host).await;
            host.stop().await;
            peer.stop().await;
        }
        Ok(())
    }

    /// Revokes in two steps with a wait between them.
    struct SlowRevocation {
        begun: tokio::sync::Notify,
        go_on: tokio::sync::Notify,
        done: tokio::sync::Notify,
    }

    #[async_trait]
    impl CoreSessionHandler for SlowRevocation {
        async fn handle_incoming_core(&self, _: Source, _: Connection, _: Arc<BusRouter>) {}

        fn prune_incoming_core(&self, _: tokio::time::Instant) {}

        async fn handle_revoke_host(
            &self,
            _: HostBinding,
            _: Arc<BusRouter>,
        ) -> std::result::Result<RevokedHost, (BusErrorCode, String)> {
            self.begun.notify_one();
            self.go_on.notified().await;
            self.done.notify_one();
            Err((BusErrorCode::Io, "nobody hears this".into()))
        }

        async fn handle_remote_core_request(
            &self,
            _: HostBinding,
            _: CoreFrame,
            _: RemoteCoreOptions,
            _: Arc<BusRouter>,
            _: Commitments,
        ) -> std::result::Result<RemoteCoreAnswer, (BusErrorCode, String)> {
            unreachable!("only a revocation is asked for")
        }
    }

    #[tokio::test]
    async fn revocation_is_completed_without_its_client_wherever_it_waits() -> Result<()> {
        let host = Host::start().await?;
        let id = host.router.identity().endpoint_id();
        let binding = HostBinding {
            node_kind: kleya_ipc::NodeKind::BareMetal,
            provider: kleya_core::PluginName::new("manual")?,
            scope: "lab".into(),
            host_id: "box-1".into(),
            nonce: Blake3Digest::from_bytes(&[1; 32]),
            delivery_key: None,
            controller: id.clone(),
            node_endpoint: Some(id),
            node_pqc: Some(Blake3Digest::from_bytes(&[2; 32])),
            pairing_key: Some(Blake3Digest::from_bytes(&[3; 32])),
            enrollment: kleya_core::remote::Enrollment::Fingerprint,
            state: kleya_ipc::HostBindingState::Paired,
            revoke_acknowledged: false,
        };
        let handler = Arc::new(SlowRevocation {
            begun: tokio::sync::Notify::new(),
            go_on: tokio::sync::Notify::new(),
            done: tokio::sync::Notify::new(),
        });
        let (mut client, daemon) = UnixStream::pair()?;
        let core: Arc<dyn CoreSessionHandler> = handler.clone();
        let serving = tokio::spawn(handle_bus_client(
            daemon,
            Arc::clone(&host.router),
            Some(core),
        ));
        let hello = BusHello {
            ipc_version: IpcVersion::V1,
            client_kind: BusClientKind::Cli,
            revision: "testrev".into(),
        };
        write_frame(&mut client, &hello).await?;
        let binding = Box::new(binding);
        write_frame(&mut client, &BusRequest::RevokeHost { binding }).await?;
        let begun = tokio::time::timeout(LEFT_LIMIT, handler.begun.notified());
        assert!(begun.await.is_ok());
        drop(client);
        tokio::time::sleep(SILENCE).await;
        handler.go_on.notify_one();
        let done = tokio::time::timeout(LEFT_LIMIT, handler.done.notified());
        assert!(done.await.is_ok(), "the revocation stopped half way");
        assert!(tokio::time::timeout(LEFT_LIMIT, serving).await.is_ok());
        host.stop().await;
        Ok(())
    }

    /// A peer that lets this host open no more streams would otherwise keep the client's session.
    #[tokio::test]
    async fn stream_that_does_not_open_ends_with_its_client() -> Result<()> {
        let (host, peer) = (Host::start().await?, Host::start().await?);
        let _heard = peer.register("spaces", "one", None)?;
        let mut client = local_client(&host, BusClientKind::Cli).await?;
        let BusResponse::SessionOpened { session_id, .. } =
            client.request(&loopback_dial(&peer)).await?
        else {
            unreachable!("the dial failed");
        };
        let open = BusRequest::OpenStream {
            session_id,
            direction: StreamDirection::Bi,
            role: None,
        };
        let first = client.request(&open).await?;
        assert!(
            matches!(first, BusResponse::StreamReady { .. }),
            "{first:?}"
        );
        client.send(&open).await?;
        tokio::time::sleep(SILENCE).await;
        assert_eq!(host.router.active_session_count(), 1);
        drop(client);
        is_left_alone(&host).await;
        host.stop().await;
        peer.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn stream_that_is_given_up_before_it_opens_leaves_the_route_key() -> Result<()> {
        let (host, peer) = (Host::start().await?, Host::start().await?);
        let key = Blake3Digest::from_bytes(&[7; 32]);
        let _heard = peer.register("spaces", "one", Some(key.clone()))?;
        let mut dial = loopback_dial(&peer);
        if let BusRequest::DialPeer { route_key, .. } = &mut dial {
            *route_key = Some(key.clone());
        }
        let mut client = local_client(&host, BusClientKind::Cli).await?;
        let opened = client.request(&dial).await?;
        let BusResponse::SessionOpened { session_id, .. } = opened else {
            unreachable!("the dial failed: {opened:?}");
        };
        let router = &host.router;
        let conn = router.peers.lock().sessions[&session_id].conn.clone();
        // The peer allows one stream before it is authenticated.
        let _only = conn.open_bi().await.unwrap();
        let opening = router.open_stream(&session_id, StreamDirection::Bi, None);
        assert!(tokio::time::timeout(SILENCE, opening).await.is_err());
        let kept = router.take_route_key(&session_id);
        assert_eq!(kept, Some([7; 32]));
        host.stop().await;
        peer.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn closed_sessions_leave_the_queue_of_unauthenticated_connections() -> Result<()> {
        let host = Host::start().await?;
        let peer = Host::start().await?;
        let mut heard = host.register("spaces", "demo", None)?;
        let space = AlpnName::space_v1();
        let conn = peer.dial(&host, &space).await?;
        let _session = next_session(&mut heard).await;
        assert_eq!(host.router.unauthenticated.len(), 1);
        conn.close(0u32.into(), b"gone");
        let left = tokio::time::timeout(ANSWER_LIMIT, async {
            while host.router.unauthenticated.len() > 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        assert!(left.await.is_ok());
        host.stop().await;
        peer.stop().await;
        Ok(())
    }

    /// A capability that keeps its end of a stream must not keep the buffers of the relay.
    #[tokio::test]
    async fn relays_outlive_only_authenticated_sessions() -> Result<()> {
        let keys = [1, 2].map(|k| Blake3Digest::from_bytes(&[k; 32]));
        for (reported, route_key) in [(false, None), (false, Some(&keys[0])), (true, None)] {
            let host = Host::start().await?;
            let peer = Host::start().await?;
            let mut heard = host.register("spaces", "demo", route_key.cloned())?;
            let conn = peer.dial(&host, &AlpnName::space_v1()).await?;
            let (mut tx, _rx) = conn.open_bi().await.unwrap();
            let key = route_key.map(Blake3Digest::to_bytes).transpose()?;
            tx.write_all(&key.unwrap_or([7; 32])).await.unwrap();
            let session_id = next_session(&mut heard).await;
            let ready = tokio::time::timeout(ANSWER_LIMIT, heard.recv()).await;
            assert!(matches!(ready, Ok(Some(BusResponse::StreamReady { .. }))));
            let bridge = host.router.stream_bridge();
            assert_eq!(bridge.pending_count(), 1);
            if reported {
                assert!(host.router.authenticate_session(&session_id).is_ok());
            }

            conn.close(0u32.into(), b"gone");
            let ended = tokio::time::timeout(ANSWER_LIMIT, async {
                while host.router.active_session_count() > 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });
            assert!(ended.await.is_ok());
            // The timer drops what an ended session held, without another stream.
            host.router
                .prune_unauthenticated(tokio::time::Instant::now());
            assert_eq!(bridge.held_count(), usize::from(reported));
            host.stop().await;
            peer.stop().await;
        }
        Ok(())
    }

    #[tokio::test]
    async fn authenticated_core_peer_gets_full_limits_on_core_and_node_alpns() -> Result<()> {
        let mut host = Host::start().await?;
        let peer = Host::start().await?;
        let mut heard = host.register("nodes", "default", None)?;
        let (far, conn) = peer.core_pair(&mut host).await?;
        let _control = far.open_bi().await.unwrap();
        assert!(!raised(&far).await);
        let role = host
            .router
            .register_core_session(&conn, PeerRole::Controller);
        assert!(role.is_some());
        assert!(raised(&far).await);

        let node = peer.dial(&host, &AlpnName::node_v1()).await?;
        let _session = next_session(&mut heard).await;
        let _stream = node.open_bi().await.unwrap();
        assert!(raised(&node).await);
        assert_eq!(host.router.unauthenticated.len(), 0);

        // A revoked Node gets neither the role nor the limits.
        host.router.refuse_nodes([peer.peer()]);
        let (far, conn) = peer.core_pair(&mut host).await?;
        let _control = far.open_bi().await.unwrap();
        let pqc = peer.router.identity().pqc_digest();
        let refused = host
            .router
            .register_core_session(&conn, PeerRole::Node { pqc });
        assert!(refused.is_none());
        assert!(!raised(&far).await);
        host.stop().await;
        peer.stop().await;
        Ok(())
    }

    #[tokio::test]
    async fn lost_endpoint_is_an_error_unless_a_shutdown_was_requested() -> Result<()> {
        let host = Host::start().await?;
        close_endpoint(host.router.endpoint()).await;
        let served = tokio::time::timeout(ANSWER_LIMIT, host.serving).await;
        assert!(served.unwrap().unwrap().is_err());

        let host = Host::start().await?;
        host.cancel.cancel();
        close_endpoint(host.router.endpoint()).await;
        let served = tokio::time::timeout(ANSWER_LIMIT, host.serving).await;
        assert!(served.unwrap().unwrap().is_ok());
        Ok(())
    }
}
