//! `kleya/core/1` authenticated session loop, held-dial fairness scheduling,
//! 16-session `Park`/`Parked` caching, zero-knowledge `CoreFrame::CapabilityControl`
//! forwarding, capability supervision dispatch, and `RemoteCoreRequest` bridging.

use crate::{
    push::{self, failure, receive_binary, within, CoreRpcResult, PushSource, CORE_RPC_TIMEOUT},
    supervision::CapabilitySupervisor,
    turns::RequestTurns,
    update::CoreUpdater,
    LOCAL_REVISION,
};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use kleya_core::{
    limits::{CORE_SETUPS_MAX, NODES_ASKED_AT_ONCE, REMOTE_REASON_CHARS_MAX},
    remote::Enrollment,
    AlpnName, Blake3Digest, Error, IrohEndpointId, Result,
};
use kleya_ipc::{
    BusErrorCode, CoreErrorCode, CoreFrame, HostBinding, HostBindingState, RemoteCoreOptions,
    FRAME_MAX,
};
use kleya_net::{
    dials::{Held, Places, Plan, Source, STALE_DIAL_TIMEOUT, WAITING_DIALS_MAX},
    enroll_helper::{ControllerSealer, EnrollOpener, ProcessControllerSealer, ProcessEnrollOpener},
    handshake::{
        controller_handshake, node_handshake, AdmissionPurpose, ControllerAdmission,
        ControllerSession, CoreControl, HandshakeFailure,
    },
    identity::{load_host_binding, random_32},
    leaving::Commitments,
    parse_endpoint_id,
    peers::CoreRegistration,
    records::{TrustRecord, TrustRecords, NODE_RECORDS_DIR},
    router::{
        forward_capability_control, BusRouter, CoreSessionHandler, RemoteCoreAnswer, RevokedHost,
    },
    transport::{
        build_endpoint_addr, dial_alpn, dial_alpn_restricted, heartbeat, CLOSE_DRAIN_TIMEOUT,
    },
    Connection, EndpointId,
};
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{sync::Notify, task::AbortHandle, time::Instant};

/// Maximum cached idle `kleya/core/1` controller sessions (`02-transport-and-alpn-router.md`).
pub const MAX_PARKED_SESSIONS: usize = 16;

/// `Park` -> `Parked` liveness probe deadline before reusing a cached session (3 seconds).
pub const PARK_PROBE_TIMEOUT: Duration = Duration::from_secs(3);

const CORE_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const REJECTED_CLOSE_CODE: u32 = 4;
const BINDING_PATH_CONTEXT: &str = "kleya 2026-12-21 host-binding path v1";

const _: () = assert!(MAX_PARKED_SESSIONS == 16);
const _: () = assert!(MAX_PARKED_SESSIONS < CORE_SETUPS_MAX);
// A command that asks several Nodes finds the session of each again.
const _: () = assert!(NODES_ASKED_AT_ONCE <= MAX_PARKED_SESSIONS);
const _: () = assert!(PARK_PROBE_TIMEOUT.as_secs() == 3);
const _: () = assert!(PARK_PROBE_TIMEOUT.as_secs() < CORE_RPC_TIMEOUT.as_secs());

/// What the frames of one Node-side session act on.
#[derive(Clone, Copy)]
pub struct NodeServices<'a> {
    /// Connection of the session, on which pushed binaries arrive.
    pub conn: Option<&'a Connection>,
    /// Local capability bus.
    pub router: &'a Arc<BusRouter>,
    /// Installs and controls capability units.
    pub supervisor: Option<&'a Arc<CapabilitySupervisor>>,
    /// Installs a new `kleyad`.
    pub updater: Option<&'a CoreUpdater>,
}

/// Execute one authenticated `kleya/core/1` Node-side session loop, forwarding
/// `CoreFrame::CapabilityControl` opaquely to `<run>/caps/<cap>/<instance>.sock`
/// without parsing or decrypting capability payloads.
pub async fn serve_core_session<
    W: tokio::io::AsyncWrite + Unpin,
    R: tokio::io::AsyncRead + Unpin,
>(
    services: NodeServices<'_>,
    ch: &mut CoreControl<W, R>,
    binding: &mut HostBinding,
    record: TrustRecord<'_>,
) -> Result<()> {
    loop {
        let Ok(frame) = ch.receive().await else {
            return Ok(());
        };
        if let Err(e) = frame.validate() {
            // Every refusal of a binary has the code `io`, whatever is wrong with it.
            let code = if frame.carries_binary() {
                CoreErrorCode::Io
            } else {
                CoreErrorCode::Invalid
            };
            ch.send(&refused(code, &e)).await?;
            continue;
        }
        if matches!(frame, CoreFrame::Revoke) {
            match record.revoke(binding) {
                Ok(()) => {
                    if let Ok(ep) = parse_endpoint_id(&binding.controller) {
                        services.router.revoke_controller(&ep, services.conn);
                    }
                    services.router.tell_controller_revoked();
                    let _ = ch.send(&CoreFrame::Ok).await;
                    // The controller closes once it has the reply. Closing before that could
                    // drop a reply that is still on its way.
                    if let Some(conn) = services.conn {
                        let _ = within(CLOSE_DRAIN_TIMEOUT, conn.closed()).await;
                        conn.close(0u32.into(), b"revoked");
                    }
                    return Ok(());
                }
                Err(e) => {
                    ch.send(&refused(CoreErrorCode::Io, &e)).await?;
                    continue;
                }
            }
        }
        let updates_core = matches!(frame, CoreFrame::InstallCore { .. });
        let reply = dispatch_node_core_frame(frame, services).await;
        let sent = ch.send(&reply).await;
        if updates_core && reply == CoreFrame::Ok {
            // The restart is committed and does not depend on this session.
            return sent;
        }
        sent?;
    }
}

fn refused(code: CoreErrorCode, error: &Error) -> CoreFrame {
    CoreFrame::Error {
        code,
        reason: sanitize_reason(error),
    }
}

fn acknowledge(outcome: Result<()>) -> CoreFrame {
    match outcome {
        Ok(()) => CoreFrame::Ok,
        Err(e) => refused(CoreErrorCode::Io, &e),
    }
}

fn unavailable(reason: &str) -> CoreFrame {
    CoreFrame::Error {
        code: CoreErrorCode::NotFound,
        reason: reason.to_owned(),
    }
}

async fn dispatch_node_core_frame(frame: CoreFrame, services: NodeServices<'_>) -> CoreFrame {
    let NodeServices {
        router, supervisor, ..
    } = services;
    match (frame, supervisor) {
        (CoreFrame::Park, _) => CoreFrame::Parked,
        (CoreFrame::ListCapabilities, _) => CoreFrame::Capabilities {
            capabilities: router.list_capabilities(),
        },
        (
            CoreFrame::CapabilityControl {
                capability,
                instance,
                payload_b64,
            },
            _,
        ) => {
            let kept = match supervisor.filter(|_| capability.as_str() == "spaces") {
                Some(sup) => sup.has_store_of(&instance).await,
                None => false,
            };
            handle_capability_control(router, (&capability, &instance), &payload_b64, kept).await
        }
        (
            CoreFrame::EnableCapability {
                capability,
                instance,
            },
            Some(sup),
        ) if capability.as_str() == "spaces" && instance != "default" => {
            acknowledge(sup.start_space(&instance, router).await)
        }
        (
            CoreFrame::EnableCapability {
                capability,
                instance,
            },
            Some(sup),
        ) => acknowledge(sup.enable(&capability, &instance).await),
        (
            CoreFrame::DisableCapability {
                capability,
                instance,
            },
            Some(sup),
        ) => acknowledge(sup.disable(&capability, &instance).await),
        (frame @ CoreFrame::InstallCore { .. }, _) => install_core(frame, services).await,
        (frame @ CoreFrame::InstallCapability { .. }, Some(sup)) => {
            install_capability(frame, services, sup).await
        }
        (
            CoreFrame::EnableCapability { .. }
            | CoreFrame::DisableCapability { .. }
            | CoreFrame::InstallCapability { .. },
            None,
        ) => unavailable("capability supervision unavailable"),
        _ => CoreFrame::Error {
            code: CoreErrorCode::Invalid,
            reason: "unexpected core control frame".into(),
        },
    }
}

/// Install a new `kleyad` from the session's next unidirectional stream. After `Ok` the restart
/// follows whatever happens to the session.
async fn install_core(frame: CoreFrame, services: NodeServices<'_>) -> CoreFrame {
    let CoreFrame::InstallCore {
        size,
        blake3,
        revision,
    } = frame
    else {
        return acknowledge(Err(failure("not an install-core frame")));
    };
    let (Some(conn), Some(updater)) = (services.conn, services.updater) else {
        return acknowledge(Err(failure("this kleyad cannot replace itself")));
    };
    let received = updater
        .receive(conn.accept_uni(), size, &blake3, &revision)
        .await;
    acknowledge(received.and_then(|staged| {
        // The restart would end the installation of a capability before its rollback.
        let replacing = services
            .supervisor
            .map(|s| s.claim_replacement())
            .transpose()?;
        let conn = conn.clone();
        updater.commit(staged, &revision, async move {
            conn.closed().await;
        })?;
        // This process installs nothing more, so that the restart cannot cut it short.
        if let Some(permit) = replacing {
            permit.forget();
        }
        Ok(())
    }))
}

/// Install a capability binary from the session's next unidirectional stream. Once the binary has
/// arrived, its installation runs to the end, with the rollback, whatever happens to the session.
async fn install_capability(
    frame: CoreFrame,
    services: NodeServices<'_>,
    supervisor: &Arc<CapabilitySupervisor>,
) -> CoreFrame {
    let CoreFrame::InstallCapability {
        capability,
        size,
        blake3,
        revision,
        restart_mode,
    } = frame
    else {
        return acknowledge(Err(failure("not an install-capability frame")));
    };
    let Some(conn) = services.conn else {
        return acknowledge(Err(failure("install-capability needs a connection")));
    };
    let received = receive_binary(conn.accept_uni(), supervisor.bin_dir(), size, &blake3).await;
    let staged = match received {
        Ok(staged) => staged,
        Err(e) => return acknowledge(Err(e)),
    };
    let (supervisor, router) = (Arc::clone(supervisor), Arc::clone(services.router));
    let installing = tokio::spawn(async move {
        let installed = supervisor
            .install_binary(&capability, staged, &revision, restart_mode, &router)
            .await;
        if let Err(error) = &installed {
            tracing::warn!(%error, %capability, "pushed capability was not installed");
        }
        installed
    });
    let ended = installing.await;
    acknowledge(ended.unwrap_or_else(|_| Err(failure("the installation ended unexpectedly"))))
}

/// Forward one request to a capability.
///
/// `not-found` tells the controller that a Space has nothing to lose here, so that is not the
/// answer for one that has `kept` a local store although its daemon does not run.
async fn handle_capability_control(
    router: &BusRouter,
    (capability, instance): (&kleya_core::CapabilityName, &str),
    payload_b64: &str,
    kept: bool,
) -> CoreFrame {
    if kleya_ipc::validate_instance_id(instance).is_err() {
        return CoreFrame::Error {
            code: CoreErrorCode::Invalid,
            reason: "invalid capability instance identifier".into(),
        };
    }
    let Some(desc) = router.find_capability(capability, instance) else {
        if kept {
            return CoreFrame::Error {
                code: CoreErrorCode::Io,
                reason: format!(
                    "the daemon of space '{instance}' is not running, and its local store may \
                     have edits that are not stored in the bucket"
                ),
            };
        }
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
    let visible = text.chars().filter(|c| !c.is_control());
    let cleaned: String = visible.take(REMOTE_REASON_CHARS_MAX).collect();
    if cleaned.is_empty() {
        "internal error".into()
    } else {
        cleaned
    }
}

/// A connection on which the controller side of the handshake is complete. Its peer has no role.
pub(crate) struct Greeted {
    pub(crate) conn: Connection,
    pub(crate) session: ControllerSession,
}

impl Greeted {
    pub(crate) fn reject(self) {
        self.conn.close(REJECTED_CLOSE_CODE.into(), b"rejected");
    }
}

/// A session with a Node of this host, in use by a request or parked.
pub(crate) struct ParkedSession {
    binding: HostBinding,
    node_revision: String,
    conn: Connection,
    ch: CoreControl,
    heartbeat_abort: AbortHandle,
    registration: CoreRegistration,
}

impl ParkedSession {
    pub(crate) fn new(
        binding: HostBinding,
        greeted: Greeted,
        registration: CoreRegistration,
    ) -> Self {
        let Greeted { conn, session } = greeted;
        let hb_conn = conn.clone();
        let hb_task = tokio::spawn(async move {
            let _ = heartbeat(&hb_conn, true).await;
        });
        Self {
            binding,
            node_revision: session.node_revision,
            conn,
            ch: session.control,
            heartbeat_abort: hb_task.abort_handle(),
            registration,
        }
    }

    pub(crate) fn peer(&self) -> EndpointId {
        self.conn.remote_id()
    }

    pub(crate) fn binding(&self) -> &HostBinding {
        &self.binding
    }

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

    fn answer(&self, frame: CoreFrame) -> RemoteCoreAnswer {
        RemoteCoreAnswer {
            binding: self.binding.clone(),
            frame,
            node_revision: self.node_revision.clone(),
        }
    }
}

impl Drop for ParkedSession {
    fn drop(&mut self) {
        self.heartbeat_abort.abort();
        self.conn.close(0u32.into(), b"parked session closed");
    }
}

pub(crate) struct ControllerRuntime {
    node_lock: tokio::sync::Mutex<()>,
    /// The connection from this host's controller that waits for `node_lock`.
    node_waiting: Mutex<Option<Connection>>,
    pub(crate) turns: RequestTurns,
    held: Mutex<Held<Connection>>,
    held_notify: Notify,
    pub(crate) parked: tokio::sync::Mutex<VecDeque<ParkedSession>>,
}

impl Default for ControllerRuntime {
    fn default() -> Self {
        Self {
            node_lock: tokio::sync::Mutex::new(()),
            node_waiting: Mutex::new(None),
            turns: RequestTurns::default(),
            held: Mutex::new(Held::new(WAITING_DIALS_MAX, STALE_DIAL_TIMEOUT)),
            held_notify: Notify::new(),
            parked: tokio::sync::Mutex::new(VecDeque::new()),
        }
    }
}

impl ControllerRuntime {
    fn held(&self) -> MutexGuard<'_, Held<Connection>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn node_waiting(&self) -> MutexGuard<'_, Option<Connection>> {
        let waiting = self.node_waiting.lock();
        waiting.unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait until the previous session with this host's controller has ended. A newer connection
    /// replaces the one that waits, which is closed. `None` if `conn` was closed meanwhile.
    async fn node_turn(&self, conn: &Connection) -> Option<tokio::sync::MutexGuard<'_, ()>> {
        if let Some(older) = self.node_waiting().replace(conn.clone()) {
            older.close(REJECTED_CLOSE_CODE.into(), b"replaced");
        }
        let turn = tokio::select! {
            turn = self.node_lock.lock() => Some(turn),
            _ = conn.closed() => None,
        };
        let mut waiting = self.node_waiting();
        let id = conn.stable_id();
        if waiting.as_ref().is_some_and(|c| c.stable_id() == id) {
            *waiting = None;
        }
        turn.filter(|_| conn.close_reason().is_none())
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
    /// Optional updater for `InstallCore`, which also confirms a pushed `kleyad`.
    pub updater: Option<Arc<CoreUpdater>>,
    /// Per-process boot identifier announced in `CoreFrame::Hello`.
    pub boot_id: String,
    /// Build revision announced on `kleya/core/1` (default [`LOCAL_REVISION`]).
    pub revision: String,
    /// Admit Nodes of other revisions for every frame (`KLEYA_ALLOW_REVISION_MISMATCH=1`).
    pub allow_revision_mismatch: bool,
    /// Lock on `binding.json` and `bindings/`.
    pub(crate) records: TrustRecords,
    pub(crate) runtime: ControllerRuntime,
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
            updater: None,
            boot_id,
            revision: LOCAL_REVISION.to_owned(),
            allow_revision_mismatch: kleya_net::revision::mismatch_allowed(),
            records: TrustRecords::default(),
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
            .join(NODE_RECORDS_DIR)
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
        let mut held = self.runtime.held();
        held.prune(Instant::now());
        held.dials.len()
    }

    /// Number of requests that set up a session now, at most [`CORE_SETUPS_MAX`].
    #[must_use]
    pub fn session_setup_count(&self) -> usize {
        self.runtime.turns.setups()
    }

    /// Number of requests to Nodes that are under way or wait, without a push that has a session.
    #[must_use]
    pub fn request_count(&self) -> usize {
        self.runtime.turns.requests()
    }

    /// Whether a new `kleyad` is installed and this one only waits for its restart.
    #[must_use]
    pub fn update_ready(&self) -> bool {
        self.updater.as_ref().is_some_and(|u| u.update_ready())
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
        router: &Arc<BusRouter>,
        binding: &mut HostBinding,
        binding_path: &Path,
        boot: &str,
    ) -> Result<()> {
        // The registration ends the controller's role however this session ends.
        let (mut ch, _registration) = self
            .open_node_session(conn, router, binding, binding_path, boot)
            .await
            .inspect_err(|_| conn.close(REJECTED_CLOSE_CODE.into(), b"rejected"))?;
        let record = self.records.at(binding_path);
        let services = NodeServices {
            conn: Some(conn),
            router,
            supervisor: self.supervisor.as_ref(),
            updater: self.updater.as_deref(),
        };
        let hb_conn = conn.clone();
        let hb = tokio::spawn(async move { heartbeat(&hb_conn, false).await });
        let hb_abort = hb.abort_handle();
        let res = tokio::select! {
            r = serve_core_session(services, &mut ch, binding, record) => r,
            hb_res = hb => hb_res.unwrap_or_else(|_| Ok(())),
        };
        hb_abort.abort();
        res
    }

    /// Complete the handshake with this host's controller, which confirms a pushed `kleyad`, and
    /// give the controller its role.
    async fn open_node_session(
        &self,
        conn: &Connection,
        router: &BusRouter,
        binding: &mut HostBinding,
        binding_path: &Path,
        boot: &str,
    ) -> Result<(CoreControl, CoreRegistration)> {
        let restarting = || failure("kleyad is restarting into an update");
        if self.update_ready() {
            return Err(restarting());
        }
        let opener = self.resolve_opener(binding);
        let ch = node_handshake(
            conn,
            router.identity(),
            binding,
            self.records.at(binding_path),
            boot,
            &self.revision,
            opener.as_deref(),
        )
        .await?;
        // Another session may have installed an update during the handshake.
        if self.update_ready() {
            return Err(restarting());
        }
        let registration = self.admit_controller(conn, binding, binding_path, router)?;
        if let Some(updater) = &self.updater {
            updater.seat().confirm()?;
        }
        assert_eq!(binding.state, HostBindingState::Paired);
        Ok((ch, registration))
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

    pub(crate) async fn store_parked_session(&self, session: ParkedSession) {
        let mut parked = self.runtime.parked.lock().await;
        if !session.registration.is_active() {
            // The Node was revoked during the request.
            return;
        }
        parked.push_back(session);
        while parked.len() > MAX_PARKED_SESSIONS {
            parked.pop_front();
        }
    }

    /// Establish a controller-side authenticated `kleya/core/1` session (via parked reuse,
    /// held-dial greeting fairness, or direct `EndpointId` dialing) and execute one `CoreFrame`
    /// (plus the binary stream of `InstallCore` and `InstallCapability`).
    pub async fn execute_remote_core_frame(
        &self,
        mut call: CoreCall<'_>,
        router: Arc<BusRouter>,
    ) -> CoreRpcResult<RemoteCoreAnswer> {
        call.validate()?;
        if self.update_ready() {
            let reason = "kleyad is restarting into an update";
            return Err((BusErrorCode::Io, reason.into()));
        }
        if call.frame == CoreFrame::Revoke {
            // This host has revoked the Node already, and the Node has yet to hear of it.
            let _whole = call.commitments.begin();
            return self.notify_revoked(&call, &router).await;
        }
        let bpath = self.binding_path(&call.binding);
        let named = call.binding.node_endpoint.as_ref().or(call.target_endpoint);
        let wish = self.runtime.turns.wish(endpoint_of(named)?);
        // See `turns` for the order. The record is read under the first turn, because the request
        // before this one may have paired the Node, and again after the second, because the Node
        // may have been revoked meanwhile.
        let handle_turn = self.runtime.turns.handle(&call.binding).await;
        let node = self.expected_node(&call, &bpath, &router)?;
        let endpoint_turn = self.runtime.turns.endpoint(node).await;
        let mut session = self.controller_session(&call, &bpath, &router).await?;
        // Up to here the request has changed nothing on the Node. From here on the Node may act on
        // the frame, and would stop half way if its session ended with the client.
        let _acting = (!call.frame.only_asks()).then(|| call.commitments.begin());

        if let Some(binary) = call.binary.take() {
            // A transfer can take minutes. Other requests to this Node proceed meanwhile.
            drop((endpoint_turn, handle_turn, wish));
            let body = push::send_body(session.conn.open_uni(), binary);
            let frame = push::push(&mut session.ch, &call.frame, body).await?;
            // A refused push can leave a stream open that the next push on this session would
            // mistake for its own, so the session ends here.
            return Ok(session.answer(frame));
        }

        let reply = push::request(&mut session.ch, &call.frame).await?;
        let answer = session.answer(reply);
        if session.node_revision == self.revision || self.allow_revision_mismatch {
            self.store_parked_session(session).await;
        }
        Ok(answer)
    }

    /// Endpoint of the Node that `call` is about, if the binding pins one or the request names it.
    fn expected_node(
        &self,
        call: &CoreCall<'_>,
        bpath: &Path,
        router: &BusRouter,
    ) -> CoreRpcResult<Option<EndpointId>> {
        let enrolls = call.enrolls_at().is_some();
        let binding = self.unrevoked_binding(&call.binding, bpath, enrolls, router)?;
        endpoint_of(binding.node_endpoint.as_ref().or(call.target_endpoint))
    }

    /// Reuse the parked session for this binding or open a new one.
    async fn controller_session(
        &self,
        call: &CoreCall<'_>,
        bpath: &Path,
        router: &Arc<BusRouter>,
    ) -> CoreRpcResult<ParkedSession> {
        let enrolls = call.enrolls_at().is_some();
        let mut binding = self.unrevoked_binding(&call.binding, bpath, enrolls, router)?;
        if !enrolls {
            if let Some(reused) = self.try_take_parked_session(&binding).await {
                return Ok(reused);
            }
        }
        let greeted = self
            .acquire_fresh_controller_session(&mut binding, call, bpath, router)
            .await?;
        self.admit_node(greeted, binding, bpath, router)
    }

    /// Complete a handshake with the Node of `binding` on a new connection. The caller has the
    /// turns of the Node. The place, and the turn of an enrollment, end with this call.
    pub(crate) async fn acquire_fresh_controller_session(
        &self,
        binding: &mut HostBinding,
        call: &CoreCall<'_>,
        bpath: &Path,
        router: &Arc<BusRouter>,
    ) -> CoreRpcResult<Greeted> {
        if let Some(parent) = bpath.parent() {
            kleya_net::storage::private_dir(parent)
                .map_err(|e| (BusErrorCode::Io, e.to_string()))?;
        }

        let enrolls = binding.node_endpoint.is_none();
        let setup = self.runtime.turns.setup(enrolls).await;
        let _setup = setup.map_err(|e| (BusErrorCode::Io, e.to_string()))?;
        if call.purpose() == AdmissionPurpose::Session {
            // The Node may have been revoked during the wait. It is not even dialed then.
            self.unrevoked_binding(&call.binding, bpath, enrolls, router)?;
        }

        // 1. Greet matching held dials scheduled fairly via `Places` (`dials.rs`).
        let deadline = Instant::now() + CORE_CONNECT_TIMEOUT;
        if let Some(session) = self
            .try_greet_held_dials(binding, call, bpath, router, deadline)
            .await?
        {
            return Ok(session);
        }

        // 2. If `node_endpoint` (or explicit `target_endpoint`) is known, dial the Node directly.
        let known = binding.node_endpoint.as_ref().or(call.target_endpoint);
        if let Some(node_ep) = known.cloned() {
            if let Some(conn) = dial_node(&node_ep, call.purpose(), router).await? {
                if let Some(session) = self.greet(conn, binding, call, bpath, router).await? {
                    return Ok(session);
                }
            }
        }

        // 3. Wait up to `CORE_CONNECT_TIMEOUT` for an incoming Node dial to arrive in `Held`.
        self.await_held_dial(binding, call, bpath, router).await
    }

    /// Greet what is held and what arrives, until the Node is found or the time is over.
    async fn await_held_dial(
        &self,
        binding: &mut HostBinding,
        call: &CoreCall<'_>,
        bpath: &Path,
        router: &Arc<BusRouter>,
    ) -> CoreRpcResult<Greeted> {
        let deadline = Instant::now() + CORE_CONNECT_TIMEOUT;
        while Instant::now() < deadline {
            // Both begin before the look at what is held, so that nothing falls between the two.
            let arrival = self.runtime.held_notify.notified();
            let released = self.runtime.turns.endpoint_released();
            if let Some(session) = self
                .try_greet_held_dials(binding, call, bpath, router, deadline)
                .await?
            {
                return Ok(session);
            }
            tokio::select! {
                () = arrival => {}
                // An enrollment may greet the connections of that endpoint now.
                () = released, if binding.node_endpoint.is_none() => {}
                () = tokio::time::sleep_until(deadline) => break,
            }
        }
        Err((
            BusErrorCode::NoAnswer,
            "no connection with the Node was reached in time".into(),
        ))
    }

    /// Greet the held connections that can be the Node of `binding`, one after another.
    ///
    /// A request that knows the endpoint takes no other connection. An enrollment takes every one
    /// except those of Nodes that another request wants at this moment. No greeting begins after
    /// `deadline`: a peer that is silent on one connection after another would keep the request,
    /// and all that wait for it, for ever.
    async fn try_greet_held_dials(
        &self,
        binding: &mut HostBinding,
        call: &CoreCall<'_>,
        bpath: &Path,
        router: &Arc<BusRouter>,
        deadline: Instant,
    ) -> CoreRpcResult<Option<Greeted>> {
        let pinned = endpoint_of(binding.node_endpoint.as_ref())?;
        // The endpoint whose turn this request has.
        let own = endpoint_of(binding.node_endpoint.as_ref().or(call.target_endpoint))?;
        let admits = |conn: &Connection| {
            let peer = conn.remote_id();
            own == Some(peer) || pinned.is_none() && !self.runtime.turns.wants(&peer)
        };
        let mut places: Places<()> = Places::new(Instant::now());

        while Instant::now() < deadline {
            let next_conn = {
                let now = Instant::now();
                let mut held = self.runtime.held();
                held.prune(now);
                places.retain(now, |()| false);
                match places.plan(&held, pinned.as_ref(), admits, now) {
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
            if let Some(session) = self.greet(conn, binding, call, bpath, router).await? {
                return Ok(Some(session));
            }
        }
        Ok(None)
    }

    /// Run the controller side of the handshake on `conn`. `Ok(None)` means that the peer is not
    /// the bound Node.
    async fn greet(
        &self,
        conn: Connection,
        binding: &mut HostBinding,
        call: &CoreCall<'_>,
        bpath: &Path,
        router: &Arc<BusRouter>,
    ) -> CoreRpcResult<Option<Greeted>> {
        let enrolls = binding.state == HostBindingState::Pending;
        let mut admission = ControllerAdmission {
            binding,
            record: self.records.at(bpath),
            purpose: call.purpose(),
            fingerprint: call.fingerprint,
            sealer: call.sealer,
            local_revision: &self.revision,
            allow_revision_mismatch: call.allow_revision_mismatch || self.allow_revision_mismatch,
            commitments: call.commitments.clone(),
        };
        let outcome = controller_handshake(&conn, &mut admission).await;
        if enrolls && binding.state == HostBindingState::Paired {
            self.accept_paired_again(binding, bpath, &conn.remote_id(), router);
            self.drop_replaced_sessions(binding).await;
        }
        match outcome {
            Ok(Some(session)) => Ok(Some(Greeted { conn, session })),
            Ok(None) => {
                conn.close(0u32.into(), b"unmatched");
                Ok(None)
            }
            Err(e) => {
                conn.close(REJECTED_CLOSE_CODE.into(), b"rejected");
                Err((handshake_error_code(&e), e.to_string()))
            }
        }
    }
}

/// One request of the local `kleya` to a remote `kleyad`.
pub struct CoreCall<'a> {
    /// Trust record of the Node.
    pub binding: HostBinding,
    /// Frame to send once the session is authenticated.
    pub frame: CoreFrame,
    /// Expected host fingerprint (for pending `fingerprint` enrollment).
    pub fingerprint: Option<&'a str>,
    /// Endpoint to dial while the binding names none.
    pub target_endpoint: Option<&'a IrohEndpointId>,
    /// Sealer for pending `secret` enrollment.
    pub sealer: Option<&'a dyn ControllerSealer>,
    /// Binary that `InstallCore` or `InstallCapability` announces.
    pub binary: Option<PushSource>,
    /// Admit a paired Node of another revision for this request.
    pub allow_revision_mismatch: bool,
    /// Held by the parts that go on although the client has left.
    pub commitments: Commitments,
}

impl CoreCall<'_> {
    /// A request without any option.
    #[must_use]
    pub fn new(binding: HostBinding, frame: CoreFrame) -> Self {
        Self {
            binding,
            frame,
            fingerprint: None,
            target_endpoint: None,
            sealer: None,
            binary: None,
            allow_revision_mismatch: false,
            commitments: Commitments::default(),
        }
    }

    /// Endpoint of a Node that has no endpoint in its binding yet.
    fn enrolls_at(&self) -> Option<&IrohEndpointId> {
        self.target_endpoint
            .filter(|_| self.binding.node_endpoint.is_none())
    }

    fn purpose(&self) -> AdmissionPurpose {
        if self.frame == CoreFrame::Revoke {
            AdmissionPurpose::RevocationNotice
        } else {
            AdmissionPurpose::Session
        }
    }

    fn validate(&self) -> CoreRpcResult<()> {
        let invalid = |reason: &str| Err((BusErrorCode::Invalid, reason.to_owned()));
        self.binding
            .validate()
            .and_then(|()| self.frame.validate())
            .map_err(|e| (BusErrorCode::Invalid, e.to_string()))?;
        if self.allow_revision_mismatch && !self.frame.admits_revision_mismatch() {
            return invalid("allow_revision_mismatch is valid only with park and install-core");
        }
        match (&self.frame, &self.binary) {
            (
                CoreFrame::InstallCore { size, .. } | CoreFrame::InstallCapability { size, .. },
                Some(binary),
            ) => {
                if binary.size() != *size {
                    return invalid("install binary does not have the announced size");
                }
            }
            (frame, None) if frame.carries_binary() => {
                return invalid("the frame requires install_binary_path");
            }
            (_, Some(_)) => return invalid("the frame carries no binary"),
            (_, None) => {}
        }
        if self.binding.state == HostBindingState::Revoked && self.frame != CoreFrame::Revoke {
            return Err((
                BusErrorCode::Unauthorized,
                "host binding has been permanently revoked".into(),
            ));
        }
        Ok(())
    }
}

pub(crate) fn endpoint_of(id: Option<&IrohEndpointId>) -> CoreRpcResult<Option<EndpointId>> {
    let parsed = id.map(parse_endpoint_id).transpose();
    parsed.map_err(|e| (BusErrorCode::Invalid, e.to_string()))
}

/// `unauthorized` if it is not the bound Node. With the other codes it cannot have acted on the
/// request.
fn handshake_error_code(failure: &HandshakeFailure) -> BusErrorCode {
    match failure {
        HandshakeFailure::RevisionMismatch { .. } => BusErrorCode::RevisionMismatch,
        HandshakeFailure::Lost(_) => BusErrorCode::Io,
        HandshakeFailure::Refused(_) => BusErrorCode::Unauthorized,
        HandshakeFailure::Unsealed { source, .. } => match source {
            Error::Io(_) => BusErrorCode::Io,
            _ => BusErrorCode::Invalid,
        },
    }
}

/// Dial a Node. The connection of a revocation notice needs one stream, and the Node gets no
/// role on it, so the Node's receive limits stay those of an unauthenticated peer.
async fn dial_node(
    node_ep: &IrohEndpointId,
    purpose: AdmissionPurpose,
    router: &BusRouter,
) -> CoreRpcResult<Option<Connection>> {
    let invalid = |e: Error| (BusErrorCode::Invalid, e.to_string());
    let ep = parse_endpoint_id(node_ep).map_err(invalid)?;
    let (relay_hint, addr_hints) = router.peer_addr_hints(&ep).unwrap_or((None, vec![]));
    let addr = build_endpoint_addr(node_ep, relay_hint.as_deref(), &addr_hints).map_err(invalid)?;
    let alpn = AlpnName::core_v1();
    let endpoint = router.endpoint();
    let dial = async {
        match purpose {
            AdmissionPurpose::Session => dial_alpn(endpoint, addr, &alpn).await,
            AdmissionPurpose::RevocationNotice => dial_alpn_restricted(endpoint, addr, &alpn).await,
        }
    };
    let dialed = tokio::time::timeout(CORE_CONNECT_TIMEOUT, dial).await;
    Ok(dialed.ok().and_then(Result::ok))
}

#[async_trait]
impl CoreSessionHandler for DaemonCoreHandler {
    fn is_controller_revoked(&self) -> bool {
        let binding = load_host_binding(&self.state_dir.join("binding.json"));
        matches!(binding, Ok(Some(binding)) if binding.state == HostBindingState::Revoked)
    }

    async fn handle_incoming_core(&self, source: Source, conn: Connection, router: Arc<BusRouter>) {
        if self.update_ready() {
            conn.close(0u32.into(), b"restarting");
            return;
        }
        // If this host has a Node `state_dir/binding.json` whose pinned `controller` matches the
        // incoming peer, execute the Node-side post-quantum handshake and session loop directly.
        let node_binding_path = self.state_dir.join("binding.json");
        let incoming_peer = IrohEndpointId::from_bytes(conn.remote_id().as_bytes());
        let matches_node_controller = load_host_binding(&node_binding_path)
            .ok()
            .flatten()
            .is_some_and(|b| b.controller == incoming_peer && b.state != HostBindingState::Revoked);

        if matches_node_controller {
            let Some(_turn) = self.runtime.node_turn(&conn).await else {
                return;
            };
            if let Ok(Some(mut binding)) = load_host_binding(&node_binding_path) {
                if binding.controller == incoming_peer && binding.state != HostBindingState::Revoked
                {
                    let ended = self
                        .run_node_core_session(
                            &conn,
                            &router,
                            &mut binding,
                            &node_binding_path,
                            &self.boot_id,
                        )
                        .await;
                    if let Err(error) = ended {
                        tracing::debug!(%error, "kleya/core/1 session with the controller ended");
                    }
                }
            }
            return;
        }

        // Otherwise, admit into the controller's bounded per-source fair `Held` queue (`WAITING_DIALS_MAX = 256`).
        self.runtime.held().hold(Instant::now(), source, conn);
        self.runtime.held_notify.notify_waiters();
    }

    fn prune_incoming_core(&self, now: Instant) {
        self.runtime.held().prune(now);
    }

    async fn handle_revoke_host(
        &self,
        binding: HostBinding,
        router: Arc<BusRouter>,
    ) -> CoreRpcResult<RevokedHost> {
        self.revoke_host(&binding, &router).await
    }

    async fn handle_remote_core_request(
        &self,
        binding: HostBinding,
        frame: CoreFrame,
        options: RemoteCoreOptions,
        router: Arc<BusRouter>,
        commitments: Commitments,
    ) -> CoreRpcResult<RemoteCoreAnswer> {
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
        let binary = match options.install_binary_path.as_deref() {
            Some(path) if frame.carries_binary() => Some(
                PushSource::open(Path::new(path))
                    .map_err(|e| (BusErrorCode::Invalid, format!("cannot push {path}: {e}")))?,
            ),
            _ => None,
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
        let call = CoreCall {
            binding,
            frame,
            fingerprint: options.fingerprint.as_ref().map(Blake3Digest::as_str),
            target_endpoint: options.target_endpoint.as_ref(),
            sealer: sealer_holder.as_ref().map(|s| s as &dyn ControllerSealer),
            binary,
            allow_revision_mismatch: options.allow_revision_mismatch,
            commitments,
        };
        self.execute_remote_core_frame(call, router).await
    }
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
    fn a_reason_for_the_controller_is_always_valid() {
        let long = "é\n".repeat(REMOTE_REASON_CHARS_MAX + 1);
        for (reason, sent) in [
            (long.as_str(), "é".repeat(REMOTE_REASON_CHARS_MAX)),
            ("", "internal error".to_owned()),
            ("\u{1b}\n\u{9b}", "internal error".to_owned()),
            ("disk\u{1b}[2J full", "disk[2J full".to_owned()),
        ] {
            let invalid = Error::ConfigInvalid {
                reason: reason.to_owned(),
            };
            for error in [invalid, Error::Io(std::io::Error::other(reason))] {
                let reason = sanitize_reason(&error);
                assert_eq!(reason, sent);
                let code = CoreErrorCode::Io;
                assert!(CoreFrame::Error { code, reason }.validate().is_ok());
            }
        }
    }

    /// Read as "no endpoint is known", such an identifier would let a request greet everybody.
    #[test]
    fn endpoint_that_is_no_key_is_refused_and_not_taken_for_none() -> Result<()> {
        assert_eq!(endpoint_of(None), Ok(None));
        let node = HostIdentity::generate_ephemeral()?;
        let known = endpoint_of(Some(&node.endpoint_id()));
        assert_eq!(known, Ok(Some(node.iroh_id())));
        let mut texts = (0..=u8::MAX).map(|n| IrohEndpointId::from_bytes(&[n; 32]));
        let no_key = texts.find(|id| parse_endpoint_id(id).is_err()).unwrap();
        let (code, _) = endpoint_of(Some(&no_key)).unwrap_err();
        assert_eq!(code, BusErrorCode::Invalid);
        Ok(())
    }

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
            revoke_acknowledged: false,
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
            let mut s = cap_listener.accept().await;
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
        let router = Arc::new(BusRouter::new(ep, id.clone(), "testrev".into()));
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
            revoke_acknowledged: false,
        };
        let bpath = tmp.path().join("binding.json");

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

            // A Space without a daemon is unknown, unless it has left a store.
            for (space, expected) in [
                ("kept", CoreErrorCode::Io),
                ("gone", CoreErrorCode::NotFound),
            ] {
                let request = CoreFrame::CapabilityControl {
                    capability: CapabilityName::new("spaces")?,
                    instance: space.into(),
                    payload_b64: STANDARD.encode(b"hi"),
                };
                ctrl_ch.send(&request).await?;
                let answer = ctrl_ch.receive().await?;
                let CoreFrame::Error { code, reason } = answer else {
                    return Err(Error::Io(std::io::Error::other("expected an error")));
                };
                assert_eq!(
                    (code, reason.contains("local store")),
                    (expected, space == "kept")
                );
            }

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

            // Revoke persists the revoked state and ends the session
            ctrl_ch.send(&CoreFrame::Revoke).await?;
            assert_eq!(ctrl_ch.receive().await?, CoreFrame::Ok);
            Ok::<_, Error>(())
        };

        let units = Arc::new(crate::units::SystemdUnitController { user_scope: true });
        let supervisor = CapabilitySupervisor::new(tmp.path().join("bin"), units);
        let supervisor = Arc::new(supervisor.with_spaces_dir(tmp.path().to_path_buf()));
        let services = NodeServices {
            conn: None,
            router: &router,
            supervisor: Some(&supervisor),
            updater: None,
        };
        let records = TrustRecords::default();
        let record = records.at(&bpath);
        std::fs::create_dir_all(tmp.path().join("kept/store"))?;
        std::fs::write(tmp.path().join("kept/store/store.json"), "{}")?;
        let server = serve_core_session(services, &mut node_ch, &mut binding, record);
        tokio::try_join!(client, server)?;
        assert_eq!(binding.state, HostBindingState::Revoked);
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
