//! `kleyad` registration loop, inbound `kleya/space/1` sessions, outbound peer clients,
//! and `ControlFrame` broadcast.

use crate::{
    announcements::Announcements,
    bus::{
        close_sessions, from_bus_digest, from_bus_endpoint, register, report_authenticated,
        space_descriptor, unregister, DialedSession, KleyadSockets, SharedSession,
    },
    content::ContentStore,
    limits::{
        ANNOUNCE_TIMEOUT, BUS_RECONNECT_MAX, BUS_RECONNECT_MIN, FETCH_TIMEOUT, HANDSHAKE_TIMEOUT,
        INBOUND_SESSIONS_MAX, KLEYAD_FAREWELL_TIMEOUT, LAST_ANNOUNCEMENTS_TIMEOUT,
        OUTBOUND_PEERS_MAX, REGISTRATION_AGAIN_TIMEOUT, REGISTRATION_END_TIMEOUT,
        REGISTRATION_POLL, SNAPSHOT_PEER_REST,
    },
    packlets::lock,
    wire::{
        decode_control, dialer_handshake, encode_control, listener_handshake, request_chunks,
        request_snapshot, serve_fetch_stream, ChunkReplies, PeerAuth, SealedWriter, SessionCrypto,
        StreamReplayWindow, ROLE_CONTROL, ROLE_FETCH_CHUNKS, ROLE_FETCH_SNAPSHOT,
    },
};
use kleya_ipc::{claim_stream, read_frame, BusResponse, StreamClaimToken, StreamDirection};
use space_core::{
    crypto::{derive_route_key, random_bytes},
    limits::CONTROL_FRAME_BYTES_MAX,
    model::{Blake3Digest, ControlFrame, IrohEndpointId, SiteLabel, SpaceName},
    ports::Clock,
    progress::Progress,
    Result, SpaceError,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, PoisonError, RwLock,
    },
    time::Duration,
};
use tokio::{
    net::{unix::OwnedWriteHalf, UnixStream},
    sync::{watch, Notify},
    task::{JoinHandle, JoinSet},
    time::{timeout, Instant},
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

fn timed_out(what: &str) -> SpaceError {
    SpaceError::Io(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        format!("{what} timed out"),
    ))
}

/// Uniform random delay in `[BUS_RECONNECT_MIN, cap]`.
#[must_use]
pub fn jittered_delay(cap: Duration) -> Duration {
    let min_ms = u64::try_from(BUS_RECONNECT_MIN.as_millis()).unwrap_or(200);
    let cap_ms = u64::try_from(cap.as_millis()).unwrap_or(min_ms).max(min_ms);
    let span = cap_ms - min_ms;
    let r = random_bytes::<8>().map_or(0, u64::from_le_bytes);
    let extra = if span == 0 { 0 } else { r % (span + 1) };
    Duration::from_millis(min_ms + extra)
}

struct InboundSession {
    peer: IrohEndpointId,
    channel_binding: [u8; 32],
    local_grant_expires_at: AtomicU64,
    crypto: watch::Sender<Option<Arc<SessionCrypto>>>,
    seen: Mutex<StreamReplayWindow>,
    control: tokio::sync::Mutex<Option<SealedWriter<OwnedWriteHalf>>>,
}

impl InboundSession {
    fn is_live(&self, now_unix: u64) -> bool {
        let local_exp = self.local_grant_expires_at.load(Ordering::SeqCst);
        self.crypto
            .borrow()
            .as_ref()
            .is_some_and(|c| c.is_valid_at(local_exp, now_unix))
    }

    fn ensure_live(&self, crypto: &SessionCrypto, now_unix: u64) -> Result<()> {
        let local_exp = self.local_grant_expires_at.load(Ordering::SeqCst);
        crypto.check_valid_at(local_exp, now_unix)
    }
}

struct InboundCleanupGuard<'a> {
    mesh: &'a Mesh,
    session_id: String,
    session: Arc<InboundSession>,
}

impl Drop for InboundCleanupGuard<'_> {
    fn drop(&mut self) {
        self.mesh.drop_inbound(&self.session_id, &self.session);
    }
}

/// Authenticated outbound `kleya/space/1` peer client.
pub struct PeerClient {
    session: SharedSession,
    crypto: Arc<SessionCrypto>,
    local_grant_expires_at: u64,
    clock: Arc<dyn Clock>,
    next_stream_id: AtomicU64,
    control: tokio::sync::Mutex<SealedWriter<OwnedWriteHalf>>,
    reader: JoinHandle<()>,
    rest: Rest,
}

/// Whether others are asked for snapshots, because a peer has not answered in time.
#[derive(Default)]
struct Rest(Mutex<Option<Instant>>);

impl Rest {
    fn begin(&self) {
        *lock(&self.0) = Some(Instant::now() + SNAPSHOT_PEER_REST);
    }

    fn is_on(&self) -> bool {
        lock(&self.0).is_some_and(|until| Instant::now() < until)
    }
}

impl Drop for PeerClient {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl PeerClient {
    /// Authenticated peer endpoint.
    #[must_use]
    pub fn peer(&self) -> &IrohEndpointId {
        self.crypto.peer()
    }

    /// Network location of the peer, from the grant that the handshake has verified.
    #[must_use]
    pub fn site(&self) -> Option<&SiteLabel> {
        self.crypto.peer_grant.site.as_ref()
    }

    /// Whether the peer's control stream is still active and it is still admitted.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        !self.reader.is_finished()
            && !self.session.is_given_up()
            && self
                .crypto
                .is_valid_at(self.local_grant_expires_at, self.clock.now_unix())
    }

    fn ensure_grants_live(&self) -> Result<()> {
        let now = self.clock.now_unix();
        let valid = self.crypto.check_valid_at(self.local_grant_expires_at, now);
        valid.inspect_err(|_| self.reader.abort())
    }

    fn next_id(&self) -> u64 {
        self.next_stream_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Open a stream for one request with `role`. It may be dropped at any time.
    pub async fn open(&self, role: u8) -> Result<UnixStream> {
        self.ensure_grants_live()?;
        self.session.open_bi(role).await
    }

    /// Ask for up to 1,024 chunks, and receive them one by one. The caller limits the time.
    pub async fn request_chunks(
        &self,
        digests: &[Blake3Digest],
        progress: Arc<Progress>,
    ) -> Result<ChunkReplies<UnixStream, Arc<Progress>>> {
        let stream = self.open(ROLE_FETCH_CHUNKS).await?;
        ChunkReplies::request(stream, &self.crypto, self.next_id(), digests, progress).await
    }

    /// Fetch up to 1,024 chunks; returns only verified chunks the peer held.
    pub async fn fetch_chunks(
        &self,
        digests: &[Blake3Digest],
        progress: &Progress,
    ) -> Result<Vec<(Blake3Digest, Vec<u8>)>> {
        let stream = self.open(ROLE_FETCH_CHUNKS).await?;
        let id = self.next_id();
        tokio::time::timeout(
            FETCH_TIMEOUT,
            request_chunks(stream, &self.crypto, id, digests, progress),
        )
        .await
        .map_err(|_| timed_out("FETCH_CHUNKS"))?
    }

    /// Fetch one sealed `.snap` object by digest.
    pub async fn fetch_snapshot(&self, digest: &Blake3Digest) -> Result<Option<Vec<u8>>> {
        let stream = self.open(ROLE_FETCH_SNAPSHOT).await?;
        let id = self.next_id();
        tokio::time::timeout(
            FETCH_TIMEOUT,
            request_snapshot(stream, &self.crypto, id, digest),
        )
        .await
        .map_err(|_| timed_out("FETCH_SNAPSHOT"))?
    }

    /// Do without this peer for a while when snapshots are read.
    pub(crate) fn let_rest(&self) {
        self.rest.begin();
    }

    /// Whether [`Self::let_rest`] still applies.
    pub(crate) fn is_resting(&self) -> bool {
        self.rest.is_on()
    }

    async fn send_control(&self, encoded: &[u8]) -> Result<()> {
        self.ensure_grants_live()?;
        self.control.lock().await.send(encoded).await
    }

    /// Stop using the session. The caller closes the one with the returned handle on `kleyad`.
    fn give_up(&self) -> String {
        self.reader.abort();
        self.session.session_id().to_owned()
    }
}

enum ServeOutcome {
    Cancelled,
    RouteKeyChanged,
    Disconnected,
}

/// Peers whose outbound sessions have ended by themselves, and when those were dialed.
#[derive(Default)]
struct EndedSessions {
    peers: Mutex<BTreeMap<IrohEndpointId, Instant>>,
    changed: Notify,
}

impl EndedSessions {
    fn note(&self, peer: IrohEndpointId, began: Instant) {
        let mut peers = lock(&self.peers);
        // With as many as that, nobody dials them, and the refresh finds the others.
        if peers.len() < OUTBOUND_PEERS_MAX {
            peers.insert(peer, began);
        }
        drop(peers);
        self.changed.notify_one();
    }
}

/// Peer mesh and `kleyad` registration state for one mounted Space.
pub struct Mesh {
    sockets: KleyadSockets,
    space: SpaceName,
    control_socket: PathBuf,
    route_key: watch::Sender<[u8; 32]>,
    auth: RwLock<Option<Arc<PeerAuth>>>,
    inbound: Mutex<HashMap<String, Arc<InboundSession>>>,
    outbound: tokio::sync::Mutex<BTreeMap<IrohEndpointId, Arc<PeerClient>>>,
    ended: Arc<EndedSessions>,
    /// Route key under which `kleyad` knows this capability now.
    registered: Mutex<Option<[u8; 32]>>,
    registrations: AtomicU64,
    /// Cancelled once this daemon registers no more.
    leaving: CancellationToken,
    /// Locked while the registration loop runs.
    registering: tokio::sync::Mutex<()>,
    content: Arc<ContentStore>,
    announcements: Announcements,
    clock: Arc<dyn Clock>,
}

impl Mesh {
    /// Create a mesh registered under a provisional random `route_key` until a grant attaches.
    pub fn new(
        sockets: KleyadSockets,
        space: SpaceName,
        control_socket: PathBuf,
        content: Arc<ContentStore>,
        clock: Arc<dyn Clock>,
    ) -> Result<Arc<Self>> {
        let provisional: [u8; 32] = random_bytes()?;
        let (route_key, _) = watch::channel(provisional);
        Ok(Arc::new(Self {
            sockets,
            space,
            control_socket,
            route_key,
            auth: RwLock::new(None),
            inbound: Mutex::new(HashMap::new()),
            outbound: tokio::sync::Mutex::new(BTreeMap::new()),
            ended: Arc::default(),
            registered: Mutex::new(None),
            registrations: AtomicU64::new(0),
            leaving: CancellationToken::new(),
            registering: tokio::sync::Mutex::default(),
            content,
            announcements: Announcements::default(),
            clock,
        }))
    }

    /// Local `kleyad` socket paths.
    #[must_use]
    pub const fn sockets(&self) -> &KleyadSockets {
        &self.sockets
    }

    /// Route key currently registered (or being registered) with `kleyad`.
    #[must_use]
    pub fn route_key(&self) -> [u8; 32] {
        *self.route_key.borrow()
    }

    /// Whether the capability is currently registered on `kleyad.sock` under the current route
    /// key. Until then other hosts cannot reach the attached Space.
    #[must_use]
    pub fn is_registered(&self) -> bool {
        let registered = *self
            .registered
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        registered == Some(self.route_key())
    }

    fn set_registered(&self, route_key: Option<[u8; 32]>) {
        let mut registered = self
            .registered
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *registered = route_key;
    }

    /// Number of successful `RegisterCapability` round trips since start.
    #[must_use]
    pub fn registration_count(&self) -> u64 {
        self.registrations.load(Ordering::SeqCst)
    }

    fn auth(&self) -> Option<Arc<PeerAuth>> {
        self.auth
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Install (or clear) the Space authority, re-registering with the matching `route_key`.
    ///
    /// Closes every session when the authority is cleared, and otherwise those whose peer is not
    /// admitted any more.
    pub async fn set_auth(&self, auth: Option<Arc<PeerAuth>>) -> Result<()> {
        let key = match &auth {
            Some(a) => derive_route_key(&a.space_id),
            None => random_bytes()?,
        };
        let new_expires = auth.as_ref().map_or(0, |a| a.grant.expires_at);
        let detaching = auth.is_none();
        *self.auth.write().unwrap_or_else(PoisonError::into_inner) = auth;
        if detaching {
            self.disconnect_all().await;
        } else {
            for s in self
                .inbound
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .values()
            {
                s.local_grant_expires_at
                    .store(new_expires, Ordering::SeqCst);
            }
            self.close_refused(self.clock.now_unix()).await;
        }
        if detaching {
            self.route_key.send_replace(key);
        } else {
            self.register_as(key).await;
        }
        Ok(())
    }

    /// Have the registration loop register under `key`, and wait until it has.
    ///
    /// `kleyad` does not list the Space from the end of one registration to the next. A `kleya`
    /// that asked then would hear that the Space is not attached, and sign a new grant for it.
    /// Nobody waits for a `kleyad` that did not list the Space before either.
    async fn register_as(&self, key: [u8; 32]) {
        let was_registered = self.is_registered();
        let is_changed = self.route_key.send_if_modified(|current| {
            let is_changed = *current != key;
            *current = key;
            is_changed
        });
        if !is_changed || !was_registered {
            return;
        }
        let registered = async {
            while !self.is_registered() {
                tokio::time::sleep(REGISTRATION_POLL).await;
            }
        };
        tokio::select! {
            () = self.leaving.cancelled() => {}
            waited = timeout(REGISTRATION_AGAIN_TIMEOUT, registered) => {
                if waited.is_err() {
                    debug!("kleyad does not list the Space again yet");
                }
            }
        }
    }

    /// Explicitly disconnect peers and send `UnregisterCapability` to `kleyad.sock` on unmount.
    ///
    /// This is for good: `kleyad` does not list the Space again until another daemon serves it.
    pub async fn unregister(&self) {
        // Before the route key changes, which would make the loop register again.
        self.leaving.cancel();
        let _ = self.set_auth(None).await;
        self.set_registered(None);
        let gone = async {
            // A registration under way would otherwise come after the end of the last one.
            drop(self.registering.lock().await);
            unregister(&self.sockets, &self.space).await
        };
        if tokio::time::timeout(KLEYAD_FAREWELL_TIMEOUT, gone)
            .await
            .is_err()
        {
            debug!("kleyad does not answer; it notices the end of this registration by itself");
        }
    }

    /// Number of active inbound sessions whose post-quantum handshake completed and grants remain live.
    #[must_use]
    pub fn authenticated_inbound_count(&self) -> usize {
        let now = self.clock.now_unix();
        self.inbound
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .values()
            .filter(|s| s.is_live(now))
            .count()
    }

    /// Currently connected and unexpired outbound peers.
    pub async fn peers(&self) -> Vec<Arc<PeerClient>> {
        let mut map = self.outbound.lock().await;
        map.retain(|_, p| p.is_alive());
        map.values().cloned().collect()
    }

    /// Wait until sessions that this host has dialed have ended, other than those that it closed
    /// itself. Returns the peers, and when each session was dialed.
    pub async fn ended_sessions(&self) -> BTreeMap<IrohEndpointId, Instant> {
        loop {
            let changed = self.ended.changed.notified();
            let ended = std::mem::take(&mut *lock(&self.ended.peers));
            if !ended.is_empty() {
                return ended;
            }
            changed.await;
        }
    }

    /// Act as if a session to `peer` had ended that was dialed just now.
    #[cfg(test)]
    pub(crate) fn note_ended(&self, peer: IrohEndpointId) {
        self.ended.note(peer, Instant::now());
    }

    /// Endpoints that this host has a live session to, which it dialed itself.
    pub async fn outbound_peers(&self) -> BTreeSet<IrohEndpointId> {
        let peers = self.peers().await;
        peers.iter().map(|peer| *peer.peer()).collect()
    }

    /// Number of peers with a live authenticated session. Two hosts may hold one session in each
    /// direction, which counts as one peer.
    pub async fn online_peer_count(&self) -> u64 {
        let mut online = self.outbound_peers().await;
        let now = self.clock.now_unix();
        let inbound = self.inbound.lock().unwrap_or_else(PoisonError::into_inner);
        let live = inbound.values().filter(|session| session.is_live(now));
        online.extend(live.map(|session| session.peer));
        u64::try_from(online.len()).unwrap_or(u64::MAX)
    }

    /// Forget every inbound and outbound peer session, and close them on `kleyad`.
    ///
    /// Does not wait longer than [`KLEYAD_FAREWELL_TIMEOUT`] for that: `kleyad` also closes them
    /// when the registration or the connection that they belong to ends.
    pub async fn disconnect_all(&self) {
        let inbound = {
            let mut map = self.inbound.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *map)
        };
        let peers = std::mem::take(&mut *self.outbound.lock().await);
        let outbound = peers.values().map(|peer| peer.give_up());
        let close = close_sessions(&self.sockets, outbound.chain(inbound.into_keys()).collect());
        if tokio::time::timeout(KLEYAD_FAREWELL_TIMEOUT, close)
            .await
            .is_err()
        {
            debug!("kleyad does not answer; peer sessions are left for it to close");
        }
    }

    /// Forget `session` if it is still tracked, and close it on `kleyad`.
    fn drop_inbound(&self, session_id: &str, session: &Arc<InboundSession>) {
        let mut map = self.inbound.lock().unwrap_or_else(PoisonError::into_inner);
        let tracked = map
            .get(session_id)
            .is_some_and(|cur| Arc::ptr_eq(cur, session));
        if tracked {
            map.remove(session_id);
            self.close_on_kleyad(vec![session_id.to_owned()]);
        }
    }

    /// Close sessions that are no longer tracked, without waiting for `kleyad`.
    fn close_on_kleyad(&self, session_ids: Vec<String>) {
        // A daemon that is shutting down has no runtime left, and `kleyad` closes its sessions.
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        if session_ids.is_empty() {
            return;
        }
        let sockets = self.sockets.clone();
        runtime.spawn(async move {
            if let Err(e) = close_sessions(&sockets, session_ids).await {
                debug!(error = %e, "cannot close kleya/space/1 sessions");
            }
        });
    }

    /// Forget the sessions whose peer is not admitted any more, and close them on `kleyad`: a
    /// grant has expired or was revoked, or this host has moved on to another key generation.
    ///
    /// Does not wait for `kleyad`. The caller holds the Space, and may be about to store edits.
    async fn close_refused(&self, now: u64) {
        let mut ended: Vec<String> = {
            let mut map = self.outbound.lock().await;
            let refused = map.extract_if(.., |_, peer| !peer.is_alive());
            refused.map(|(_, peer)| peer.give_up()).collect()
        };
        ended.extend(self.take_ended_inbound(now));
        self.close_on_kleyad(ended);
    }

    /// Forget the authenticated inbound sessions whose peer is not admitted any more. The caller
    /// closes them on `kleyad`.
    fn take_ended_inbound(&self, now: u64) -> Vec<String> {
        let mut map = self.inbound.lock().unwrap_or_else(PoisonError::into_inner);
        let ended = map.extract_if(|_, s| s.crypto.borrow().is_some() && !s.is_live(now));
        ended.map(|(id, _)| id).collect()
    }

    /// Spawn the `kleyad.sock` registration loop with jittered `200 ms`–`2 s` reconnect backoff.
    /// It ends with `cancel` or [`Self::unregister`].
    pub fn spawn_registration(self: &Arc<Self>, cancel: CancellationToken) -> JoinHandle<()> {
        let mesh = Arc::clone(self);
        tokio::spawn(async move {
            let _registering = mesh.registering.lock().await;
            let leaving = mesh.leaving.clone();
            let _leaves = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                cancel.cancelled().await;
                leaving.cancel();
            }));
            Arc::clone(&mesh)
                .registration_loop(mesh.leaving.clone())
                .await;
        })
    }

    async fn registration_loop(self: Arc<Self>, cancel: CancellationToken) {
        let mut rx = self.route_key.subscribe();
        let mut backoff = BUS_RECONNECT_MIN;
        loop {
            if cancel.is_cancelled() {
                return;
            }
            let key = *rx.borrow_and_update();
            let outcome = self.register_and_serve(key, &mut rx, &cancel).await;
            self.set_registered(None);
            // `kleyad` closes the sessions of a capability whose registration connection ends.
            self.inbound
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clear();
            self.outbound.lock().await.retain(|_, p| p.is_alive());
            match outcome {
                Ok(ServeOutcome::Cancelled) => return,
                Ok(ServeOutcome::RouteKeyChanged) => {
                    backoff = BUS_RECONNECT_MIN;
                    continue;
                }
                Ok(ServeOutcome::Disconnected) => backoff = BUS_RECONNECT_MIN,
                Err(e) => debug!(error = %e, "kleyad registration failed"),
            }
            let delay = jittered_delay(backoff);
            tokio::select! {
                () = cancel.cancelled() => return,
                () = tokio::time::sleep(delay) => {}
                _ = rx.changed() => {}
            }
            backoff = (backoff * 2).min(BUS_RECONNECT_MAX);
        }
    }

    async fn register_and_serve(
        self: &Arc<Self>,
        key: [u8; 32],
        rx: &mut watch::Receiver<[u8; 32]>,
        cancel: &CancellationToken,
    ) -> Result<ServeOutcome> {
        let descriptor = space_descriptor(&self.space, &key, &self.control_socket)?;
        // Given up at once, it could still take effect after the end of the last one.
        let too_late = async {
            cancel.cancelled().await;
            tokio::time::sleep(REGISTRATION_END_TIMEOUT).await;
        };
        let client = tokio::select! {
            registered = register(&self.sockets, descriptor) => registered?,
            () = too_late => return Ok(ServeOutcome::Cancelled),
        };
        self.set_registered(Some(key));
        self.registrations.fetch_add(1, Ordering::SeqCst);
        // Keep the write half alive: dropping it signals EOF and kleyad unregisters us.
        let (mut reader, _writer) = client.into_split();
        loop {
            tokio::select! {
                () = cancel.cancelled() => return Ok(ServeOutcome::Cancelled),
                changed = rx.changed() => {
                    return Ok(if changed.is_ok() {
                        ServeOutcome::RouteKeyChanged
                    } else {
                        ServeOutcome::Cancelled
                    });
                }
                msg = read_frame::<_, BusResponse>(&mut reader) => match msg {
                    Ok(resp) => self.handle_notification(resp),
                    Err(_) => return Ok(ServeOutcome::Disconnected),
                },
            }
        }
    }

    fn handle_notification(self: &Arc<Self>, resp: BusResponse) {
        match resp {
            BusResponse::SessionOpened {
                session_id,
                peer,
                channel_binding,
                ..
            } => {
                let (Ok(peer), Ok(cb)) =
                    (from_bus_endpoint(&peer), from_bus_digest(&channel_binding))
                else {
                    return;
                };
                let now = self.clock.now_unix();
                let local_exp = self.auth().map_or(0, |a| a.grant.expires_at);
                let mut dropped = self.take_ended_inbound(now);
                let mut map = self.inbound.lock().unwrap_or_else(PoisonError::into_inner);
                if map.len() >= INBOUND_SESSIONS_MAX {
                    dropped.push(session_id);
                    self.close_on_kleyad(dropped);
                    return;
                }
                self.close_on_kleyad(dropped);
                let (crypto, _) = watch::channel(None);
                let session = Arc::new(InboundSession {
                    peer,
                    channel_binding: cb,
                    local_grant_expires_at: AtomicU64::new(local_exp),
                    crypto,
                    seen: Mutex::new(StreamReplayWindow::new()),
                    control: tokio::sync::Mutex::new(None),
                });
                map.insert(session_id.clone(), Arc::clone(&session));
                drop(map);

                // Evict unclaimed/stalled inbound sessions that never complete stream 0 handshake.
                let mesh = Arc::clone(self);
                tokio::spawn(async move {
                    tokio::time::sleep(HANDSHAKE_TIMEOUT + Duration::from_secs(1)).await;
                    let stalled = session.crypto.borrow().is_none();
                    if stalled {
                        mesh.drop_inbound(&session_id, &session);
                    }
                });
            }
            BusResponse::StreamReady {
                session_id,
                stream_id,
                direction,
                claim_token,
                ..
            } => {
                let session = self
                    .inbound
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&session_id)
                    .cloned();
                if let Some(session) = session {
                    let mesh = Arc::clone(self);
                    tokio::spawn(async move {
                        if let Err(e) = mesh
                            .handle_inbound_stream(
                                session_id,
                                session,
                                stream_id,
                                direction,
                                claim_token,
                            )
                            .await
                        {
                            debug!(error = %e, "inbound kleya/space/1 stream rejected");
                        }
                    });
                }
            }
            _ => {}
        }
    }

    async fn handle_inbound_stream(
        &self,
        session_id: String,
        session: Arc<InboundSession>,
        stream_id: u64,
        direction: StreamDirection,
        token: StreamClaimToken,
    ) -> Result<()> {
        let claimed = claim_stream(&self.sockets.streams, &token).await;
        if claimed.is_err() && stream_id == 0 {
            // Without its control stream the session can never be authenticated. `kleyad` revokes
            // the token when it ends the session first, and does not say so.
            self.drop_inbound(&session_id, &session);
        }
        let stream = claimed.map_err(|e| crate::bus::bus_err(&e))?;
        if direction != StreamDirection::Bi {
            return Err(SpaceError::Validation {
                reason: "unidirectional kleya/space/1 streams are not accepted".into(),
            });
        }
        if stream_id == 0 {
            return self.accept_control(session_id, session, stream).await;
        }
        let mut rx = session.crypto.subscribe();
        let crypto = tokio::time::timeout(HANDSHAKE_TIMEOUT, rx.wait_for(Option::is_some))
            .await
            .map_err(|_| timed_out("inner handshake"))?
            .map_err(|_| timed_out("inner handshake"))?
            .clone()
            .ok_or_else(|| timed_out("inner handshake"))?;
        session.ensure_live(&crypto, self.clock.now_unix())?;
        tokio::time::timeout(
            FETCH_TIMEOUT,
            serve_fetch_stream(stream, &crypto, &session.seen, self.content.as_ref()),
        )
        .await
        .map_err(|_| timed_out("fetch stream"))?
    }

    async fn accept_control(
        &self,
        session_id: String,
        session: Arc<InboundSession>,
        mut stream: UnixStream,
    ) -> Result<()> {
        let _cleanup = InboundCleanupGuard {
            mesh: self,
            session_id: session_id.clone(),
            session: Arc::clone(&session),
        };
        let auth = self.auth().ok_or_else(|| SpaceError::Unauthorized {
            reason: "space not attached; refusing inbound peer".into(),
        })?;
        session
            .local_grant_expires_at
            .store(auth.grant.expires_at, Ordering::SeqCst);
        let now = self.clock.now_unix();
        let handshake = async {
            let (peer, binding) = (&session.peer, &session.channel_binding);
            let crypto = listener_handshake(&mut stream, &auth, peer, binding, now).await?;
            // Until `kleyad` has raised the limits, the peer can open no other stream.
            report_authenticated(&self.sockets, &session_id).await?;
            Ok::<_, SpaceError>(crypto)
        };
        let crypto = tokio::time::timeout(HANDSHAKE_TIMEOUT, handshake)
            .await
            .map_err(|_| timed_out("inner handshake"))??;
        let crypto = Arc::new(crypto);
        let (rd, wr) = stream.into_split();
        *session.control.lock().await = Some(crypto.sealer(wr, ROLE_CONTROL, 0));
        session.crypto.send_replace(Some(Arc::clone(&crypto)));
        // A record that ends the peer's grant may have come in since the greeting was checked.
        session.ensure_live(&crypto, self.clock.now_unix())?;
        let mut opener = crypto.opener(rd, ROLE_CONTROL, 0);
        while let Some(bytes) = opener.recv(CONTROL_FRAME_BYTES_MAX).await? {
            session.ensure_live(&crypto, self.clock.now_unix())?;
            let frame = decode_control(&bytes)?;
            self.content.record_control(&crypto.peer_grant, frame)?;
        }
        Ok(())
    }

    /// Dial `peer` through `kleyad` and complete the inner post-quantum handshake.
    pub async fn connect_peer(
        &self,
        peer: IrohEndpointId,
        relay_url: Option<String>,
        direct_addrs: Vec<String>,
    ) -> Result<Arc<PeerClient>> {
        let auth = self.auth().ok_or_else(|| SpaceError::Validation {
            reason: "space not attached; cannot dial peers".into(),
        })?;
        self.close_refused(self.clock.now_unix()).await;
        {
            let map = self.outbound.lock().await;
            if let Some(existing) = map.get(&peer).filter(|peer| peer.is_alive()) {
                return Ok(Arc::clone(existing));
            }
            if map.len() >= OUTBOUND_PEERS_MAX {
                return Err(SpaceError::Conflict {
                    reason: format!("outbound peer limit {OUTBOUND_PEERS_MAX} reached"),
                });
            }
        }
        let route_key = derive_route_key(&auth.space_id);
        let mut session =
            DialedSession::dial(&self.sockets, &peer, &route_key, relay_url, direct_addrs).await?;
        let client = match self.handshake_outbound(&mut session, &auth, &peer).await {
            Ok(parts) => parts,
            Err(e) => {
                session.close().await;
                return Err(e);
            }
        };
        let (crypto, writer, frames) = client;
        let session = SharedSession::new(session);
        let reader = {
            let (given_up, ended) = (session.given_up(), Arc::clone(&self.ended));
            let began = Instant::now();
            tokio::spawn(async move {
                tokio::select! {
                    () = frames => {}
                    () = given_up => {}
                }
                ended.note(peer, began);
            })
        };
        let peer_client = Arc::new(PeerClient {
            session,
            crypto,
            local_grant_expires_at: auth.grant.expires_at,
            clock: Arc::clone(&self.clock),
            next_stream_id: AtomicU64::new(1),
            control: tokio::sync::Mutex::new(writer),
            reader,
            rest: Rest::default(),
        });
        self.admit_outbound(peer, peer_client).await
    }

    /// Keep a session that has just been established, unless there is no use for it any more.
    async fn admit_outbound(
        &self,
        peer: IrohEndpointId,
        client: Arc<PeerClient>,
    ) -> Result<Arc<PeerClient>> {
        let mut map = self.outbound.lock().await;
        map.retain(|_, peer| peer.is_alive());
        // Another dial of the same peer may have ended first. Its session may be in use.
        if let Some(existing) = map.get(&peer) {
            self.close_on_kleyad(vec![client.give_up()]);
            return Ok(Arc::clone(existing));
        }
        // A detached Space clears `auth` before it takes the sessions out of `map`.
        let refusal = if self.auth().is_none() || !client.is_alive() {
            "the Space was detached, or its grant ended, while the peer was dialed".to_owned()
        } else if map.len() >= OUTBOUND_PEERS_MAX {
            format!("outbound peer limit {OUTBOUND_PEERS_MAX} reached")
        } else {
            map.insert(peer, Arc::clone(&client));
            assert!(map.len() <= OUTBOUND_PEERS_MAX);
            return Ok(client);
        };
        drop(map);
        self.close_on_kleyad(vec![client.give_up()]);
        Err(SpaceError::Conflict { reason: refusal })
    }

    /// Authenticate the peer. Returns what reads its control frames until there are no more.
    async fn handshake_outbound(
        &self,
        session: &mut DialedSession,
        auth: &PeerAuth,
        peer: &IrohEndpointId,
    ) -> Result<(
        Arc<SessionCrypto>,
        SealedWriter<OwnedWriteHalf>,
        impl Future<Output = ()> + Send + 'static,
    )> {
        let mut stream = session.open_bi(ROLE_CONTROL).await?;
        let now = self.clock.now_unix();
        let crypto = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            dialer_handshake(&mut stream, auth, peer, &session.channel_binding, now),
        )
        .await
        .map_err(|_| timed_out("inner handshake"))??;
        let crypto = Arc::new(crypto);
        let (rd, wr) = stream.into_split();
        let writer = crypto.sealer(wr, ROLE_CONTROL, 0);
        let content = Arc::clone(&self.content);
        let reader_crypto = Arc::clone(&crypto);
        let clock = Arc::clone(&self.clock);
        let local_exp = auth.grant.expires_at;
        let frames = async move {
            let mut opener = reader_crypto.opener(rd, ROLE_CONTROL, 0);
            while let Ok(Some(bytes)) = opener.recv(CONTROL_FRAME_BYTES_MAX).await {
                if !reader_crypto.is_valid_at(local_exp, clock.now_unix()) {
                    return;
                }
                match decode_control(&bytes) {
                    Ok(frame) => {
                        if content
                            .record_control(&reader_crypto.peer_grant, frame)
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(_) => return,
                }
            }
        };
        Ok((crypto, writer, frames))
    }

    /// Have peers told about something that is stored, without waiting for them.
    pub fn announce_soon(&self, frame: ControlFrame) {
        self.announcements.add(frame);
    }

    /// Send what [`Self::announce_soon`] is given, for ever.
    pub async fn send_announcements(&self) {
        loop {
            self.announcements.wanted().notified().await;
            self.send_waiting().await;
        }
    }

    /// Send the announcements that are left before the sessions end, for
    /// [`LAST_ANNOUNCEMENTS_TIMEOUT`] at most. If the Space goes on after all, the next
    /// announcement ends the sessions of peers that have got only a part of one.
    pub async fn send_last_announcements(&self) {
        let sent = timeout(LAST_ANNOUNCEMENTS_TIMEOUT, self.send_waiting()).await;
        if sent.is_err() {
            debug!("not every peer was told what is stored; they find it by themselves");
        }
    }

    async fn send_waiting(&self) {
        let _turn = self.announcements.turn().await;
        while let Some(frame) = self.announcements.take() {
            if let Err(error) = self.announce(&frame).await {
                debug!(%error, "peers are not told what is stored; they find it by themselves");
            }
        }
    }

    /// Broadcast an encrypted [`ControlFrame`] to every authenticated live peer, returning the
    /// number of sessions that accepted it.
    ///
    /// Takes [`ANNOUNCE_TIMEOUT`] at most. The session of a peer that cannot be told by then ends.
    pub async fn announce(&self, frame: &ControlFrame) -> Result<usize> {
        let encoded: Arc<[u8]> = encode_control(frame)?.into();
        let mut sends = JoinSet::new();
        for peer in self.peers().await {
            let encoded = Arc::clone(&encoded);
            sends.spawn(async move {
                let sent = timeout(ANNOUNCE_TIMEOUT, peer.send_control(&encoded)).await;
                let is_sent = matches!(sent, Ok(Ok(())));
                if !is_sent {
                    peer.reader.abort();
                }
                (is_sent, None)
            });
        }
        for (session_id, session) in self.live_inbound() {
            let encoded = Arc::clone(&encoded);
            sends.spawn(async move {
                let write = async {
                    let mut control = session.control.lock().await;
                    match control.as_mut() {
                        Some(writer) => writer.send(&encoded).await.is_ok(),
                        None => false,
                    }
                };
                let is_sent = timeout(ANNOUNCE_TIMEOUT, write).await.unwrap_or(false);
                (is_sent, (!is_sent).then_some((session_id, session)))
            });
        }
        let mut delivered = 0;
        while let Some(sent) = sends.join_next().await {
            let (is_sent, failed) = sent.map_err(std::io::Error::other)?;
            delivered += usize::from(is_sent);
            if let Some((session_id, session)) = failed {
                debug!(peer = %session.peer, "a peer cannot be told; its session ends");
                self.drop_inbound(&session_id, &session);
            }
        }
        Ok(delivered)
    }

    fn live_inbound(&self) -> Vec<(String, Arc<InboundSession>)> {
        let now = self.clock.now_unix();
        let inbound = lock(&self.inbound);
        let live = inbound.iter().filter(|(_, session)| session.is_live(now));
        live.map(|(id, session)| (id.clone(), Arc::clone(session)))
            .collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{bus::tests::Kleyad, wire::tests::session_pair};
    use kleya_ipc::PrivateUnixListener;
    use space_core::{fakes::FakeClock, model::OpId};

    const NOW: u64 = 2_000;

    /// A session that a peer has dialed, and its end of the control stream.
    async fn inbound_session() -> (Arc<InboundSession>, UnixStream, SessionCrypto) {
        let (theirs, ours) = session_pair(NOW, NOW + 60).await;
        let (stream, far_end) = UnixStream::pair().unwrap();
        let writer = ours.sealer(stream.into_split().1, ROLE_CONTROL, 0);
        let session = InboundSession {
            peer: *ours.peer(),
            channel_binding: [5; 32],
            local_grant_expires_at: AtomicU64::new(NOW + 60),
            crypto: watch::channel(Some(Arc::new(ours))).0,
            seen: Mutex::new(StreamReplayWindow::new()),
            control: tokio::sync::Mutex::new(Some(writer)),
        };
        (Arc::new(session), far_end, theirs)
    }

    #[tokio::test]
    async fn a_peer_that_does_not_read_loses_its_session_and_holds_up_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let mesh = Mesh::new(
            KleyadSockets::in_run_dir(dir.path()),
            SpaceName::new("alpha").unwrap(),
            dir.path().join("alpha.sock"),
            Arc::new(ContentStore::new()),
            Arc::new(FakeClock::new(NOW)),
        )
        .unwrap();
        let (silent, _never_read, _) = inbound_session().await;
        let (reading, stream, crypto) = inbound_session().await;
        let added = vec![OpId::new("ab".repeat(64)).unwrap(); 256];
        let frame = ControlFrame::AnnounceOpHeads {
            added,
            removed: vec![],
        };
        let expected = frame.clone();
        let reader = tokio::spawn(async move {
            let mut opener = crypto.opener(stream, ROLE_CONTROL, 0);
            let mut count = 0;
            while let Ok(Some(bytes)) = opener.recv(CONTROL_FRAME_BYTES_MAX).await {
                assert_eq!(decode_control(&bytes).unwrap(), expected);
                count += 1;
            }
            count
        });
        let sessions = [("silent", silent), ("reading", reading)];
        let sessions = sessions.map(|(id, session)| (id.to_owned(), session));
        lock(&mesh.inbound).extend(sessions);

        // The buffers of a socket take some frames.
        let mut sent = 0;
        while lock(&mesh.inbound).contains_key("silent") {
            let began = Instant::now();
            let delivered = mesh.announce(&frame).await.unwrap();
            sent += 1;
            assert!((1..=2).contains(&delivered) && sent < 1_000);
            assert!(began.elapsed() < 2 * ANNOUNCE_TIMEOUT);
        }
        assert_eq!(mesh.announce(&frame).await.unwrap(), 1);
        lock(&mesh.inbound).clear();
        assert_eq!(reader.await.unwrap(), sent + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_is_asked_again_after_its_rest() {
        let (rest, tick) = (Rest::default(), Duration::from_millis(1));
        assert!(!rest.is_on());
        for _ in 0..2 {
            rest.begin();
            assert!(rest.is_on());
            tokio::time::advance(SNAPSHOT_PEER_REST.checked_sub(tick).unwrap()).await;
            assert!(rest.is_on());
            tokio::time::advance(tick).await;
            assert!(!rest.is_on());
        }
    }

    #[tokio::test]
    async fn a_session_that_this_host_dialed_ends_when_the_peer_cannot_be_told() {
        let (kleyad, clock) = (Kleyad::new(), Arc::new(FakeClock::new(NOW)));
        let mesh = Mesh::new(
            kleyad.sockets.clone(),
            SpaceName::new("alpha").unwrap(),
            kleyad.sockets.control.with_file_name("alpha.sock"),
            Arc::new(ContentStore::new()),
            Arc::clone(&clock) as Arc<dyn Clock>,
        )
        .unwrap();
        let (ours, theirs) = session_pair(NOW, NOW + 60).await;
        let (stream, far_end) = UnixStream::pair().unwrap();
        let client = PeerClient {
            session: SharedSession::new(kleyad.session),
            local_grant_expires_at: NOW + 60,
            clock,
            next_stream_id: AtomicU64::new(1),
            control: tokio::sync::Mutex::new(ours.sealer(stream.into_split().1, ROLE_CONTROL, 0)),
            crypto: Arc::new(ours),
            reader: tokio::spawn(std::future::pending()),
            rest: Rest::default(),
        };
        let peer = *client.peer();
        mesh.outbound.lock().await.insert(peer, Arc::new(client));
        let frame = ControlFrame::AnnounceOpHeads {
            added: vec![OpId::new("ab".repeat(64)).unwrap()],
            removed: vec![],
        };
        assert_eq!(mesh.announce(&frame).await.unwrap(), 1);
        let mut opener = theirs.opener(far_end, ROLE_CONTROL, 0);
        let received = opener.recv(CONTROL_FRAME_BYTES_MAX).await.unwrap();
        assert_eq!(decode_control(&received.unwrap()).unwrap(), frame);
        assert_eq!(mesh.outbound_peers().await, BTreeSet::from([peer]));

        drop(opener);
        assert_eq!(mesh.announce(&frame).await.unwrap(), 0);
        let since = Instant::now();
        while !mesh.outbound_peers().await.is_empty() {
            assert!(since.elapsed() < ANNOUNCE_TIMEOUT, "the session goes on");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn what_waits_is_sent_before_the_sessions_end_unless_a_peer_does_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let mesh = Mesh::new(
            KleyadSockets::in_run_dir(dir.path()),
            SpaceName::new("alpha").unwrap(),
            dir.path().join("alpha.sock"),
            Arc::new(ContentStore::new()),
            Arc::new(FakeClock::new(NOW)),
        )
        .unwrap();
        let (session, stream, crypto) = inbound_session().await;
        lock(&mesh.inbound).insert("reading".to_owned(), session);
        // On macOS, the buffer of a socket has less room than many heads need.
        let heads = |character: &str, count| ControlFrame::AnnounceOpHeads {
            added: vec![OpId::new(character.repeat(128)).unwrap(); count],
            removed: vec![],
        };
        let mut opener = crypto.opener(stream, ROLE_CONTROL, 0);
        let sending = Arc::clone(&mesh);
        let sending = tokio::spawn(async move { sending.send_announcements().await });
        mesh.announce_soon(heads("a", 256));
        let received = opener.recv(CONTROL_FRAME_BYTES_MAX).await.unwrap();
        assert_eq!(decode_control(&received.unwrap()).unwrap(), heads("a", 256));
        // The peer can have the whole frame before the sender has finished with it.
        drop(mesh.announcements.turn().await);
        sending.abort();
        let _ = sending.await;

        mesh.announce_soon(heads("b", 1));
        mesh.send_last_announcements().await;
        let received = opener.recv(CONTROL_FRAME_BYTES_MAX).await.unwrap();
        assert_eq!(decode_control(&received.unwrap()).unwrap(), heads("b", 1));

        // From here on, nobody reads.
        let mut sent = 0;
        let last = loop {
            let began = Instant::now();
            mesh.announce_soon(heads("c", 256));
            assert!(
                began.elapsed() < ANNOUNCE_TIMEOUT,
                "whoever announces waits"
            );
            mesh.send_last_announcements().await;
            sent += 1;
            assert!(sent < 1_000);
            if began.elapsed() >= LAST_ANNOUNCEMENTS_TIMEOUT {
                break began.elapsed();
            }
        };
        assert!(last < ANNOUNCE_TIMEOUT, "{last:?}");
        // The teardown may have failed, and the Space goes on. Nothing can follow half a frame.
        assert!(lock(&mesh.inbound).contains_key("reading"));
        let began = Instant::now();
        assert_eq!(mesh.announce(&heads("d", 1)).await.unwrap(), 0);
        assert!(began.elapsed() < ANNOUNCE_TIMEOUT);
        assert!(lock(&mesh.inbound).is_empty());
    }

    /// `kleyad` takes `pauses` to answer the registrations, one after another, and then no more.
    fn registering(pauses: &'static [Duration]) -> (tempfile::TempDir, Arc<Mesh>) {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = dir.path().join("run");
        kleya_ipc::ensure_private_dir(&run_dir).unwrap();
        let sockets = KleyadSockets::in_run_dir(&run_dir);
        let listener = PrivateUnixListener::bind(sockets.control.clone()).unwrap();
        tokio::spawn(async move {
            let mut clients = Vec::new();
            for pause in pauses {
                let mut stream = listener.accept().await;
                let _: kleya_ipc::BusHello = read_frame(&mut stream).await.unwrap();
                let _: kleya_ipc::BusRequest = read_frame(&mut stream).await.unwrap();
                tokio::time::sleep(*pause).await;
                let answer = BusResponse::Ok;
                kleya_ipc::write_frame(&mut stream, &answer).await.unwrap();
                clients.push(stream);
            }
            std::future::pending::<()>().await;
        });
        let mesh = Mesh::new(
            sockets,
            SpaceName::new("alpha").unwrap(),
            dir.path().join("alpha.sock"),
            Arc::new(ContentStore::new()),
            Arc::new(FakeClock::new(1)),
        );
        (dir, mesh.unwrap())
    }

    #[tokio::test]
    async fn an_attach_waits_until_kleyad_lists_the_space_under_its_route_key() {
        const SLOW: Duration = Duration::from_millis(300);
        let (_dir, mesh) = registering(&[Duration::ZERO, SLOW]);
        // Without a registration there is nothing to wait for.
        mesh.register_as([1; 32]).await;
        assert!(!mesh.is_registered());
        let cancel = CancellationToken::new();
        let registration = mesh.spawn_registration(cancel.clone());
        while !mesh.is_registered() {
            tokio::time::sleep(REGISTRATION_POLL).await;
        }
        mesh.register_as([2; 32]).await;
        assert!(mesh.is_registered(), "kleyad does not list the Space");
        assert_eq!(mesh.registration_count(), 2);

        // This time it gives no answer.
        let began = Instant::now();
        mesh.register_as([3; 32]).await;
        assert!(!mesh.is_registered());
        assert!(began.elapsed() >= REGISTRATION_AGAIN_TIMEOUT);
        assert!(began.elapsed() < 2 * REGISTRATION_AGAIN_TIMEOUT);
        cancel.cancel();
        registration.await.unwrap();
    }

    #[tokio::test]
    async fn a_kleyad_that_hangs_does_not_hold_up_a_teardown() {
        let dir = tempfile::tempdir().unwrap();
        let run_dir = dir.path().join("run");
        kleya_ipc::ensure_private_dir(&run_dir).unwrap();
        let sockets = KleyadSockets::in_run_dir(&run_dir);
        let listener = PrivateUnixListener::bind(sockets.control.clone()).unwrap();
        let (asked, mut is_asked) = watch::channel(());
        let kleyad = tokio::spawn(async move {
            let mut silent = Vec::new();
            loop {
                silent.push(listener.accept().await);
                asked.send_replace(());
            }
        });
        let mesh = Mesh::new(
            sockets,
            SpaceName::new("alpha").unwrap(),
            dir.path().join("alpha.sock"),
            Arc::new(ContentStore::new()),
            Arc::new(FakeClock::new(1)),
        )
        .unwrap();
        let session = InboundSession {
            peer: IrohEndpointId::from_bytes([1; 32]),
            channel_binding: [2; 32],
            local_grant_expires_at: AtomicU64::new(10),
            crypto: watch::channel(None).0,
            seen: Mutex::new(StreamReplayWindow::new()),
            control: tokio::sync::Mutex::new(None),
        };
        let inbound = HashMap::from([("session".to_owned(), Arc::new(session))]);
        *mesh.inbound.lock().unwrap() = inbound;
        let key = mesh.route_key();
        let registration = mesh.spawn_registration(CancellationToken::new());
        is_asked.changed().await.unwrap();

        // One wait for the sessions, and one for the registration.
        let limit = 2 * KLEYAD_FAREWELL_TIMEOUT + Duration::from_secs(1);
        let ended = tokio::time::timeout(limit, mesh.unregister()).await;
        ended.unwrap();
        assert!(mesh.inbound.lock().unwrap().is_empty());
        assert_ne!(mesh.route_key(), key, "the old registration has to end");
        // The daemon waits for this task before it gives up the lock of the Space.
        let ended = tokio::time::timeout(Duration::from_secs(1), registration).await;
        ended
            .expect("a registration without an answer ends")
            .unwrap();
        assert_eq!(mesh.registration_count(), 0);
        kleyad.abort();
    }
}
