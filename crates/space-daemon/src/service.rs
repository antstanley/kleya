//! Core `SpaceDaemon` service handling `SpaceIpcRequest`s, the owner-only `NFSv3` mount,
//! workspace leases, causal `.spack` → `.snap` → `WorkspaceLease` flushes, HTTP `412`
//! split-brain fencing/quarantine, memory-only commit signing, and session credentials.

use crate::{
    access::{saved_access_path, AccessFollower},
    attestations::{journal, upload_journal, PendingAttestation},
    bus::{query_host, query_host_endpoint, KleyadSockets},
    content::ContentStore,
    hydrate::PackletIndex,
    lease_watch::LeaseWatch,
    limits::{
        COMMIT_CERT_TTL_SECONDS, COMMIT_OBJECT_BYTES_MAX, HOST_INFO_TIMEOUT, PEER_ADDRS_MAX,
        SIGNING_STORE_TIMEOUT,
    },
    local_store::StoreDir,
    mesh::{Mesh, PeerClient},
    os_mount::OsMounts,
    peers::PeerConnector,
    records::{
        put_sealed, read_commit_object, verify_commit_object, CommitRecords, S3CommitRecords,
    },
    snapshot_sync::{
        build_and_upload_workspace_snapshot, empty_workspace_digest, UploadedSnapshot,
        WorkspaceFlushParams,
    },
    sources::MeshHydrator,
    store_time::{SigningTime, StoreClock},
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::Deserialize;
use space_core::{
    access::Revocations,
    authority::{AcceptedLease, COMMIT_CERT_AAD, PEER_PRESENCE_AAD},
    crypto::{
        format_openssh_ed25519_pubkey, open_credentials, s3_keys, sign_commit_signing_cert,
        sign_commit_sshsig_and_attest, sign_peer_presence, AttachSubkeys, HybridSigningKeyPair,
        MlKem768KeyPair, SpaceDomainKeys,
    },
    leases::{FlushOutcome, FlushStart, HeldLease},
    limits::FLUSH_COMMIT_ATTEMPTS_MAX,
    model::{
        worker::validate_rev, AuthorIdentity, Blake3Digest, CommitAttestation, CommitSigningCert,
        CommitVcs, ControlFrame, HydrationStatus, IrohEndpointId, KeyId, LeaseMode,
        SealedCredentials, SliceKind, SpaceConfig, SpaceGrant, SpaceIpcErrorCode, SpaceIpcRequest,
        SpaceIpcResponse, SpaceName, WorkspaceName,
    },
    ports::{Clock, Moment, ObjectStore, PutCondition},
    record_time::{attestation_too_late, RecordTime, StoreTime},
    Result, SpaceError,
};
use space_nfs::{crash_point, EncryptedLocalStore, NfsAddress, SpaceVfs};
use space_s3::{S3ObjectStore, S3StoreConfig, StaticS3Credentials};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{Arc, PoisonError},
};
use tokio::sync::Mutex;
use tracing::warn;
use zeroize::Zeroize;

/// Default `gpg.ssh.program` shim invoked by Git inside `kleya space exec`.
pub const DEFAULT_SIGN_PROGRAM: &str = "kleya-space-sign-commit";

const ENV_NAME_BYTES_MAX: usize = 128;

const ENV_DENY_EXACT: &[&str] = &[
    "PATH",
    "HOME",
    "SHELL",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "TERM",
    "IFS",
    "ENV",
    "BASH_ENV",
    "ZDOTDIR",
    "PROMPT_COMMAND",
];

const ENV_DENY_PREFIXES: &[&str] = &["LD_", "DYLD_", "GIT_", "SSH_", "KLEYA_", "JJ_"];

/// Map a [`SpaceError`] onto a structured IPC/worker error category.
#[must_use]
pub const fn error_code(err: &SpaceError) -> SpaceIpcErrorCode {
    match err {
        SpaceError::LeaseFenced { .. } => SpaceIpcErrorCode::Fenced,
        SpaceError::Unauthorized { .. }
        | SpaceError::GrantExpired { .. }
        | SpaceError::GrantRevoked { .. }
        | SpaceError::AccessRecordRejected { .. }
        | SpaceError::KeysNotDelivered { .. }
        | SpaceError::SignatureInvalid { .. }
        | SpaceError::RecordTimeRejected { .. }
        | SpaceError::LeaseRolledBack { .. } => SpaceIpcErrorCode::Unauthorized,
        SpaceError::NotFound { .. } => SpaceIpcErrorCode::NotFound,
        SpaceError::InvalidIdentifier { .. }
        | SpaceError::Validation { .. }
        | SpaceError::PayloadTooLarge { .. }
        | SpaceError::AlreadyExists { .. }
        | SpaceError::Conflict { .. } => SpaceIpcErrorCode::Invalid,
        SpaceError::Crypto { .. }
        | SpaceError::Storage { .. }
        | SpaceError::PreconditionFailed { .. }
        | SpaceError::Serialization { .. }
        | SpaceError::Compression { .. }
        | SpaceError::IntegrityMismatch { .. }
        | SpaceError::FlushIncomplete { .. }
        | SpaceError::GcStopped { .. }
        | SpaceError::UnknownKeyId { .. }
        | SpaceError::AccessChanged
        | SpaceError::Io(_) => SpaceIpcErrorCode::Io,
    }
}

/// Build an [`ObjectStore`] from `SpaceConfig` + `AttachSubkeys`, or return `override_store`.
pub(crate) async fn build_object_store(
    config: &SpaceConfig,
    subkeys: &AttachSubkeys,
    override_store: Option<&Arc<dyn ObjectStore>>,
) -> Result<Arc<dyn ObjectStore>> {
    if let Some(store) = override_store {
        return Ok(Arc::clone(store));
    }
    let static_credentials = subkeys
        .s3_credentials
        .as_ref()
        .map(|c| StaticS3Credentials {
            access_key_id: c.access_key_id.clone(),
            secret_access_key: c.secret_access_key.clone(),
            session_token: c.session_token.clone(),
        });
    let s3_cfg = S3StoreConfig {
        bucket: config.bucket.clone(),
        prefix: config.prefix.clone(),
        endpoint_url: config.endpoint_url.clone(),
        region: config.region.clone(),
        force_path_style: None,
        static_credentials,
    };
    let store = S3ObjectStore::from_config(&s3_cfg).await?;
    Ok(Arc::new(store))
}

mod access;
mod attach;
mod durable;
mod heartbeat;
mod keep;
mod state;
mod takeover;
mod teardown;

use access::AccessAttempts;
use attach::AttachRequest;
use durable::{error_text, put_carry};
use keep::Leaving;
use state::{not_attached, AttachedSpace, DaemonState, SpaceState};
use teardown::Teardown;

/// Configuration for launching a [`SpaceDaemon`].
pub struct DaemonOptions {
    /// Space handle served by this process.
    pub space: SpaceName,
    /// `kleyad` runtime directory (`<run>/caps/spaces/<space>.sock`).
    pub run_dir: PathBuf,
    /// Base local state directory (`<state>/<space>/store`).
    pub state_dir: PathBuf,
    /// Paths to `kleyad.sock` and `kleyad-streams.sock`.
    pub sockets: KleyadSockets,
    /// Optional in-memory or custom object store (used by integration tests).
    pub object_store_override: Option<Arc<dyn ObjectStore>>,
    /// Optional local cache size cap override in bytes.
    pub cache_max_bytes_override: Option<u64>,
    /// Program configured for `gpg.ssh.program` in `ExecEnv`.
    pub sign_program: String,
    /// How to mount and unmount the mountpoint that `AttachGrant` names.
    pub os_mounts: Arc<dyn OsMounts>,
    /// Clocks of the host.
    pub clock: Arc<dyn Clock>,
    /// Check leases only when [`SpaceDaemon::heartbeat`] is called (used by integration tests that
    /// decide on the order of all requests).
    pub heartbeats_on_request: bool,
}

#[derive(Deserialize)]
struct SessionPacket {
    expires: u64,
    #[serde(default)]
    values: BTreeMap<String, String>,
}

impl Drop for SessionPacket {
    fn drop(&mut self) {
        let entries: Vec<(String, String)> = std::mem::take(&mut self.values).into_iter().collect();
        for (mut key, mut val) in entries {
            key.zeroize();
            val.zeroize();
        }
        self.expires = 0;
    }
}

struct CommitSigner {
    key: HybridSigningKeyPair,
    cert: CommitSigningCert,
}

impl CommitSigner {
    /// Whether what it signs at `now` can be verified. A member that was revoked and attached
    /// again may still have a certificate with its former grant.
    fn is_valid(&self, now: u64, revocations: &Revocations) -> bool {
        let grant = self.cert.grant.as_ref();
        let has_ended = grant.is_some_and(|grant| revocations.ended_at(grant).is_some());
        now < self.cert.expires_at && !has_ended
    }
}

struct ActiveLease {
    /// Lease this host stored last, which the next flush replaces.
    held: HeldLease,
    /// Mode that the next flush records. It was asked for last.
    mode: LeaseMode,
    seq: u64,
    /// Chunks that the next flush may name without uploading them. Every one of them is in the
    /// snapshot that `held` names, so garbage collection keeps them for as long as `held` counts.
    carry: BTreeSet<Blake3Digest>,
    /// Snapshot last known to be complete. The next one names it as its parent, which keeps it
    /// stored for hosts that are still working from it.
    confirmed: Blake3Digest,
    /// A moment at which the stored lease was this host's, or [`Moment::LONG_AGO`]. Heartbeats
    /// note later ones in the [`LeaseWatch`] only.
    checked: Moment,
    /// When this host last confirmed a flush.
    last_flush_at: Option<u64>,
    /// Why the last flush failed, unless one has succeeded since.
    last_error: Option<String>,
    /// Another host has the workspace, and its quarantine is not confirmed yet. It is never
    /// writable again under this lease.
    is_superseded: bool,
    commit_signer: Option<CommitSigner>,
}

/// Snapshot of a workspace that is uploaded, but that no record names yet.
struct Capture {
    start: FlushStart,
    /// Every edit until this change time is in it.
    until_ns: u64,
    snapshot: UploadedSnapshot,
}

/// Record this daemon signed itself, with the time by which it is judged here.
struct OwnRecord<T> {
    record: T,
    time: RecordTime,
}

/// What this host's presence record is made from.
struct PresenceOf<'a> {
    store: &'a dyn ObjectStore,
    keys: &'a SpaceDomainKeys,
    grant: &'a SpaceGrant,
    leased_workspaces: Vec<WorkspaceName>,
}

/// Result of one attempt to flush a workspace.
enum FlushAttempt {
    /// The snapshot is committed, and nothing it needs can be collected.
    Confirmed(Blake3Digest),
    /// The commit is not certain to last, or did not take place, for the given reason. The next
    /// attempt starts with new objects.
    Repeat(String),
}

struct CombinedCommitRecords<'a> {
    local_certs: &'a BTreeMap<Blake3Digest, OwnRecord<CommitSigningCert>>,
    local_atts: &'a BTreeMap<Blake3Digest, OwnRecord<CommitAttestation>>,
    /// Object keys of the attestations that are not stored yet.
    unstored: Vec<String>,
    /// This daemon's estimate of the store's time.
    store_time: Option<u64>,
    s3: S3CommitRecords<'a>,
}

impl CombinedCommitRecords<'_> {
    /// Whether `own` waits in the journal although the store would no longer accept it in time.
    fn missed_its_deadline(&self, own: &OwnRecord<CommitAttestation>) -> bool {
        let cert = self.local_certs.get(&own.record.cert_id);
        let too_late = self
            .store_time
            .zip(cert)
            .is_some_and(|(now, cert)| attestation_too_late(now, cert.record.expires_at));
        too_late && self.unstored.iter().any(|key| key == own.time.key())
    }
}

#[async_trait::async_trait]
impl CommitRecords for CombinedCommitRecords<'_> {
    async fn attestation(
        &self,
        payload_blake3: &Blake3Digest,
    ) -> Result<Option<(CommitAttestation, RecordTime)>> {
        let own = self.local_atts.get(payload_blake3);
        if let Some(own) = own.filter(|own| !self.missed_its_deadline(own)) {
            return Ok(Some((own.record.clone(), own.time.clone())));
        }
        self.s3.attestation(payload_blake3).await
    }

    async fn cert(
        &self,
        cert_id: &Blake3Digest,
    ) -> Result<Option<(CommitSigningCert, RecordTime)>> {
        if let Some(own) = self.local_certs.get(cert_id) {
            return Ok(Some((own.record.clone(), own.time.clone())));
        }
        self.s3.cert(cert_id).await
    }
}

/// Per-Space daemon service owning ephemeral member keys, mesh, hydrator, and `NFSv3`.
pub struct SpaceDaemon {
    options: DaemonOptions,
    member_signer: Arc<HybridSigningKeyPair>,
    /// `None` after a suspension, until a new pair is asked for.
    kem: std::sync::Mutex<Option<MlKem768KeyPair>>,
    mesh: Arc<Mesh>,
    content: Arc<ContentStore>,
    packlet_index: Arc<PackletIndex>,
    hydrator: Arc<MeshHydrator>,
    peers: PeerConnector,
    /// The access record as this host follows it. Survives re-attachment.
    access: AccessFollower,
    /// The held leases as heartbeats and writes see them.
    leases: Arc<LeaseWatch>,
    /// Survives re-attachment, so that commit signing always has a sample to estimate from.
    store_clock: Arc<StoreClock>,
    /// Where the local store is or will be.
    store_dir: StoreDir,
    state: Mutex<DaemonState>,
}

impl SpaceDaemon {
    /// Construct a new unattached daemon with fresh ephemeral member and `ML-KEM-768` keys.
    pub fn new(options: DaemonOptions, control_socket: PathBuf) -> Result<Arc<Self>> {
        let member_signer = Arc::new(HybridSigningKeyPair::generate()?);
        let kem = std::sync::Mutex::new(Some(MlKem768KeyPair::generate()?));
        let content = Arc::new(ContentStore::new());
        let mesh = Mesh::new(
            options.sockets.clone(),
            options.space.clone(),
            control_socket,
            Arc::clone(&content),
            Arc::clone(&options.clock),
        )?;
        let packlet_index = Arc::new(PackletIndex::new());
        let hydrator = Arc::new(MeshHydrator::new(
            Arc::clone(&mesh),
            Arc::clone(&packlet_index),
        ));
        let access = AccessFollower::new(saved_access_path(&options.state_dir, &options.space));
        let store_dir = StoreDir::new(&options.state_dir, &options.space);
        let leases = Arc::new(LeaseWatch::new(Arc::clone(&options.clock)));
        Ok(Arc::new(Self {
            leases,
            store_dir,
            options,
            member_signer,
            kem,
            peers: PeerConnector::new(Arc::clone(&mesh)),
            mesh,
            content,
            packlet_index,
            hydrator,
            access,
            store_clock: Arc::new(StoreClock::default()),
            state: Mutex::new(DaemonState::default()),
        }))
    }

    /// Borrow the peer mesh coordinator.
    #[must_use]
    pub const fn mesh(&self) -> &Arc<Mesh> {
        &self.mesh
    }

    /// Borrow the local content and peer control-frame store.
    #[must_use]
    pub const fn content(&self) -> &Arc<ContentStore> {
        &self.content
    }

    /// Borrow the `.spack` chunk location index.
    #[must_use]
    pub const fn packlet_index(&self) -> &Arc<PackletIndex> {
        &self.packlet_index
    }

    /// Address of the `NFSv3` server, while the Space is mounted.
    pub async fn nfs_address(&self) -> Option<NfsAddress> {
        match &self.state.lock().await.space {
            SpaceState::Attached(attached) => attached.nfs.as_ref(),
            SpaceState::Suspended(suspended) => suspended.nfs.as_ref(),
            SpaceState::Detached => None,
        }
        .map(|server| server.address().clone())
    }

    /// Borrow the [`SpaceVfs`] of the attached Space (for integration tests and inspection).
    pub async fn vfs(&self) -> Option<Arc<SpaceVfs>> {
        match &self.state.lock().await.space {
            SpaceState::Attached(attached) => Some(Arc::clone(&attached.vfs)),
            SpaceState::Suspended(_) | SpaceState::Detached => None,
        }
    }

    /// Borrow the encrypted local store of the attached or suspended Space (for integration
    /// tests and inspection).
    pub async fn local_store(&self) -> Option<Arc<EncryptedLocalStore>> {
        match &self.state.lock().await.space {
            SpaceState::Attached(attached) => Some(Arc::clone(attached.local.store())),
            SpaceState::Suspended(suspended) => Some(Arc::clone(suspended.local.store())),
            SpaceState::Detached => None,
        }
    }

    /// The local store that is left on disk now, also if this daemon has no key for it.
    #[must_use]
    pub fn retained_store(&self) -> Option<PathBuf> {
        let dir = &self.store_dir;
        dir.has_store().then(|| dir.path().to_path_buf())
    }

    /// Whether decrypted Space domain subkeys are currently resident in memory.
    pub async fn has_live_subkeys(&self) -> bool {
        matches!(self.state.lock().await.space, SpaceState::Attached(_))
    }

    /// Run `with` on the current ML-KEM-768 key pair, after creating one if there is none.
    fn with_encapsulation_key<T>(&self, with: impl FnOnce(&MlKem768KeyPair) -> T) -> Result<T> {
        let mut kem = self.kem.lock().unwrap_or_else(PoisonError::into_inner);
        let pair = match kem.take() {
            Some(pair) => pair,
            None => MlKem768KeyPair::generate()?,
        };
        Ok(with(kem.insert(pair)))
    }

    /// Zeroize the ML-KEM-768 key pair. What was sealed for it cannot be opened any more.
    fn replace_encapsulation_key(&self) {
        let mut kem = self.kem.lock().unwrap_or_else(PoisonError::into_inner);
        *kem = None;
    }

    /// Causally flush `ws/<workspace>` (`.spack` → `.snap` → `WorkspaceLease` `If-Match`),
    /// fencing and quarantining orphaned local edits to `ws/.quarantine/<ws>@epoch-<old>/`
    /// if S3 returns HTTP `412 Precondition Failed`.
    pub async fn flush_workspace(&self, workspace: &WorkspaceName) -> Result<Blake3Digest> {
        self.evict_ended_grant_if_needed().await;
        let mut guard = self.state.lock().await;
        let attached = guard.attached_mut(&self.options.space, self.options.clock.now_unix())?;
        self.flush_workspace_locked(attached, workspace).await
    }

    /// Publish a chunk into the encrypted local cache so peers can fetch it.
    pub fn publish_chunk(&self, bytes: &[u8]) -> Result<Blake3Digest> {
        self.content.publish_chunk(bytes)
    }

    /// Retain a sealed `.snap` payload for peer `FETCH_SNAPSHOT` streams.
    pub fn publish_snapshot(&self, bytes: Vec<u8>) -> Result<Blake3Digest> {
        self.content.publish_snapshot(bytes)
    }

    /// Dial a peer over `kleyad` and complete the inner post-quantum handshake.
    pub async fn connect_peer(
        &self,
        peer: IrohEndpointId,
        relay_url: Option<String>,
        direct_addrs: Vec<String>,
    ) -> Result<Arc<PeerClient>> {
        self.evict_ended_grant_if_needed().await;
        self.mesh.connect_peer(peer, relay_url, direct_addrs).await
    }

    /// Dispatch one validated [`SpaceIpcRequest`], returning `(response, should_exit)`.
    pub async fn handle_ipc(&self, req: SpaceIpcRequest) -> (SpaceIpcResponse, bool) {
        if let Err(e) = req.validate() {
            return (error_response(&e), false);
        }
        let is_unmount = matches!(req, SpaceIpcRequest::Unmount { .. });
        match self.dispatch_ipc(req).await {
            Ok(resp) => (resp, is_unmount),
            Err(e) if is_unmount => (self.explain_failed_unmount(&e).await, false),
            Err(e) => (error_response(&e), false),
        }
    }

    /// Say what a failed unmount has left, because the Space may be unmounted already.
    async fn explain_failed_unmount(&self, err: &SpaceError) -> SpaceIpcResponse {
        let left = match &self.state.lock().await.space {
            SpaceState::Attached(attached) if !attached.is_mounted() => {
                "; the Space is no longer mounted, but its local data and leases are kept: repeat \
                 the command, or mount the Space again"
            }
            SpaceState::Suspended(_) => {
                "; the Space is suspended with edits that may not be flushed: mount it again to \
                 store them, or unmount it with --offline to keep them on this host"
            }
            SpaceState::Detached if matches!(err, SpaceError::GrantExpired { .. }) => {
                "; an earlier run has left a local store with edits that may not be flushed, and \
                 only a new grant gives the key for it: mount the Space again to store them, or \
                 unmount it with --offline to keep them on this host"
            }
            _ => "",
        };
        SpaceIpcResponse::Error {
            code: error_code(err),
            reason: format!("{err}{left}"),
        }
    }

    async fn dispatch_ipc(&self, req: SpaceIpcRequest) -> Result<SpaceIpcResponse> {
        // A refresh reads before it waits for the state, and then suspends the Space itself. Who
        // asks for the state of a lease is not to wait for a flush, which holds that of the Space.
        if !matches!(
            req,
            SpaceIpcRequest::RefreshAccess { .. } | SpaceIpcRequest::WsLease { .. }
        ) {
            self.evict_ended_grant_if_needed().await;
        }
        match req {
            SpaceIpcRequest::EnrollInfo { .. } => self.handle_enroll_info().await,
            SpaceIpcRequest::AttachGrant {
                config,
                grant,
                mlkem768_ciphertext_b64,
                sealed_subkeys_b64,
                mountpoint,
                workspace,
                lease_mode,
                ..
            } => {
                Box::pin(self.handle_attach_grant(AttachRequest {
                    config: *config,
                    grant: *grant,
                    mlkem768_ciphertext_b64,
                    sealed_subkeys_b64,
                    mountpoint: mountpoint.map(PathBuf::from),
                    workspace,
                    lease_mode,
                }))
                .await
            }
            SpaceIpcRequest::Status { .. } => self.handle_status().await,
            SpaceIpcRequest::WsLease { workspace, .. } => Ok(SpaceIpcResponse::WsLease {
                state: self.leases.lease_state(&workspace),
            }),
            SpaceIpcRequest::Unmount {
                force,
                offline,
                discard,
                ..
            } => {
                self.handle_unmount(Teardown {
                    force,
                    offline,
                    discard,
                })
                .await
            }
            SpaceIpcRequest::WsAttach {
                workspace,
                mode,
                takeover,
                ..
            } => self.handle_ws_attach(workspace, mode, takeover).await,
            SpaceIpcRequest::WsRelease { workspace, .. } => self.handle_ws_release(workspace).await,
            SpaceIpcRequest::ExecEnv { workspace, .. } => self.handle_exec_env(&workspace).await,
            SpaceIpcRequest::SignCommit {
                workspace,
                vcs,
                payload_b64,
                ..
            } => self.handle_sign_commit(&workspace, vcs, &payload_b64).await,
            SpaceIpcRequest::VerifyCommit { rev, .. } => self.handle_verify_commit(&rev).await,
            SpaceIpcRequest::InstallCreds {
                sealed, persist_s3, ..
            } => self.handle_install_creds(sealed, persist_s3).await,
            SpaceIpcRequest::RevokeCreds { .. } => self.handle_revoke_creds().await,
            SpaceIpcRequest::RefreshAccess { key_id, .. } => {
                self.handle_refresh_access(key_id).await
            }
        }
    }

    async fn resolve_host_endpoint(&self) -> Result<IrohEndpointId> {
        if let Some(ep) = self.state.lock().await.host_endpoint {
            return Ok(ep);
        }
        let ep = query_host_endpoint(&self.options.sockets).await?;
        self.state.lock().await.host_endpoint = Some(ep);
        Ok(ep)
    }

    async fn handle_enroll_info(&self) -> Result<SpaceIpcResponse> {
        let endpoint_id = self.resolve_host_endpoint().await?;
        Ok(SpaceIpcResponse::EnrollInfo {
            endpoint_id,
            member_public_key: self.member_signer.public_key().clone(),
            mlkem768_encaps_key_b64: self
                .with_encapsulation_key(MlKem768KeyPair::encapsulation_key_b64)?,
        })
    }

    /// Publish this host's presence. It only helps peers to connect, so a failure is logged.
    async fn publish_peer_presence(&self, attached: &mut AttachedSpace) {
        let mut attempts = AccessAttempts::default();
        let published = loop {
            match self.store_peer_presence(attached).await {
                Err(err) if attempts.may_repeat(&err) => {}
                done => break done,
            }
            if let Err(err) = self.prepare_write(attached).await {
                break Err(err);
            }
        };
        match published {
            Ok((key_id, updated_at)) => {
                attached.presence_updated_at = Some(updated_at);
                attached.presence_key_id = key_id;
            }
            Err(err) => warn!(error = %err, "peer presence not published"),
        }
    }

    async fn store_peer_presence(&self, attached: &AttachedSpace) -> Result<(KeyId, u64)> {
        let keys = &attached
            .current_subkeys(self.options.clock.now_unix())?
            .domain_keys;
        let grant = &attached.grant;
        let writable = attached.leases.keys();
        let presence = PresenceOf {
            store: attached.store.as_ref(),
            keys,
            grant,
            leased_workspaces: writable
                .filter(|workspace| grant.allows_workspace_write(workspace))
                .cloned()
                .collect(),
        };
        let time = StoreTime::sample(presence.store, &attached.known).await?;
        let before = attached.presence_updated_at;
        let updated_at = self.put_presence(presence, time, before).await?;
        Ok((keys.key_id, updated_at))
    }

    /// Relay and socket addresses at which other hosts may reach this one now. They only help to
    /// find it, so there are none if `kleyad` does not answer.
    async fn address_hints(&self) -> (Option<String>, Vec<String>) {
        let asked = query_host(&self.options.sockets);
        let Ok(Ok(host)) = tokio::time::timeout(HOST_INFO_TIMEOUT, asked).await else {
            return (None, Vec::new());
        };
        let mut direct_addrs = host.direct_addrs;
        direct_addrs.truncate(PEER_ADDRS_MAX);
        (host.relay_url, direct_addrs)
    }

    /// Sign this host's presence at `time`, after the one from `before`, and store it.
    async fn put_presence(
        &self,
        presence: PresenceOf<'_>,
        time: StoreTime,
        before: Option<u64>,
    ) -> Result<u64> {
        let (store, keys, grant) = (presence.store, presence.keys, presence.grant);
        let key = s3_keys::peer_presence(keys, &grant.member);
        let (relay_url, direct_addrs) = self.address_hints().await;
        let updated_at = time.date_record(&key, Some(grant), before)?;
        let signed = sign_peer_presence(
            &self.member_signer,
            grant.space_id,
            grant.member,
            Some(grant.clone()),
            relay_url,
            direct_addrs,
            presence.leased_workspaces,
            keys.key_id,
            self.with_encapsulation_key(MlKem768KeyPair::encapsulation_key_b64)?,
            updated_at,
        )?;
        let any = PutCondition::Unconditional;
        put_sealed(store, keys, &key, PEER_PRESENCE_AAD, &signed, any).await?;
        Ok(updated_at)
    }

    /// Store the commit attestations that wait in the journal, dropping the ones that are too
    /// late to verify.
    async fn upload_attestations(&self, attached: &mut AttachedSpace) -> Result<()> {
        let mut attempts = AccessAttempts::default();
        loop {
            match self.try_upload_attestations(attached).await {
                Err(err) if attempts.may_repeat(&err) => self.prepare_write(attached).await?,
                done => return done,
            }
        }
    }

    async fn try_upload_attestations(&self, attached: &mut AttachedSpace) -> Result<()> {
        let now = self.options.clock.now_unix();
        let keys = attached.current_subkeys(now)?.domain_keys.clone();
        let own = &mut attached.attestations_by_payload;
        let discard = |payload: &Blake3Digest| {
            own.remove(payload);
        };
        upload_journal(
            attached.store.as_ref(),
            &keys,
            &attached.known,
            attached.local.store(),
            discard,
        )
        .await
    }

    /// Report the Space, also while it is suspended and there are no keys.
    async fn handle_status(&self) -> Result<SpaceIpcResponse> {
        let online_peers = self.mesh.online_peer_count().await;
        let (site, sources, blocked) = self.hydrator.status().await;
        let state = self.state.lock().await;
        let (config, mounted, mountpoint, leases) = match &state.space {
            SpaceState::Attached(space) => (
                &space.config,
                space.is_mounted(),
                &space.mountpoint,
                &space.leases,
            ),
            SpaceState::Suspended(space) => {
                (&space.config, false, &space.mountpoint, &space.leases)
            }
            SpaceState::Detached => return self.retained_status(),
        };
        let mut durability = match &state.space {
            SpaceState::Attached(space) => Some(space.durability()?),
            SpaceState::Suspended(space) => space.durability.clone(),
            SpaceState::Detached => None,
        };
        for held in durability
            .iter_mut()
            .flat_map(|it| &mut it.status.workspaces)
        {
            self.leases.complete_status(held);
        }
        let hydration = match &state.space {
            SpaceState::Attached(space) => Some((site, sources, &space.local)),
            // Without a grant there is neither a label nor a source.
            SpaceState::Suspended(space) => Some((None, Vec::new(), &space.local)),
            SpaceState::Detached => None,
        };
        let hydration = hydration.map(|(site, sources, local)| {
            Box::new(HydrationStatus {
                site,
                sources,
                policy_blocked_reads: blocked,
                cache: local.cache_status(),
            })
        });
        Ok(SpaceIpcResponse::Status {
            space_name: config.space_name.clone(),
            space_id: config.space_id,
            mounted,
            mountpoint: mountpoint.as_ref().map(|path| path.display().to_string()),
            leased_workspaces: leases.keys().cloned().collect(),
            online_peers,
            store_retained: matches!(state.space, SpaceState::Suspended(_)),
            durability: durability.map(|durability| durability.status),
            hydration,
        })
    }

    /// Report the store that an earlier run has left, for which this daemon has no key.
    fn retained_status(&self) -> Result<SpaceIpcResponse> {
        let space = &self.options.space;
        let record = self.store_dir.record()?;
        let record = record.ok_or_else(|| not_attached(space))?;
        Ok(SpaceIpcResponse::Status {
            space_name: space.clone(),
            space_id: record.space_id,
            mounted: false,
            mountpoint: None,
            leased_workspaces: Vec::new(),
            online_peers: 0,
            store_retained: true,
            durability: None,
            hydration: None,
        })
    }

    /// Commit the current tree of `workspace`, and keep the reason if that fails.
    async fn flush_workspace_locked(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
    ) -> Result<Blake3Digest> {
        let flushed = self.flush_held(attached, workspace).await;
        if let Some(active) = attached.leases.get_mut(workspace) {
            active.last_error = flushed.as_ref().err().map(error_text);
        }
        flushed
    }

    /// Commit the current tree of `workspace` and confirm the commit, as "Flush" in
    /// `03-sparse-storage-and-s3.md` specifies.
    async fn flush_held(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
    ) -> Result<Blake3Digest> {
        attached.active_lease(workspace)?;
        self.prepare_write(attached).await?;
        if !attached.grant.allows_workspace_write(workspace) {
            return Err(SpaceError::Unauthorized {
                reason: format!(
                    "SpaceGrant does not permit flushing workspace '{workspace}', whose edits \
                     are kept until a grant does"
                ),
            });
        }
        attached.verify_grant(self.options.clock.now_unix())?;
        // Nothing is uploaded over a bucket that has gone back to an older lease.
        let held = &attached.active_lease(workspace)?.held;
        if held.is_signed_by(self.member_signer.public_key()) {
            let manager = attached.lease_manager(&attached.subkeys);
            let current = manager.check_held(held).await?;
            self.go_on_from(attached, workspace, current).await?;
        } else {
            // If another host has the workspace, the update below finds that out as well.
            self.take_up_lease(attached, workspace).await?;
        }
        // Commits must be verifiable by the time others see them.
        self.upload_attestations(attached).await?;

        let mut last_reason = String::new();
        for attempt in 1..=FLUSH_COMMIT_ATTEMPTS_MAX {
            // Each attempt uses the keys and revocations that are current when it starts.
            self.prepare_write(attached).await?;
            let now = self.options.clock.now_unix();
            let subkeys = attached.current_subkeys(now)?.clone();
            let reason = match self.try_flush(attached, &subkeys, workspace).await {
                Ok(FlushAttempt::Confirmed(snapshot)) => return Ok(snapshot),
                Ok(FlushAttempt::Repeat(reason)) => reason,
                // The keys of an object may have come with a record that is not read yet.
                Err(err @ (SpaceError::AccessChanged | SpaceError::UnknownKeyId { .. })) => {
                    err.to_string()
                }
                Err(err) => return Err(err),
            };
            warn!(%workspace, attempt, %reason, "flush has to be repeated");
            last_reason = reason;
        }
        Err(SpaceError::FlushIncomplete {
            workspace: workspace.clone(),
            reason: format!("not confirmed in {FLUSH_COMMIT_ATTEMPTS_MAX} attempts: {last_reason}"),
        })
    }

    /// Build, upload and commit one snapshot with new objects, and confirm that it will last.
    async fn try_flush(
        &self,
        attached: &mut AttachedSpace,
        subkeys: &AttachSubkeys,
        workspace: &WorkspaceName,
    ) -> Result<FlushAttempt> {
        let capture = self.capture(attached, subkeys, workspace).await?;
        let named = capture.snapshot.bundle.chunk_digests();
        self.keep_content(attached, workspace, Leaving::Snapshot(&named))
            .await?;
        crash_point();
        // Whether or not the update takes effect, the snapshot that is then current holds these.
        let active = attached.active_lease_mut(workspace)?;
        active.carry.retain(|digest| named.contains(digest));
        let epoch = active.held.lease().epoch;
        active.held.note(epoch, self.member_signer.public_key());
        attached.save(|tx| put_carry(tx, workspace, &attached.active_lease(workspace)?.carry))?;
        crash_point();

        let grant = Some(attached.grant.clone());
        let asked = self.options.clock.moment();
        let active = attached.active_lease(workspace)?;
        let digest = capture.snapshot.digest;
        let outcome = attached
            .lease_manager(subkeys)
            .recording_mode(active.mode)
            .flush(
                &self.member_signer,
                grant,
                &active.held,
                digest,
                &capture.start,
            )
            .await?;
        crash_point();
        match outcome {
            FlushOutcome::Flushed { lease } => {
                let active = attached.active_lease_mut(workspace)?;
                active.held.go_on_from((*lease).clone());
                attached.note_checked(workspace, asked);
                let manager = attached.lease_manager(subkeys);
                let updated_at = lease.lease().updated_at;
                let objects = &capture.snapshot.objects;
                let confirmed = manager.confirm(&capture.start, updated_at, objects).await;
                if let Err(err) = confirmed.and_then(|()| self.check_same_access(attached)) {
                    return Ok(FlushAttempt::Repeat(err.to_string()));
                }
                crash_point();
                manager.save_mark(&lease);
                self.record_confirmed_snapshot(attached, &lease, named, capture.until_ns)
                    .await?;
                Ok(FlushAttempt::Confirmed(digest))
            }
            FlushOutcome::OwnUpdate { lease } => {
                self.go_on_from(attached, workspace, *lease).await?;
                Ok(FlushAttempt::Repeat(
                    "an earlier update of the lease had taken effect".into(),
                ))
            }
            FlushOutcome::OwnRelease { lease } => {
                self.reattach(attached, workspace, &lease).await?;
                Ok(FlushAttempt::Repeat(
                    "an earlier release of the lease had taken effect".into(),
                ))
            }
            FlushOutcome::Taken { winning_lease } => {
                self.fence(attached, subkeys, workspace, &winning_lease, capture)
                    .await
            }
        }
    }

    /// Store a snapshot of `workspace` with every edit made until now.
    async fn capture(
        &self,
        attached: &mut AttachedSpace,
        subkeys: &AttachSubkeys,
        workspace: &WorkspaceName,
    ) -> Result<Capture> {
        let start = FlushStart::sample(attached.store.as_ref(), &attached.known, workspace).await?;
        let active = attached.active_lease_mut(workspace)?;
        active.seq = active.seq.saturating_add(1);
        let until_ns = attached.vfs.begin_capture(workspace)?;
        let snapshot = self.upload_snapshot(attached, subkeys, workspace).await?;
        crash_point();
        Ok(Capture {
            start,
            until_ns,
            snapshot,
        })
    }

    async fn upload_snapshot(
        &self,
        attached: &AttachedSpace,
        subkeys: &AttachSubkeys,
        workspace: &WorkspaceName,
    ) -> Result<UploadedSnapshot> {
        let active = attached.active_lease(workspace)?;
        let confirmed = active.confirmed;
        build_and_upload_workspace_snapshot(WorkspaceFlushParams {
            vfs: &attached.vfs,
            store: attached.store.as_ref(),
            packlet_index: &self.packlet_index,
            carry: &active.carry,
            content: &self.content,
            signer: &self.member_signer,
            grant: &attached.grant,
            access: &attached.known,
            keys: &subkeys.domain_keys,
            space_id: attached.config.space_id,
            held: active.held.accepted(),
            seq: active.seq,
            parent_snapshot: (confirmed != empty_workspace_digest()).then_some(confirmed),
            host_endpoint: attached.host_endpoint,
            ignore: attached.ignore.clone(),
        })
        .await
    }

    /// Hold `lease`, which this daemon has stored itself. A new epoch needs a new certificate.
    async fn go_on_from(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
        lease: AcceptedLease,
    ) -> Result<()> {
        assert_eq!(lease.lease().workspace, *workspace);
        let epoch = lease.lease().epoch;
        let active = attached.active_lease_mut(workspace)?;
        if active.held.accepted() == &lease {
            return Ok(());
        }
        let before = active.held.lease().epoch;
        active.held.go_on_from(lease);
        attached.save(|_| Ok(()))?;
        crash_point();
        if epoch == before || !attached.config.commit_signing {
            return Ok(());
        }
        // Without one, the next commit asks for it.
        attached.active_lease_mut(workspace)?.commit_signer = None;
        let signer = self.mint_commit_signer(attached, workspace, epoch).await?;
        attached.active_lease_mut(workspace)?.commit_signer = Some(signer);
        Ok(())
    }

    /// Note a confirmed commit, and announce it to peers.
    async fn record_confirmed_snapshot(
        &self,
        attached: &mut AttachedSpace,
        flushed: &AcceptedLease,
        named: BTreeSet<Blake3Digest>,
        until_ns: u64,
    ) -> Result<()> {
        let (lease, now) = (flushed.lease(), self.options.clock.now_unix());
        let active = attached.active_lease_mut(&lease.workspace)?;
        assert_eq!(active.held.accepted(), flushed);
        active.carry = named;
        active.confirmed = lease.root_snapshot;
        active.last_flush_at = Some(now);
        attached.save(|tx| {
            put_carry(
                tx,
                &lease.workspace,
                &attached.active_lease(&lease.workspace)?.carry,
            )?;
            tx.update_edits(|edits| {
                edits.confirm(&lease.workspace, until_ns);
                true
            })
        })?;
        crash_point();
        let active = attached.active_lease(&lease.workspace)?;
        let announcement = ControlFrame::AnnounceSnapshot {
            slice: SliceKind::LeasedWorkspace,
            workspace: Some(lease.workspace.clone()),
            epoch: lease.epoch,
            seq: active.seq,
            snapshot_b3: lease.root_snapshot,
            inline_small_tree: None,
        };
        let _ = self.mesh.announce(&announcement).await;
        Ok(())
    }

    /// Flush and release a workspace. No edit is accepted meanwhile, because nobody would store
    /// it. If this fails, the workspace can be edited again.
    async fn release_workspace_locked(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
    ) -> Result<()> {
        attached.active_lease(workspace)?;
        self.write_back_mounted(attached).await?;
        // The next attach replaces the tree, so no edit may be made that the flush has missed.
        attached.vfs.release_workspace_lease(workspace);
        let released = match self.flush_workspace_locked(attached, workspace).await {
            Ok(snapshot) => self.release_flushed(attached, workspace, snapshot).await,
            Err(err) => Err(err),
        };
        attached.let_edit(workspace)?;
        released
    }

    /// Release a workspace whose current tree is stored as `final_snapshot`.
    async fn release_flushed(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
        final_snapshot: Blake3Digest,
    ) -> Result<()> {
        self.keep_content(attached, workspace, Leaving::Workspace)
            .await?;
        crash_point();
        let (mut attempts, signer) = (AccessAttempts::default(), &self.member_signer);
        loop {
            let now = self.options.clock.now_unix();
            let manager = attached.lease_manager(attached.current_subkeys(now)?);
            let (grant, holder) = (Some(attached.grant.clone()), attached.host_endpoint);
            let released = manager.release(signer, grant, workspace, holder, final_snapshot);
            match released.await {
                Err(err) if attempts.may_repeat(&err) => self.prepare_write(attached).await?,
                Err(err) => return Err(err),
                Ok(_) => break,
            }
        }
        crash_point();
        attached.forget_workspace(workspace)?;
        crash_point();
        Ok(())
    }

    async fn handle_ws_attach(
        &self,
        workspace: WorkspaceName,
        mode: Option<LeaseMode>,
        takeover: bool,
    ) -> Result<SpaceIpcResponse> {
        let mut guard = self.state.lock().await;
        let attached = guard.attached_mut(&self.options.space, self.options.clock.now_unix())?;
        let mode = mode.or(attached.lease_mode);
        self.attach_workspace_locked(attached, workspace, mode, takeover)
            .await?;
        self.publish_peer_presence(attached).await;
        Ok(SpaceIpcResponse::Ok)
    }

    /// Create the workspace if the bucket has none, else attach to its stored lease.
    async fn take_lease(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
        mode: LeaseMode,
        takeover: bool,
    ) -> Result<AcceptedLease> {
        let mut attempts = AccessAttempts::default();
        loop {
            let taken = self.try_take_lease(attached, workspace, mode, takeover);
            match taken.await {
                Err(err) if attempts.may_repeat(&err) => self.prepare_write(attached).await?,
                done => return done,
            }
        }
    }

    async fn try_take_lease(
        &self,
        attached: &AttachedSpace,
        workspace: &WorkspaceName,
        mode: LeaseMode,
        takeover: bool,
    ) -> Result<AcceptedLease> {
        let now = self.options.clock.now_unix();
        let mgr = attached.lease_manager(attached.current_subkeys(now)?);
        let grant = Some(attached.grant.clone());
        let holder = attached.host_endpoint;
        let signer = &self.member_signer;
        if mgr.fetch(workspace).await?.is_some() {
            return mgr
                .attach(signer, grant, workspace, holder, mode, takeover)
                .await;
        }
        mgr.create_initial(
            signer,
            grant,
            workspace,
            Some(holder),
            mode,
            attached.default_vcs,
            empty_workspace_digest(),
        )
        .await
    }

    /// Issue a commit-signing key and store its certificate. Needs the store, because the
    /// certificate is dated by the store's time.
    async fn mint_commit_signer(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
        epoch: u64,
    ) -> Result<CommitSigner> {
        let mut attempts = AccessAttempts::default();
        loop {
            match self.try_mint_signer(attached, workspace, epoch).await {
                Err(err) if attempts.may_repeat(&err) => self.prepare_write(attached).await?,
                done => return done,
            }
        }
    }

    async fn try_mint_signer(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
        epoch: u64,
    ) -> Result<CommitSigner> {
        let now = self.options.clock.now_unix();
        let keys = attached.current_subkeys(now)?.domain_keys.clone();
        let key = HybridSigningKeyPair::generate()?;
        let author = resolve_author(&attached.config, workspace)?;
        let cert_id = key.public_key().commit_cert_id()?;
        let cert_key = s3_keys::commit_cert(&keys, &cert_id);
        let sampled = StoreTime::sample(attached.store.as_ref(), &attached.known).await?;
        let issued_at = sampled.date_record(&cert_key, Some(&attached.grant), None)?;
        let expires_at = attached
            .grant
            .expires_at
            .min(issued_at.saturating_add(COMMIT_CERT_TTL_SECONDS));
        let cert = sign_commit_signing_cert(
            &self.member_signer,
            attached.config.space_id,
            workspace.clone(),
            epoch,
            attached.host_endpoint,
            author,
            key.public_key().clone(),
            issued_at,
            expires_at,
            Some(attached.grant.clone()),
        )?;
        assert_eq!(cert.cert_id, cert_id);
        put_sealed(
            attached.store.as_ref(),
            &keys,
            &cert_key,
            COMMIT_CERT_AAD,
            &cert,
            PutCondition::Unconditional,
        )
        .await?;
        let own = OwnRecord {
            record: cert.clone(),
            time: sampled.record_time(&cert_key),
        };
        attached.certs_by_id.insert(cert_id, own);
        attached.publish_allowed_signers()?;
        Ok(CommitSigner { key, cert })
    }

    /// Return the time at which `workspace` signs now, after replacing a certificate that has
    /// expired by then or whose grant was revoked. While the store cannot be reached, such a
    /// certificate ends signing.
    async fn ensure_fresh_commit_signer(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
    ) -> Result<Option<SigningTime>> {
        let Some(active) = attached.leases.get(workspace) else {
            return Ok(None);
        };
        let permitted = attached.grant.allows_workspace_write(workspace);
        if !attached.config.commit_signing || !permitted {
            return Ok(None);
        }
        let epoch = active.held.lease().epoch;
        let now = self.options.clock.now_unix();
        attached.require_live_subkeys(now)?;
        let time = self.signing_time(attached).await?;
        let active = attached.active_lease(workspace)?;
        let signer = active.commit_signer.as_ref();
        let revocations = attached.known.revocations();
        if signer.is_some_and(|signer| signer.is_valid(time.unix(), revocations)) {
            return Ok(Some(time));
        }
        if matches!(time, SigningTime::Estimated(_)) {
            return Err(SpaceError::Unauthorized {
                reason: format!(
                    "the commit-signing certificate of workspace '{workspace}' has expired, \
                     or its grant was revoked, and the object store cannot be reached to issue a \
                     new one"
                ),
            });
        }
        let fresh = self.mint_commit_signer(attached, workspace, epoch).await?;
        if let Some(lease) = attached.leases.get_mut(workspace) {
            lease.commit_signer = Some(fresh);
        }
        Ok(Some(time))
    }

    /// The time at which something is signed now, estimated if the store does not answer soon.
    ///
    /// Fails with `GrantRevoked` if the store answers and has a record that ends the grant.
    async fn signing_time(&self, attached: &mut AttachedSpace) -> Result<SigningTime> {
        let mut attempts = AccessAttempts::default();
        loop {
            let (store, access) = (attached.store.as_ref(), &attached.known);
            match self.store_clock.signing_time(store, access).await {
                Err(err) if attempts.may_repeat(&err) => self.refresh_access(attached).await?,
                done => return done,
            }
        }
    }

    async fn handle_ws_release(&self, workspace: WorkspaceName) -> Result<SpaceIpcResponse> {
        let mut guard = self.state.lock().await;
        let attached = guard.attached_mut(&self.options.space, self.options.clock.now_unix())?;
        self.release_workspace_locked(attached, &workspace).await?;
        self.publish_peer_presence(attached).await;
        Ok(SpaceIpcResponse::Ok)
    }

    async fn handle_exec_env(&self, workspace: &WorkspaceName) -> Result<SpaceIpcResponse> {
        let now = self.options.clock.now_unix();
        let mut guard = self.state.lock().await;
        let attached = guard.attached_mut(&self.options.space, self.options.clock.now_unix())?;
        let _ = attached.require_live_subkeys(now)?;
        self.ensure_fresh_commit_signer(attached, workspace).await?;

        let mut env = BTreeMap::new();
        for (k, v) in self.content.active_creds_values(now) {
            if is_allowed_exec_env_key(&k) {
                env.insert(k, v);
            }
        }
        let author = resolve_author(&attached.config, workspace)?;
        env.insert(
            "KLEYA_SPACE".into(),
            attached.config.space_name.as_str().to_owned(),
        );
        env.insert("KLEYA_SPACE_WS".into(), workspace.as_str().to_owned());
        env.insert("GIT_AUTHOR_NAME".into(), author.author_name.clone());
        env.insert("GIT_AUTHOR_EMAIL".into(), author.author_email.clone());
        env.insert("GIT_COMMITTER_NAME".into(), author.author_name.clone());
        env.insert("GIT_COMMITTER_EMAIL".into(), author.author_email.clone());
        env.insert("JJ_USER".into(), author.author_name);
        env.insert("JJ_EMAIL".into(), author.author_email);

        if attached.config.commit_signing {
            if let Some(cs) = attached
                .leases
                .get(workspace)
                .and_then(|l| l.commit_signer.as_ref())
            {
                let pubkey = format_openssh_ed25519_pubkey(&cs.cert.commit_public_key)?;
                let mut pairs: Vec<(&str, String)> = vec![
                    ("gpg.format", "ssh".into()),
                    ("commit.gpgsign", "true".into()),
                    ("user.signingkey", format!("key::{pubkey}")),
                    ("gpg.ssh.program", self.options.sign_program.clone()),
                ];
                if let Some(mp) = &attached.mountpoint {
                    pairs.push((
                        "gpg.ssh.allowedSignersFile",
                        mp.join("repo/.git/kleya-space/allowed_signers")
                            .display()
                            .to_string(),
                    ));
                }
                env.insert("GIT_CONFIG_COUNT".into(), pairs.len().to_string());
                for (idx, (key, val)) in pairs.into_iter().enumerate() {
                    env.insert(format!("GIT_CONFIG_KEY_{idx}"), key.to_owned());
                    env.insert(format!("GIT_CONFIG_VALUE_{idx}"), val);
                }
            }
        }
        Ok(SpaceIpcResponse::ExecEnv { env })
    }

    async fn handle_sign_commit(
        &self,
        workspace: &WorkspaceName,
        vcs: CommitVcs,
        payload_b64: &str,
    ) -> Result<SpaceIpcResponse> {
        let payload = decode_commit_payload(payload_b64)?;
        let now = self.options.clock.now_unix();
        let mut guard = self.state.lock().await;
        let attached = guard.attached_mut(&self.options.space, self.options.clock.now_unix())?;
        if !attached.grant.allows_workspace_write(workspace) {
            return Err(SpaceError::Unauthorized {
                reason: format!("SpaceGrant does not permit signing in workspace '{workspace}'"),
            });
        }
        let time = self.ensure_fresh_commit_signer(attached, workspace).await?;
        let domain_keys = attached.require_live_subkeys(now)?.domain_keys.clone();
        let active = attached.active_lease(workspace)?;
        let (Some(cs), Some(time)) = (active.commit_signer.as_ref(), time) else {
            return Err(SpaceError::Unauthorized {
                reason: format!("commit signing is not active for workspace '{workspace}'"),
            });
        };
        let created_at = time.unix().max(cs.cert.issued_at);
        let signed =
            sign_commit_sshsig_and_attest(&cs.key, &cs.cert, vcs, &payload, None, created_at)?;
        let cert_id = cs.cert.cert_id;
        let payload_blake3 = signed.attestation.payload_blake3;
        // What ends the grant in the certificate also ends the attestation.
        let grant = cs.cert.grant.as_ref().unwrap_or(&attached.grant);
        let pending = PendingAttestation {
            attestation: signed.attestation,
            cert_expires_at: cs.cert.expires_at,
            member: grant.member,
            revocations: grant.revocations.clone(),
        };
        // The journal comes first: a signature that was handed out must not lose its attestation.
        journal(attached.local.store(), &domain_keys, &pending)?;
        let own = OwnRecord {
            time: time.record_time(&pending.key(&domain_keys)),
            record: pending.attestation,
        };
        attached.attestations_by_payload.insert(payload_blake3, own);
        if matches!(time, SigningTime::Sampled(_)) {
            let upload = self.upload_attestations(attached);
            match tokio::time::timeout(SIGNING_STORE_TIMEOUT, upload).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => warn!(error = %err, "commit attestation stays in the journal"),
                Err(_) => warn!("storing the commit attestation is slow; it stays in the journal"),
            }
        }
        Ok(SpaceIpcResponse::CommitSigned {
            sshsig_pem: signed.sshsig_pem,
            cert_id,
            payload_blake3,
        })
    }

    async fn handle_verify_commit(&self, rev: &str) -> Result<SpaceIpcResponse> {
        validate_rev(rev)?;
        let now = self.options.clock.now_unix();
        let mut guard = self.state.lock().await;
        let attached = guard.attached_mut(&self.options.space, self.options.clock.now_unix())?;
        self.refresh_access_if_reachable(attached).await?;
        let subkeys = attached.require_live_subkeys(now)?;
        let mountpoint = attached
            .mountpoint
            .as_ref()
            .filter(|_| attached.is_mounted())
            .ok_or_else(|| SpaceError::Validation {
                reason: "VerifyCommit over IPC requires a mounted Space".into(),
            })?;
        let raw = read_commit_object(&mountpoint.join("repo"), rev).await?;
        let records = CombinedCommitRecords {
            local_certs: &attached.certs_by_id,
            local_atts: &attached.attestations_by_payload,
            unstored: attached.local.store().journal_keys()?,
            store_time: self.store_clock.estimate(),
            s3: S3CommitRecords {
                store: attached.store.as_ref(),
                authority: attached.authority(subkeys),
            },
        };
        let (cert_id, author) = verify_commit_object(
            &raw,
            &attached.config.space_id,
            &subkeys.root_public_key,
            attached.known.revocations(),
            &records,
        )
        .await?;
        Ok(SpaceIpcResponse::CommitVerified {
            verified: true,
            cert_id,
            author,
        })
    }

    async fn handle_install_creds(
        &self,
        sealed: SealedCredentials,
        persist_s3: bool,
    ) -> Result<SpaceIpcResponse> {
        let now = self.options.clock.now_unix();
        let mut guard = self.state.lock().await;
        let attached = guard.attached_mut(&self.options.space, self.options.clock.now_unix())?;
        self.refresh_access_if_reachable(attached).await?;
        let subkeys = attached.require_live_subkeys(now)?;
        if sealed.space_id != attached.config.space_id {
            return Err(SpaceError::Unauthorized {
                reason: "SealedCredentials.space_id does not match attached Space".into(),
            });
        }
        if self
            .content
            .revoked_generation()
            .is_some_and(|rev| sealed.generation <= rev)
        {
            return Err(SpaceError::Unauthorized {
                reason: format!("credential generation {} is revoked", sealed.generation),
            });
        }
        let plaintext =
            open_credentials(&subkeys.domain_keys, &subkeys.root_public_key, &sealed, now)?;
        let mut packet: SessionPacket =
            serde_json::from_slice(&plaintext).map_err(|e| SpaceError::Serialization {
                reason: format!("failed to parse decrypted SessionPacket: {e}"),
            })?;
        if now >= packet.expires {
            return Err(SpaceError::GrantExpired {
                expires_at: packet.expires,
                now,
            });
        }
        let sealed_json = serde_json::to_vec(&sealed).map_err(|e| SpaceError::Serialization {
            reason: format!("failed to encode SealedCredentials: {e}"),
        })?;
        let sealed_b3 = Blake3Digest::hash(&sealed_json);
        if persist_s3 {
            attached
                .store
                .put(
                    s3_keys::grants_current(),
                    sealed_json,
                    PutCondition::Unconditional,
                )
                .await?;
        }
        let effective_expires = sealed.expires.min(packet.expires);
        let values = std::mem::take(&mut packet.values);
        self.content
            .install_creds(sealed.generation, effective_expires, values)?;
        let frame = ControlFrame::AnnounceCredentials {
            generation: sealed.generation,
            expires: effective_expires,
            sealed_b3,
        };
        drop(guard);
        let _ = self.mesh.announce(&frame).await;
        Ok(SpaceIpcResponse::Ok)
    }

    async fn handle_revoke_creds(&self) -> Result<SpaceIpcResponse> {
        let now = self.options.clock.now_unix();
        let guard = self.state.lock().await;
        let attached = guard.attached(&self.options.space, self.options.clock.now_unix())?;
        let _ = attached.require_live_subkeys(now)?;
        let host_endpoint = attached.host_endpoint;
        let store = Arc::clone(&attached.store);
        drop(guard);

        let generation = self.content.revoke_local_creds(host_endpoint);
        let frame = ControlFrame::RevokeCredentials { generation };
        let _ = store.delete(s3_keys::grants_current()).await;
        let _ = self.mesh.announce(&frame).await;
        Ok(SpaceIpcResponse::Ok)
    }
}

fn error_response(err: &SpaceError) -> SpaceIpcResponse {
    SpaceIpcResponse::Error {
        code: error_code(err),
        reason: err.to_string(),
    }
}

fn resolve_author(config: &SpaceConfig, workspace: &WorkspaceName) -> Result<AuthorIdentity> {
    let ws = workspace.as_str();
    match &config.author_template {
        Some(tpl) => AuthorIdentity::new(
            tpl.author_name.replace("{workspace}", ws),
            tpl.author_email.replace("{workspace}", ws),
        ),
        None => AuthorIdentity::new(
            format!("kleya-space-{ws}"),
            format!("{ws}@{}.kleya.invalid", config.space_name),
        ),
    }
}

/// Check whether `name` is safe to inject from a `SessionPacket` into `kleya space exec`.
#[must_use]
pub fn is_allowed_exec_env_key(name: &str) -> bool {
    if name.is_empty() || name.len() > ENV_NAME_BYTES_MAX {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_uppercase() {
        return false;
    }
    if !chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_') {
        return false;
    }
    if ENV_DENY_EXACT.contains(&name) {
        return false;
    }
    !ENV_DENY_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Decode the commit in a `SignCommit` request.
fn decode_commit_payload(payload_b64: &str) -> Result<Vec<u8>> {
    let payload = B64
        .decode(payload_b64)
        .map_err(|_| SpaceError::Validation {
            reason: "SignCommit.payload_b64 is not valid base64".into(),
        })?;
    if payload.len() > COMMIT_OBJECT_BYTES_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "commit payload",
            bytes: payload.len(),
            max: COMMIT_OBJECT_BYTES_MAX,
        });
    }
    Ok(payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_env_filter_blocks_sensitive_and_malformed_names() {
        assert!(is_allowed_exec_env_key("GH_TOKEN"));
        assert!(is_allowed_exec_env_key("AWS_SESSION_TOKEN"));
        assert!(is_allowed_exec_env_key("A"));
        for bad in [
            "",
            "lower_case",
            "1LEADING_DIGIT",
            "BAD-DASH",
            "PATH",
            "HOME",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "GIT_SSH_COMMAND",
            "GIT_CONFIG_COUNT",
            "KLEYA_SPACE",
            "JJ_USER",
            "SSH_AUTH_SOCK",
        ] {
            assert!(!is_allowed_exec_env_key(bad), "allowed {bad:?}");
        }
    }
}
