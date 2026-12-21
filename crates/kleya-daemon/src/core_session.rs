//! `kleya/core/1` authenticated session loop, held-dial fairness scheduling,
//! 16-session `Park`/`Parked` caching, zero-knowledge `CoreFrame::CapabilityControl`
//! forwarding, capability supervision dispatch, and `RemoteCoreRequest` bridging.

use crate::{
    supervision::CapabilitySupervisor,
    update::{self, Seat},
    LOCAL_REVISION,
};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use kleya_core::{remote::Enrollment, AlpnName, Blake3Digest, Error, IrohEndpointId, Result};
use kleya_ipc::{
    BusErrorCode, CoreErrorCode, CoreFrame, HostBinding, HostBindingState, RemoteCoreOptions,
    RestartMode, FRAME_MAX,
};
use kleya_net::{
    dials::{Held, Places, Plan, Source, WAITING_DIALS_MAX},
    enroll_helper::{ControllerSealer, EnrollOpener, ProcessControllerSealer, ProcessEnrollOpener},
    handshake::{controller_handshake, node_handshake, ControllerAdmission, CoreControl, Greeted},
    identity::{load_host_binding, random_32, revoke_binding},
    parse_endpoint_id,
    router::{forward_capability_control, BusRouter, CoreSessionHandler},
    transport::{build_endpoint_addr, dial_alpn, heartbeat},
    Connection, EndpointId,
};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, PoisonError,
    },
    time::Duration,
};
use tokio::{sync::Notify, task::AbortHandle, time::Instant};
use tokio_util::sync::CancellationToken;

/// Result of a controller-initiated `kleya/core/1` request bridged over the local bus.
pub type CoreRpcResult<T> = std::result::Result<T, (BusErrorCode, String)>;

/// Maximum cached idle `kleya/core/1` controller sessions (`02-transport-and-alpn-router.md`).
pub const MAX_PARKED_SESSIONS: usize = 16;

/// `Park` -> `Parked` liveness probe deadline before reusing a cached session (3 seconds).
pub const PARK_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

const CORE_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const CORE_RPC_TIMEOUT: Duration = Duration::from_secs(60);
const INSTALL_STREAM_ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);
const INSTALL_BODY_TIMEOUT: Duration = Duration::from_mins(15);
const BINDING_PATH_CONTEXT: &str = "kleya 2026-12-21 host-binding path v1";

const _: () = assert!(MAX_PARKED_SESSIONS == 16);
const _: () = assert!(PARK_PROBE_TIMEOUT.as_secs() == 3);

/// Execute one authenticated `kleya/core/1` Node-side session loop, forwarding
/// `CoreFrame::CapabilityControl` opaquely to `<run>/caps/<cap>/<instance>.sock`
/// without parsing or decrypting capability payloads.
pub async fn serve_core_session<
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
>(
    conn: Option<&Connection>,
    ch: &mut CoreControl<W, R>,
    router: &BusRouter,
    supervisor: Option<&CapabilitySupervisor>,
    binding: &mut HostBinding,
    binding_path: &Path,
) -> Result<()> {
    loop {
        let Ok(frame) = ch.receive().await else {
            return Ok(());
        };
        if let Err(e) = frame.validate() {
            ch.send(&CoreFrame::Error {
                code: CoreErrorCode::Invalid,
                reason: sanitize_reason(&e),
            })
            .await?;
            continue;
        }
        if matches!(frame, CoreFrame::Revoke) {
            match revoke_binding(binding, binding_path) {
                Ok(()) => {
                    if let Ok(ep) = parse_endpoint_id(&binding.controller) {
                        router.revoke_peer(&ep);
                    }
                    let _ = ch.send(&CoreFrame::Ok).await;
                    return Ok(());
                }
                Err(e) => {
                    ch.send(&CoreFrame::Error {
                        code: CoreErrorCode::Io,
                        reason: sanitize_reason(&e),
                    })
                    .await?;
                    continue;
                }
            }
        }
        let reply = dispatch_node_core_frame(frame, conn, router, supervisor).await;
        ch.send(&reply).await?;
    }
}

async fn dispatch_node_core_frame(
    frame: CoreFrame,
    conn: Option<&Connection>,
    router: &BusRouter,
    supervisor: Option<&CapabilitySupervisor>,
) -> CoreFrame {
    match frame {
        CoreFrame::Park => CoreFrame::Parked,
        CoreFrame::ListCapabilities => CoreFrame::Capabilities {
            capabilities: router.list_capabilities(),
        },
        CoreFrame::CapabilityControl {
            capability,
            instance,
            payload_b64,
        } => handle_capability_control(router, &capability, &instance, &payload_b64).await,
        CoreFrame::EnableCapability {
            capability,
            instance,
        } => match supervisor {
            Some(sup) => match sup.enable(&capability, &instance).await {
                Ok(()) => CoreFrame::Ok,
                Err(e) => CoreFrame::Error {
                    code: CoreErrorCode::Io,
                    reason: sanitize_reason(&e),
                },
            },
            None => CoreFrame::Error {
                code: CoreErrorCode::NotFound,
                reason: "capability supervision unavailable".into(),
            },
        },
        CoreFrame::DisableCapability {
            capability,
            instance,
        } => match supervisor {
            Some(sup) => match sup.disable(&capability, &instance).await {
                Ok(()) => CoreFrame::Ok,
                Err(e) => CoreFrame::Error {
                    code: CoreErrorCode::Io,
                    reason: sanitize_reason(&e),
                },
            },
            None => CoreFrame::Error {
                code: CoreErrorCode::NotFound,
                reason: "capability supervision unavailable".into(),
            },
        },
        CoreFrame::InstallCapability {
            capability,
            size,
            blake3,
            revision,
            restart_mode,
        } => match (conn, supervisor) {
            (Some(c), Some(sup)) => {
                handle_install_capability_stream(
                    c,
                    router,
                    sup,
                    &capability,
                    size,
                    &blake3,
                    &revision,
                    restart_mode,
                )
                .await
            }
            (None, _) => CoreFrame::Error {
                code: CoreErrorCode::Io,
                reason: "use stream-backed core session for install-capability".into(),
            },
            (_, None) => CoreFrame::Error {
                code: CoreErrorCode::NotFound,
                reason: "capability supervision unavailable".into(),
            },
        },
        _ => CoreFrame::Error {
            code: CoreErrorCode::Invalid,
            reason: "unexpected core control frame".into(),
        },
    }
}

/// Handle `CoreFrame::InstallCapability` by reading `size` bytes from a dedicated
/// unidirectional QUIC stream and handing them to [`CapabilitySupervisor`].
#[allow(clippy::too_many_arguments)]
pub async fn handle_install_capability_stream(
    conn: &Connection,
    router: &BusRouter,
    supervisor: &CapabilitySupervisor,
    capability: &kleya_core::CapabilityName,
    size: u64,
    blake3: &Blake3Digest,
    revision: &str,
    restart_mode: RestartMode,
) -> CoreFrame {
    if size == 0 || size > kleya_ipc::protocol::CAPABILITY_BINARY_BYTES_MAX {
        return CoreFrame::Error {
            code: CoreErrorCode::Invalid,
            reason: "capability binary size out of bounds".into(),
        };
    }
    if kleya_ipc::validate_revision(revision).is_err() {
        return CoreFrame::Error {
            code: CoreErrorCode::Invalid,
            reason: "invalid capability binary revision".into(),
        };
    }
    let Ok(Ok(mut rx)) =
        tokio::time::timeout(INSTALL_STREAM_ACCEPT_TIMEOUT, conn.accept_uni()).await
    else {
        return CoreFrame::Error {
            code: CoreErrorCode::Io,
            reason: "missing unidirectional binary stream".into(),
        };
    };
    let Ok(limit) = usize::try_from(size) else {
        return CoreFrame::Error {
            code: CoreErrorCode::Invalid,
            reason: "capability binary size exceeds addressable memory".into(),
        };
    };
    let Ok(Ok(bytes)) = tokio::time::timeout(INSTALL_BODY_TIMEOUT, rx.read_to_end(limit)).await
    else {
        return CoreFrame::Error {
            code: CoreErrorCode::Io,
            reason: "failed to read capability binary stream".into(),
        };
    };
    if bytes.len() != limit {
        return CoreFrame::Error {
            code: CoreErrorCode::Invalid,
            reason: "capability binary stream length mismatch".into(),
        };
    }
    match supervisor
        .install_binary(capability, &bytes, blake3, revision, restart_mode, router)
        .await
    {
        Ok(()) => CoreFrame::Ok,
        Err(e) => CoreFrame::Error {
            code: CoreErrorCode::Io,
            reason: sanitize_reason(&e),
        },
    }
}

async fn handle_capability_control(
    router: &BusRouter,
    capability: &kleya_core::CapabilityName,
    instance: &str,
    payload_b64: &str,
) -> CoreFrame {
    if kleya_ipc::validate_instance_id(instance).is_err() {
        return CoreFrame::Error {
            code: CoreErrorCode::Invalid,
            reason: "invalid capability instance identifier".into(),
        };
    }
    let Some(desc) = router.find_capability(capability, instance) else {
        return CoreFrame::Error {
            code: CoreErrorCode::NotFound,
            reason: format!("capability {capability}/{instance} is not registered"),
        };
    };
    let Ok(raw) = STANDARD.decode(payload_b64) else {
        return CoreFrame::Error {
            code: CoreErrorCode::Invalid,
            reason: "capability control payload_b64 is not valid base64".into(),
        };
    };
    if raw.is_empty() || raw.len() > FRAME_MAX {
        return CoreFrame::Error {
            code: CoreErrorCode::Invalid,
            reason: "capability control payload exceeds FRAME_MAX".into(),
        };
    }
    match forward_capability_control(Path::new(&desc.control_socket), &raw).await {
        Ok(reply_bytes) => CoreFrame::CapabilityControlReply {
            payload_b64: STANDARD.encode(reply_bytes),
        },
        Err(e) => CoreFrame::Error {
            code: CoreErrorCode::Io,
            reason: sanitize_reason(&e),
        },
    }
}

fn sanitize_reason(err: &Error) -> String {
    let text = match err {
        Error::ConfigInvalid { reason } => reason.clone(),
        Error::Io(e) if e.kind() == std::io::ErrorKind::Other => e.to_string(),
        Error::Io(e) => e.kind().to_string(),
        _ => "internal error".into(),
    };
    let cleaned: String = text.chars().filter(|c| !c.is_control()).take(200).collect();
    if cleaned.is_empty() {
        "internal error".into()
    } else {
        cleaned
    }
}

struct ParkedSession {
    binding: HostBinding,
    peer_ep: EndpointId,
    conn: Connection,
    ch: CoreControl,
    heartbeat_abort: AbortHandle,
    router: Arc<BusRouter>,
}

impl ParkedSession {
    fn matches_binding(&self, want: &HostBinding) -> bool {
        self.binding.provider == want.provider
            && self.binding.scope == want.scope
            && self.binding.host_id == want.host_id
            && self.binding.nonce == want.nonce
            && self.binding.controller == want.controller
            && self.binding.node_endpoint == want.node_endpoint
            && self.binding.node_pqc == want.node_pqc
            && self.binding.pairing_key == want.pairing_key
            && self.conn.close_reason().is_none()
    }
}

impl Drop for ParkedSession {
    fn drop(&mut self) {
        self.heartbeat_abort.abort();
        self.router.unmark_peer_paired(&self.peer_ep);
        self.conn.close(0u32.into(), b"parked session closed");
    }
}

struct ControllerRuntime {
    node_lock: tokio::sync::Mutex<()>,
    ctrl_lock: tokio::sync::Mutex<()>,
    held: Mutex<Held<Connection>>,
    held_notify: Notify,
    parked: tokio::sync::Mutex<VecDeque<ParkedSession>>,
}

impl Default for ControllerRuntime {
    fn default() -> Self {
        Self {
            node_lock: tokio::sync::Mutex::new(()),
            ctrl_lock: tokio::sync::Mutex::new(()),
            held: Mutex::new(Held::default()),
            held_notify: Notify::new(),
            parked: tokio::sync::Mutex::new(VecDeque::new()),
        }
    }
}

/// Core handler wired into [`kleya_net::BusServer`] inside `kleyad`.
pub struct DaemonCoreHandler {
    /// Persistent state directory holding `binding.json` (Node) or `bindings/` (Controller).
    pub state_dir: PathBuf,
    /// Optional trusted binary directory for spawning `kleya-enroll-<provider>`.
    pub bin_dir: Option<PathBuf>,
    /// Optional capability supervisor for `InstallCapability` / `EnableCapability` / `DisableCapability`.
    pub supervisor: Option<Arc<CapabilitySupervisor>>,
    /// Optional workload enrollment opener override (`ProcessEnrollOpener` used when `None` and `bin_dir` is set).
    pub opener: Option<Arc<dyn EnrollOpener>>,
    /// Optional self-update seat for `FF 4B 55 01` pushes.
    pub seat: Option<Arc<Seat>>,
    /// Per-process boot identifier announced in `CoreFrame::Hello`.
    pub boot_id: String,
    /// Set to `true` when an `FF 4B 55 01` self-update atomically replaces `kleyad`.
    pub update_ready: Option<Arc<AtomicBool>>,
    /// Optional cancellation token triggered after a self-update completes so `kleyad` drains and `exec`s.
    pub cancel_on_update: Option<CancellationToken>,
    runtime: ControllerRuntime,
}

impl DaemonCoreHandler {
    /// Construct a [`DaemonCoreHandler`] rooted at `state_dir` with a fresh random `boot_id`.
    #[must_use]
    pub fn new(state_dir: PathBuf) -> Self {
        let boot_id = random_32().map_or_else(
            |_| "0".repeat(64),
            |bytes| Blake3Digest::from_bytes(&bytes).into(),
        );
        Self {
            state_dir,
            bin_dir: None,
            supervisor: None,
            opener: None,
            seat: None,
            boot_id,
            update_ready: None,
            cancel_on_update: None,
            runtime: ControllerRuntime::default(),
        }
    }

    /// Deterministic, path-traversal-proof trust record path indexed by `(provider, scope, host_id)`.
    #[must_use]
    pub fn binding_path(&self, binding: &HostBinding) -> PathBuf {
        let mut hasher = blake3::Hasher::new_derive_key(BINDING_PATH_CONTEXT);
        for field in [binding.scope.as_bytes(), binding.host_id.as_bytes()] {
            let len = u32::try_from(field.len()).unwrap_or(u32::MAX);
            hasher.update(&len.to_be_bytes());
            hasher.update(field);
        }
        let digest = Blake3Digest::from_bytes(hasher.finalize().as_bytes());
        self.state_dir
            .join("bindings")
            .join(binding.provider.as_str())
            .join(format!("{digest}.json"))
    }

    /// Number of currently cached idle controller `kleya/core/1` sessions.
    pub async fn parked_session_count(&self) -> usize {
        self.runtime.parked.lock().await.len()
    }

    /// Number of currently held unanswered `kleya/core/1` dials.
    #[must_use]
    pub fn held_dial_count(&self) -> usize {
        let mut held = self
            .runtime
            .held
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        held.prune(Instant::now(), WAITING_DIALS_MAX);
        held.dials.len()
    }

    fn resolve_opener(&self, binding: &HostBinding) -> Option<Arc<dyn EnrollOpener>> {
        if let Some(op) = &self.opener {
            return Some(Arc::clone(op));
        }
        if binding.enrollment == Enrollment::Secret {
            if let Some(dir) = &self.bin_dir {
                return Some(Arc::new(ProcessEnrollOpener::new(
                    dir.clone(),
                    binding.provider.clone(),
                )));
            }
        }
        None
    }

    /// Execute one Node-side `kleya/core/1` handshake, heartbeat, and serve loop on `conn`.
    pub async fn run_node_core_session(
        &self,
        conn: &Connection,
        router: &BusRouter,
        binding: &mut HostBinding,
        binding_path: &Path,
        boot: &str,
    ) -> Result<bool> {
        let opener = self.resolve_opener(binding);
        let greeted = node_handshake(
            conn,
            router.identity(),
            binding,
            binding_path,
            boot,
            LOCAL_REVISION,
            opener.as_deref(),
        )
        .await?;
        match greeted {
            Greeted::Update(mut ch) => {
                let Some(seat) = &self.seat else {
                    return Ok(false);
                };
                let paired = binding.state == HostBindingState::Paired;
                update::accept_update(&mut ch, seat, paired).await
            }
            Greeted::Session(mut ch) => {
                if let Some(seat) = &self.seat {
                    seat.confirm()?;
                }
                if let Some(pqc) = binding.node_pqc.clone() {
                    router.mark_peer_paired(conn.remote_id(), pqc);
                }
                let hb_conn = conn.clone();
                let hb = tokio::spawn(async move { heartbeat(&hb_conn, false).await });
                let res = tokio::select! {
                    r = serve_core_session(
                        Some(conn),
                        &mut ch,
                        router,
                        self.supervisor.as_deref(),
                        binding,
                        binding_path,
                    ) => r,
                    hb_res = hb => hb_res.unwrap_or_else(|_| Ok(())),
                };
                router.unmark_peer_paired(&conn.remote_id());
                res?;
                Ok(false)
            }
        }
    }

    async fn try_take_parked_session(&self, want: &HostBinding) -> Option<ParkedSession> {
        if want.state != HostBindingState::Paired {
            return None;
        }
        let candidate = {
            let mut parked = self.runtime.parked.lock().await;
            let idx = parked.iter().position(|s| s.matches_binding(want))?;
            parked.remove(idx)
        };
        let mut session = candidate?;
        let probe = tokio::time::timeout(PARK_PROBE_TIMEOUT, async {
            session.ch.send(&CoreFrame::Park).await?;
            session.ch.receive().await
        })
        .await;
        if matches!(probe, Ok(Ok(CoreFrame::Parked))) {
            Some(session)
        } else {
            None
        }
    }

    async fn store_parked_session(&self, session: ParkedSession) {
        let mut parked = self.runtime.parked.lock().await;
        parked.push_back(session);
        while parked.len() > MAX_PARKED_SESSIONS {
            parked.pop_front();
        }
    }

    /// Establish a controller-side authenticated `kleya/core/1` session (via parked reuse,
    /// held-dial greeting fairness, or direct `EndpointId` dialing) and execute one `CoreFrame`
    /// (plus optional binary stream payload for `CoreFrame::InstallCapability`).
    pub async fn execute_remote_core_frame(
        &self,
        mut binding: HostBinding,
        frame: CoreFrame,
        fingerprint: Option<&str>,
        sealer: Option<&dyn ControllerSealer>,
        install_payload: Option<&[u8]>,
        router: Arc<BusRouter>,
    ) -> CoreRpcResult<(HostBinding, CoreFrame)> {
        binding
            .validate()
            .and_then(|()| frame.validate())
            .map_err(|e| (BusErrorCode::Invalid, e.to_string()))?;
        if binding.state == HostBindingState::Revoked {
            return Err((
                BusErrorCode::Unauthorized,
                "host binding has been permanently revoked".into(),
            ));
        }

        let _guard = self.runtime.ctrl_lock.lock().await;
        let bpath = self.binding_path(&binding);
        if let Ok(Some(persisted)) = load_host_binding(&bpath) {
            if persisted.nonce == binding.nonce {
                if persisted.state == HostBindingState::Revoked {
                    return Err((
                        BusErrorCode::Unauthorized,
                        "persisted host binding is revoked".into(),
                    ));
                }
                if persisted.state == HostBindingState::Paired {
                    binding = persisted;
                }
            }
        }

        let mut session = if let Some(reused) = self.try_take_parked_session(&binding).await {
            reused
        } else {
            self.acquire_fresh_controller_session(
                binding,
                &bpath,
                fingerprint,
                None,
                sealer,
                &router,
            )
            .await?
        };

        let reply = send_controller_core_frame(&mut session, &frame, install_payload).await?;
        let final_binding = session.binding.clone();

        if matches!(frame, CoreFrame::Revoke) && matches!(reply, CoreFrame::Ok) {
            let mut revoked = final_binding;
            let _ = revoke_binding(&mut revoked, &bpath);
            router.revoke_peer(&session.peer_ep);
            drop(session);
            return Ok((revoked, reply));
        }

        self.store_parked_session(session).await;
        Ok((final_binding, reply))
    }

    async fn acquire_fresh_controller_session(
        &self,
        mut binding: HostBinding,
        bpath: &Path,
        fingerprint: Option<&str>,
        target_endpoint: Option<&IrohEndpointId>,
        sealer: Option<&dyn ControllerSealer>,
        router: &Arc<BusRouter>,
    ) -> CoreRpcResult<ParkedSession> {
        if let Some(parent) = bpath.parent() {
            kleya_net::storage::private_dir(parent)
                .map_err(|e| (BusErrorCode::Io, e.to_string()))?;
        }

        // 1. Greet matching held dials scheduled fairly via `Places` (`dials.rs`).
        if let Some(session) = self
            .try_greet_held_dials(&mut binding, bpath, fingerprint, sealer, router)
            .await?
        {
            return Ok(session);
        }

        // 2. If `node_endpoint` (or explicit `target_endpoint`) is known, dial the Node directly.
        if let Some(node_ep) = binding
            .node_endpoint
            .clone()
            .or_else(|| target_endpoint.cloned())
        {
            let ep =
                parse_endpoint_id(&node_ep).map_err(|e| (BusErrorCode::Invalid, e.to_string()))?;
            let (relay_hint, addr_hints) = router.peer_addr_hints(&ep).unwrap_or((None, vec![]));
            let addr = build_endpoint_addr(&node_ep, relay_hint.as_deref(), &addr_hints)
                .map_err(|e| (BusErrorCode::Invalid, e.to_string()))?;
            if let Ok(Ok(conn)) = tokio::time::timeout(
                CORE_CONNECT_TIMEOUT,
                dial_alpn(router.endpoint(), addr, &AlpnName::core_v1()),
            )
            .await
            {
                let mut admission = ControllerAdmission {
                    binding: &mut binding,
                    binding_path: bpath,
                    fingerprint,
                    sealer,
                    local_revision: LOCAL_REVISION,
                    allow_revision_mismatch: kleya_net::revision::mismatch_allowed(),
                };
                match controller_handshake(&conn, &mut admission).await {
                    Ok(Some((ch, _boot))) => {
                        return Ok(build_parked_session(binding, conn, ch, router));
                    }
                    Ok(None) => conn.close(0u32.into(), b"unmatched"),
                    Err(e) => return Err((BusErrorCode::Unauthorized, e.to_string())),
                }
            }
        }

        // 3. Wait up to `CORE_CONNECT_TIMEOUT` for an incoming Node dial to arrive in `Held`.
        let deadline = Instant::now() + CORE_CONNECT_TIMEOUT;
        while Instant::now() < deadline {
            let wait = deadline.saturating_duration_since(Instant::now());
            let notified = self.runtime.held_notify.notified();
            if tokio::time::timeout(wait, notified).await.is_err() {
                break;
            }
            if let Some(session) = self
                .try_greet_held_dials(&mut binding, bpath, fingerprint, sealer, router)
                .await?
            {
                return Ok(session);
            }
        }

        Err((
            BusErrorCode::Io,
            "timed out waiting for authenticated kleya/core/1 session".into(),
        ))
    }

    async fn try_greet_held_dials(
        &self,
        binding: &mut HostBinding,
        bpath: &Path,
        fingerprint: Option<&str>,
        sealer: Option<&dyn ControllerSealer>,
        router: &Arc<BusRouter>,
    ) -> CoreRpcResult<Option<ParkedSession>> {
        let want_ep = binding
            .node_endpoint
            .as_ref()
            .and_then(|id| parse_endpoint_id(id).ok());
        let mut places: Places<()> = Places::new(Instant::now());

        loop {
            let next_conn = {
                let now = Instant::now();
                let mut held = self
                    .runtime
                    .held
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                held.prune(now, WAITING_DIALS_MAX);
                places.retain(now, |()| false);
                match places.plan(&held, want_ep.as_ref(), now) {
                    Plan::Start { dial, wanted, .. } => {
                        let entry = held.take(dial);
                        entry.map(|e| {
                            places.begin(e.source, wanted, (), now);
                            e.dial
                        })
                    }
                    Plan::Wait(_) => None,
                }
            };
            let Some(conn) = next_conn else {
                return Ok(None);
            };
            let mut admission = ControllerAdmission {
                binding,
                binding_path: bpath,
                fingerprint,
                sealer,
                local_revision: LOCAL_REVISION,
                allow_revision_mismatch: kleya_net::revision::mismatch_allowed(),
            };
            match controller_handshake(&conn, &mut admission).await {
                Ok(Some((ch, _boot))) => {
                    return Ok(Some(build_parked_session(
                        binding.clone(),
                        conn,
                        ch,
                        router,
                    )));
                }
                Ok(None) => {
                    conn.close(0u32.into(), b"unmatched");
                }
                Err(e) => {
                    conn.close(4u32.into(), b"rejected");
                    return Err((BusErrorCode::Unauthorized, e.to_string()));
                }
            }
        }
    }
}

fn build_parked_session(
    binding: HostBinding,
    conn: Connection,
    ch: CoreControl,
    router: &Arc<BusRouter>,
) -> ParkedSession {
    let peer_ep = conn.remote_id();
    let pqc = binding
        .node_pqc
        .clone()
        .unwrap_or_else(|| Blake3Digest::from_bytes(&[0u8; 32]));
    router.mark_peer_paired(peer_ep, pqc);
    let hb_conn = conn.clone();
    let hb_task = tokio::spawn(async move {
        let _ = heartbeat(&hb_conn, true).await;
    });
    ParkedSession {
        binding,
        peer_ep,
        conn,
        ch,
        heartbeat_abort: hb_task.abort_handle(),
        router: Arc::clone(router),
    }
}

async fn send_controller_core_frame(
    session: &mut ParkedSession,
    frame: &CoreFrame,
    install_payload: Option<&[u8]>,
) -> CoreRpcResult<CoreFrame> {
    tokio::time::timeout(CORE_RPC_TIMEOUT, async {
        session
            .ch
            .send(frame)
            .await
            .map_err(|e| (BusErrorCode::Io, e.to_string()))?;
        if matches!(frame, CoreFrame::InstallCapability { .. }) {
            let bytes = install_payload.ok_or_else(|| {
                (
                    BusErrorCode::Invalid,
                    "install-capability requires binary payload bytes".into(),
                )
            })?;
            let mut uni = session
                .conn
                .open_uni()
                .await
                .map_err(|e| (BusErrorCode::Io, e.to_string()))?;
            tokio::io::AsyncWriteExt::write_all(&mut uni, bytes)
                .await
                .map_err(|e| (BusErrorCode::Io, e.to_string()))?;
            uni.finish()
                .map_err(|e| (BusErrorCode::Io, e.to_string()))?;
        }
        session
            .ch
            .receive()
            .await
            .map_err(|e| (BusErrorCode::Stale, e.to_string()))
    })
    .await
    .map_err(|_| (BusErrorCode::Stale, "kleya/core/1 request timed out".into()))?
}

#[async_trait]
impl CoreSessionHandler for DaemonCoreHandler {
    async fn handle_incoming_core(&self, source: Source, conn: Connection, router: Arc<BusRouter>) {
        // If this host has a Node `state_dir/binding.json` whose pinned `controller` matches the
        // incoming peer, execute the Node-side post-quantum handshake and session loop directly.
        let node_binding_path = self.state_dir.join("binding.json");
        let incoming_peer = IrohEndpointId::from_bytes(conn.remote_id().as_bytes());
        let matches_node_controller = load_host_binding(&node_binding_path)
            .ok()
            .flatten()
            .is_some_and(|b| b.controller == incoming_peer && b.state != HostBindingState::Revoked);

        if matches_node_controller {
            let _guard = self.runtime.node_lock.lock().await;
            if let Ok(Some(mut binding)) = load_host_binding(&node_binding_path) {
                if binding.controller == incoming_peer && binding.state != HostBindingState::Revoked
                {
                    if let Ok(true) = self
                        .run_node_core_session(
                            &conn,
                            &router,
                            &mut binding,
                            &node_binding_path,
                            &self.boot_id,
                        )
                        .await
                    {
                        if let Some(flag) = &self.update_ready {
                            flag.store(true, Ordering::SeqCst);
                        }
                        if let Some(cancel) = &self.cancel_on_update {
                            cancel.cancel();
                        }
                    }
                }
            }
            return;
        }

        // Otherwise, admit into the controller's bounded per-source fair `Held` queue (`WAITING_DIALS_MAX = 256`).
        {
            let mut held = self
                .runtime
                .held
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            held.hold(Instant::now(), source, conn);
        }
        self.runtime.held_notify.notify_waiters();
    }

    async fn handle_remote_core_request(
        &self,
        mut binding: HostBinding,
        frame: CoreFrame,
        options: RemoteCoreOptions,
        router: Arc<BusRouter>,
    ) -> std::result::Result<(HostBinding, CoreFrame), (BusErrorCode, String)> {
        if !options.direct_addrs.is_empty() {
            if let Some(ep_id) = binding
                .node_endpoint
                .as_ref()
                .or(options.target_endpoint.as_ref())
                .and_then(|id| parse_endpoint_id(id).ok())
            {
                router.set_peer_addr_hints(ep_id, None, options.direct_addrs.clone());
            }
        }
        let install_bytes = match options.install_binary_path.as_deref() {
            Some(path) => Some(read_install_binary_payload(Path::new(path))?),
            None => None,
        };
        let sealer_holder = if binding.state == HostBindingState::Pending
            && binding.enrollment == Enrollment::Secret
        {
            match (&self.bin_dir, binding.delivery_key.as_ref()) {
                (Some(bin_dir), Some(delivery_key)) => Some(ProcessControllerSealer::new(
                    bin_dir.clone(),
                    binding.provider.clone(),
                    delivery_key.clone(),
                    options
                        .provider_config
                        .clone()
                        .unwrap_or_else(|| serde_json::json!({})),
                )),
                _ => None,
            }
        } else {
            None
        };
        let sealer_ref = sealer_holder.as_ref().map(|s| s as &dyn ControllerSealer);

        if options.target_endpoint.is_some() && binding.node_endpoint.is_none() {
            return self
                .execute_remote_core_with_target(
                    &mut binding,
                    frame,
                    options.fingerprint.as_ref().map(Blake3Digest::as_str),
                    options.target_endpoint.as_ref(),
                    sealer_ref,
                    install_bytes.as_deref(),
                    router,
                )
                .await;
        }
        self.execute_remote_core_frame(
            binding,
            frame,
            options.fingerprint.as_ref().map(Blake3Digest::as_str),
            sealer_ref,
            install_bytes.as_deref(),
            router,
        )
        .await
    }
}

impl DaemonCoreHandler {
    #[allow(clippy::too_many_arguments)]
    async fn execute_remote_core_with_target(
        &self,
        binding: &mut HostBinding,
        frame: CoreFrame,
        fingerprint: Option<&str>,
        target_endpoint: Option<&IrohEndpointId>,
        sealer: Option<&dyn ControllerSealer>,
        install_payload: Option<&[u8]>,
        router: Arc<BusRouter>,
    ) -> CoreRpcResult<(HostBinding, CoreFrame)> {
        binding
            .validate()
            .and_then(|()| frame.validate())
            .map_err(|e| (BusErrorCode::Invalid, e.to_string()))?;
        let _guard = self.runtime.ctrl_lock.lock().await;
        let bpath = self.binding_path(binding);
        let mut session = self
            .acquire_fresh_controller_session(
                binding.clone(),
                &bpath,
                fingerprint,
                target_endpoint,
                sealer,
                &router,
            )
            .await?;
        let reply = send_controller_core_frame(&mut session, &frame, install_payload).await?;
        let final_binding = session.binding.clone();
        self.store_parked_session(session).await;
        Ok((final_binding, reply))
    }
}

fn read_install_binary_payload(path: &Path) -> CoreRpcResult<Vec<u8>> {
    let max =
        usize::try_from(kleya_ipc::protocol::CAPABILITY_BINARY_BYTES_MAX).unwrap_or(usize::MAX);
    let bytes = kleya_net::storage::read_bounded(path, max)
        .map_err(|e| (BusErrorCode::Invalid, e.to_string()))?;
    if bytes.is_empty() {
        return Err((
            BusErrorCode::Invalid,
            "install binary must not be empty".into(),
        ));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kleya_core::{CapabilityName, IpcVersion, PluginName};
    use kleya_ipc::{CapabilityAuthPolicy, CapabilityDescriptor, NodeKind, PrivateUnixListener};
    use kleya_net::{identity::HostIdentity, transport::bind_endpoint};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::mpsc;

    #[test]
    fn binding_path_prevents_traversal_and_separates_scopes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let handler = DaemonCoreHandler::new(tmp.path().to_path_buf());
        let id = HostIdentity::generate_ephemeral()?;
        let b1 = HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual")?,
            scope: "eu-west-1".into(),
            host_id: "box-1".into(),
            nonce: Blake3Digest::from_bytes(&[0x11; 32]),
            delivery_key: None,
            controller: id.endpoint_id(),
            node_endpoint: None,
            node_pqc: None,
            pairing_key: None,
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Pending,
        };
        let mut b2 = b1.clone();
        b2.scope = "us-east-1".into();

        let p1 = handler.binding_path(&b1);
        let p2 = handler.binding_path(&b2);
        assert_ne!(p1, p2);
        assert!(p1.starts_with(tmp.path().join("bindings").join("manual")));
        assert!(p2.starts_with(tmp.path().join("bindings").join("manual")));

        let mut traversal = b1;
        traversal.host_id = "../../escape".into();
        assert!(traversal.validate().is_err());
        Ok(())
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn capability_control_forwards_opaque_bytes_verbatim_without_parsing() -> Result<()> {
        let tmp = tempfile::tempdir_in("/tmp")?;
        let cap_sock = tmp.path().join("run").join("space-demo.sock");
        let cap_listener = PrivateUnixListener::bind(cap_sock.clone())?;

        // Mock capability socket echoing opaque non-JSON binary bytes with a prefix
        let cap_server = tokio::spawn(async move {
            let mut s = cap_listener.accept().await?;
            let len = s.read_u32().await? as usize;
            let mut req = vec![0u8; len];
            s.read_exact(&mut req).await?;
            let mut reply = b"ACK:".to_vec();
            reply.extend_from_slice(&req);
            let rlen = u32::try_from(reply.len()).unwrap();
            s.write_all(&rlen.to_be_bytes()).await?;
            s.write_all(&reply).await?;
            s.flush().await?;
            Ok::<_, Error>(())
        });

        let id = Arc::new(HostIdentity::generate_ephemeral()?);
        let ep = bind_endpoint(id.transport.clone(), vec![], true).await?;
        let router = BusRouter::new(ep, id.clone(), "testrev".into());
        let (tx, _rx) = mpsc::unbounded_channel();
        router
            .register_capability(
                CapabilityDescriptor {
                    capability: CapabilityName::new("spaces")?,
                    instance: "demo".into(),
                    alpn: AlpnName::space_v1(),
                    route_key: Some(Blake3Digest::from_bytes(&[0x33; 32])),
                    auth_policy: CapabilityAuthPolicy::CapabilityE2e,
                    control_socket: cap_sock.to_string_lossy().into_owned(),
                    revision: "testrev".into(),
                    ipc_version: IpcVersion::V1,
                },
                tx,
            )
            .map_err(|(_, m)| Error::Io(std::io::Error::other(m)))?;

        let mut binding = HostBinding {
            node_kind: NodeKind::BareMetal,
            provider: PluginName::new("manual")?,
            scope: "lab".into(),
            host_id: "box-1".into(),
            nonce: Blake3Digest::from_bytes(&[0x11; 32]),
            delivery_key: None,
            controller: id.endpoint_id(),
            node_endpoint: Some(id.endpoint_id()),
            node_pqc: Some(id.pqc_digest()),
            pairing_key: Some(Blake3Digest::from_bytes(&[0x22; 32])),
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Paired,
        };
        let bpath = tmp.path().join("binding.json");
        router.mark_peer_paired(id.iroh_id(), id.pqc_digest());

        let (c_half, n_half) = tokio::io::duplex(64 * 1024);
        let (c_rx, c_tx) = tokio::io::split(c_half);
        let (n_rx, n_tx) = tokio::io::split(n_half);
        let mut ctrl_ch = CoreControl { tx: c_tx, rx: c_rx };
        let mut node_ch = CoreControl { tx: n_tx, rx: n_rx };

        // Arbitrary binary (non-UTF8 / non-JSON) payload proving kleyad is zero-knowledge!
        let opaque_payload = vec![0x00, 0xFF, 0xDE, 0xAD, 0xBE, 0xEF];
        let client = async {
            ctrl_ch
                .send(&CoreFrame::CapabilityControl {
                    capability: CapabilityName::new("spaces")?,
                    instance: "demo".into(),
                    payload_b64: STANDARD.encode(&opaque_payload),
                })
                .await?;
            let reply = ctrl_ch.receive().await?;
            let CoreFrame::CapabilityControlReply { payload_b64 } = reply else {
                return Err(Error::Io(std::io::Error::other(
                    "expected CapabilityControlReply",
                )));
            };
            let decoded = STANDARD
                .decode(payload_b64)
                .map_err(|_| Error::Io(std::io::Error::other("bad b64")))?;
            let mut expected = b"ACK:".to_vec();
            expected.extend_from_slice(&opaque_payload);
            assert_eq!(decoded, expected);

            // Unknown capability instance returns NotFound cleanly
            ctrl_ch
                .send(&CoreFrame::CapabilityControl {
                    capability: CapabilityName::new("spaces")?,
                    instance: "missing".into(),
                    payload_b64: STANDARD.encode(b"hi"),
                })
                .await?;
            let missing = ctrl_ch.receive().await?;
            assert!(matches!(
                missing,
                CoreFrame::Error {
                    code: CoreErrorCode::NotFound,
                    ..
                }
            ));

            // Revoke persists Revoked state, unmarks peer, and closes session
            ctrl_ch.send(&CoreFrame::Revoke).await?;
            assert_eq!(ctrl_ch.receive().await?, CoreFrame::Ok);
            Ok::<_, Error>(())
        };

        let server = serve_core_session(None, &mut node_ch, &router, None, &mut binding, &bpath);
        tokio::try_join!(client, server)?;
        assert_eq!(binding.state, HostBindingState::Revoked);
        assert!(router.verified_paired_pqc(&id.iroh_id()).is_none());
        assert_eq!(
            load_host_binding(&bpath)?.map(|b| b.state),
            Some(HostBindingState::Revoked)
        );
        cap_server
            .await
            .map_err(|_| Error::Io(std::io::Error::other("join")))??;
        Ok(())
    }
}
