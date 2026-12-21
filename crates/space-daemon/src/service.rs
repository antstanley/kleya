//! Core `SpaceDaemon` service handling `SpaceIpcRequest`s, loopback `NFSv3`,
//! workspace leases, causal `.spack` → `.snap` → `WorkspaceLease` flushes, HTTP `412`
//! split-brain fencing/quarantine, memory-only commit signing, and session credentials.

use crate::{
    bus::{query_host_endpoint, KleyadSockets},
    content::ContentStore,
    hydrate::{MeshHydrator, PackletIndex, S3Fallback},
    limits::{BYTES_PER_GIB, COMMIT_CERT_TTL_SECONDS, COMMIT_OBJECT_BYTES_MAX},
    mesh::{Mesh, PeerClient},
    records::{
        get_sealed, put_sealed, read_commit_object, verify_commit_object, CommitRecords,
        S3CommitRecords, COMMIT_CERT_AAD, COMMIT_SIG_AAD, MANIFEST_AAD, PEER_PRESENCE_AAD,
    },
    snapshot_sync::{
        build_and_upload_workspace_snapshot, empty_workspace_digest, hydrate_snapshot_into_vfs,
        materialize_bundle_into_vfs, WorkspaceFlushParams,
    },
    wire::PeerAuth,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::Deserialize;
use space_core::{
    crypto::{
        format_openssh_ed25519_pubkey, open_attach_subkeys, open_credentials, random_bytes,
        s3_keys, sign_commit_signing_cert, sign_commit_sshsig_and_attest, sign_peer_presence,
        verify_space_grant, verify_space_manifest, AttachSubkeys, HybridSigningKeyPair,
        MlKem768KeyPair,
    },
    leases::{FlushOutcome, WorkspaceLeaseManager},
    model::{
        worker::validate_rev, AuthorIdentity, Blake3Digest, CommitAttestation, CommitSigningCert,
        CommitVcs, ControlFrame, IrohEndpointId, LeaseMode, SealedCredentials, SliceKind,
        SpaceConfig, SpaceGrant, SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse,
        SpaceManifest, SpaceName, VcsMode, WorkspaceName,
    },
    ports::{Clock, ObjectStore, PutCondition},
    slices::SpaceIgnore,
    Result, SpaceError,
};
use space_nfs::{
    mount_space, unmount_space, ChunkHydrator, ColdReadPolicy, EncryptedLocalStore, NfsServer,
    NfsServerHandle, SpaceVfs,
};
use space_s3::{S3ObjectStore, S3StoreConfig, StaticS3Credentials};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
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
        | SpaceError::SignatureInvalid { .. } => SpaceIpcErrorCode::Unauthorized,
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

/// Configuration for launching a [`SpaceDaemon`].
pub struct DaemonOptions {
    /// Space handle served by this process.
    pub space: SpaceName,
    /// `kleyad` runtime directory (`<run>/caps/spaces/<space>.sock`).
    pub run_dir: PathBuf,
    /// Base local state directory (`<state>/<space>/run-<hex>`).
    pub state_dir: PathBuf,
    /// Paths to `kleyad.sock` and `kleyad-streams.sock`.
    pub sockets: KleyadSockets,
    /// Optional in-memory or custom object store (used by integration tests).
    pub object_store_override: Option<Arc<dyn ObjectStore>>,
    /// Optional local cache size cap override in bytes.
    pub cache_max_bytes_override: Option<u64>,
    /// Program configured for `gpg.ssh.program` in `ExecEnv`.
    pub sign_program: String,
    /// Invoke OS `mount_nfs` / `mount -t nfs` when `AttachGrant` supplies `mountpoint`.
    pub allow_os_mount: bool,
    /// Wall-clock source.
    pub clock: Arc<dyn Clock>,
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

struct ActiveLease {
    mode: LeaseMode,
    vcs: VcsMode,
    epoch: u64,
    seq: u64,
    etag: String,
    snapshot: Blake3Digest,
    commit_signer: Option<CommitSigner>,
}

struct AttachedSpace {
    config: SpaceConfig,
    grant: SpaceGrant,
    /// Cleared and zeroized immediately when `clock.now_unix() >= grant.expires_at`.
    subkeys: Option<AttachSubkeys>,
    default_vcs: VcsMode,
    ignore: SpaceIgnore,
    store: Arc<dyn ObjectStore>,
    host_endpoint: IrohEndpointId,
    nfs: NfsServerHandle,
    vfs: Arc<SpaceVfs>,
    local_store: Arc<EncryptedLocalStore>,
    run_state_dir: PathBuf,
    mountpoint: Option<PathBuf>,
    os_mounted: bool,
    leases: BTreeMap<WorkspaceName, ActiveLease>,
    certs_by_id: BTreeMap<Blake3Digest, CommitSigningCert>,
    attestations_by_payload: BTreeMap<Blake3Digest, CommitAttestation>,
}

impl AttachedSpace {
    fn require_live_subkeys(&self, now: u64) -> Result<&AttachSubkeys> {
        if now >= self.grant.expires_at {
            return Err(SpaceError::GrantExpired {
                expires_at: self.grant.expires_at,
                now,
            });
        }
        self.subkeys.as_ref().ok_or(SpaceError::GrantExpired {
            expires_at: self.grant.expires_at,
            now,
        })
    }
}

#[derive(Default)]
struct DaemonState {
    host_endpoint: Option<IrohEndpointId>,
    attached: Option<AttachedSpace>,
}

struct CombinedCommitRecords<'a> {
    local_certs: &'a BTreeMap<Blake3Digest, CommitSigningCert>,
    local_atts: &'a BTreeMap<Blake3Digest, CommitAttestation>,
    s3: S3CommitRecords<'a>,
}

#[async_trait::async_trait]
impl CommitRecords for CombinedCommitRecords<'_> {
    async fn attestation(
        &self,
        payload_blake3: &Blake3Digest,
    ) -> Result<Option<CommitAttestation>> {
        if let Some(att) = self.local_atts.get(payload_blake3) {
            return Ok(Some(att.clone()));
        }
        self.s3.attestation(payload_blake3).await
    }

    async fn cert(&self, cert_id: &Blake3Digest) -> Result<Option<CommitSigningCert>> {
        if let Some(cert) = self.local_certs.get(cert_id) {
            return Ok(Some(cert.clone()));
        }
        self.s3.cert(cert_id).await
    }
}

/// Per-Space daemon service owning ephemeral member keys, mesh, hydrator, and `NFSv3`.
pub struct SpaceDaemon {
    options: DaemonOptions,
    member_signer: Arc<HybridSigningKeyPair>,
    kem: MlKem768KeyPair,
    mesh: Arc<Mesh>,
    content: Arc<ContentStore>,
    packlet_index: Arc<PackletIndex>,
    hydrator: Arc<MeshHydrator>,
    state: Mutex<DaemonState>,
    shutdown: CancellationToken,
}

impl SpaceDaemon {
    /// Construct a new unattached daemon with fresh ephemeral member and `ML-KEM-768` keys.
    pub fn new(
        options: DaemonOptions,
        control_socket: PathBuf,
        shutdown: CancellationToken,
    ) -> Result<Arc<Self>> {
        let member_signer = Arc::new(HybridSigningKeyPair::generate()?);
        let kem = MlKem768KeyPair::generate()?;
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
        Ok(Arc::new(Self {
            options,
            member_signer,
            kem,
            mesh,
            content,
            packlet_index,
            hydrator,
            state: Mutex::new(DaemonState::default()),
            shutdown,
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

    /// Loopback TCP port of the active `NFSv3` server, if attached.
    pub async fn nfs_port(&self) -> Option<u16> {
        self.state
            .lock()
            .await
            .attached
            .as_ref()
            .map(|a| a.nfs.port())
    }

    /// Borrow the mounted [`SpaceVfs`] handle if attached (for integration tests and inspection).
    pub async fn vfs(&self) -> Option<Arc<SpaceVfs>> {
        self.state
            .lock()
            .await
            .attached
            .as_ref()
            .map(|a| Arc::clone(&a.vfs))
    }

    /// Whether decrypted Space domain subkeys are currently resident in memory.
    pub async fn has_live_subkeys(&self) -> bool {
        self.state
            .lock()
            .await
            .attached
            .as_ref()
            .is_some_and(|a| a.subkeys.is_some())
    }

    /// Proactively evict and zeroize all in-memory Space subkeys, credentials, and commit-signing
    /// keys if the active `SpaceGrant` has expired.
    pub async fn evict_expired_grant_if_needed(&self) {
        let now = self.options.clock.now_unix();
        let should_clear_mesh = {
            let mut guard = self.state.lock().await;
            let Some(attached) = guard.attached.as_mut() else {
                return;
            };
            if now < attached.grant.expires_at {
                return;
            }
            let had_keys = attached.subkeys.take().is_some();
            for (ws, lease) in &mut attached.leases {
                attached.vfs.release_workspace_lease(ws);
                let _ = lease.commit_signer.take();
            }
            had_keys || self.content.has_active_creds()
        };
        if should_clear_mesh {
            self.hydrator.set_s3(None);
            self.packlet_index.clear();
            self.content.clear();
            let _ = self.mesh.set_auth(None).await;
            warn!(
                space = %self.options.space,
                "SpaceGrant expired; zeroized subkeys, credentials, and commit-signing keys"
            );
        }
    }

    /// Causally flush `ws/<workspace>` (`.spack` → `.snap` → `WorkspaceLease` `If-Match`),
    /// fencing and quarantining orphaned local edits to `ws/.quarantine/<ws>@epoch-<old>/`
    /// if S3 returns HTTP `412 Precondition Failed`.
    pub async fn flush_workspace(&self, workspace: &WorkspaceName) -> Result<Blake3Digest> {
        self.evict_expired_grant_if_needed().await;
        let mut guard = self.state.lock().await;
        let attached = guard
            .attached
            .as_mut()
            .ok_or_else(|| SpaceError::NotFound {
                key: format!("attached space '{}'", self.options.space),
            })?;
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
        self.evict_expired_grant_if_needed().await;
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
            Err(e) => (error_response(&e), false),
        }
    }

    async fn dispatch_ipc(&self, req: SpaceIpcRequest) -> Result<SpaceIpcResponse> {
        if !matches!(
            req,
            SpaceIpcRequest::EnrollInfo { .. }
                | SpaceIpcRequest::AttachGrant { .. }
                | SpaceIpcRequest::Unmount { .. }
        ) {
            self.evict_expired_grant_if_needed().await;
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
                self.handle_attach_grant(
                    *config,
                    *grant,
                    &mlkem768_ciphertext_b64,
                    &sealed_subkeys_b64,
                    mountpoint,
                    workspace,
                    lease_mode,
                )
                .await
            }
            SpaceIpcRequest::Status { .. } => self.handle_status().await,
            SpaceIpcRequest::Unmount { force, offline, .. } => {
                self.handle_unmount(force, offline).await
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
            mlkem768_encaps_key_b64: self.kem.encapsulation_key_b64(),
        })
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    async fn handle_attach_grant(
        &self,
        config: SpaceConfig,
        grant: SpaceGrant,
        ct_b64: &str,
        sealed_b64: &str,
        mountpoint: Option<String>,
        workspace: Option<WorkspaceName>,
        lease_mode: Option<LeaseMode>,
    ) -> Result<SpaceIpcResponse> {
        if config.space_name != self.options.space {
            return Err(SpaceError::Validation {
                reason: format!(
                    "config space '{}' does not match daemon space '{}'",
                    config.space_name, self.options.space
                ),
            });
        }
        if config.space_id != grant.space_id {
            return Err(SpaceError::Validation {
                reason: "config.space_id does not match grant.space_id".into(),
            });
        }
        let host_endpoint = self.resolve_host_endpoint().await?;
        if grant.member != host_endpoint {
            return Err(SpaceError::Unauthorized {
                reason: "SpaceGrant.member does not match this host's endpoint_id".into(),
            });
        }
        if grant.member_public_key != *self.member_signer.public_key() {
            return Err(SpaceError::Unauthorized {
                reason: "SpaceGrant.member_public_key does not match this daemon".into(),
            });
        }

        let subkeys = open_attach_subkeys(&self.kem, &grant, ct_b64, sealed_b64)?;
        if subkeys.root_public_key.space_id()? != config.space_id {
            return Err(SpaceError::Unauthorized {
                reason: "AttachSubkeys.root_public_key does not match SpaceId".into(),
            });
        }
        let now = self.options.clock.now_unix();
        verify_space_grant(&grant, &config.space_id, &subkeys.root_public_key, now)?;

        let store = build_object_store(
            &config,
            &subkeys,
            self.options.object_store_override.as_ref(),
        )
        .await?;

        // If `manifest.sealed` exists in S3, verify root signature and `key_check_b64` immediately.
        let mut default_vcs = VcsMode::Git;
        let mut ignore = SpaceIgnore::with_defaults();
        if let Some(manifest) = get_sealed::<SpaceManifest>(
            store.as_ref(),
            &subkeys.domain_keys,
            s3_keys::manifest(),
            MANIFEST_AAD,
        )
        .await?
        {
            verify_space_manifest(&manifest, &config.space_id, &subkeys.domain_keys)?;
            default_vcs = manifest.vcs;
            if !manifest.default_ignore.is_empty() {
                ignore = SpaceIgnore::from_patterns(manifest.default_ignore);
            }
        }

        let domain_keys = Arc::new(subkeys.domain_keys.clone());
        let peer_auth = Arc::new(PeerAuth {
            space_id: config.space_id,
            root_public_key: subkeys.root_public_key.clone(),
            grant: grant.clone(),
            signer: Arc::clone(&self.member_signer),
            keys: Arc::clone(&domain_keys),
        });

        let mut guard = self.state.lock().await;
        if let Some(existing) = guard.attached.as_mut() {
            if existing.config.space_id != config.space_id {
                return Err(SpaceError::Validation {
                    reason: "cannot re-attach daemon to a different SpaceId".into(),
                });
            }
            existing.config = config;
            existing.grant = grant;
            existing.subkeys = Some(subkeys);
            existing.default_vcs = default_vcs;
            existing.ignore = ignore;
            existing.store = Arc::clone(&store);
            // Revoke local write access & commit signers for any workspace excluded by the new grant.
            let revoked_ws: Vec<WorkspaceName> = existing
                .leases
                .keys()
                .filter(|ws| !existing.grant.allows_workspace_write(ws))
                .cloned()
                .collect();
            for ws in revoked_ws {
                existing.vfs.release_workspace_lease(&ws);
                existing.leases.remove(&ws);
            }
            for (ws, lease) in &mut existing.leases {
                let _ = existing.vfs.activate_workspace_lease(ws);
                if !existing.config.commit_signing {
                    lease.commit_signer = None;
                }
            }
            self.content
                .set_local(Some(Arc::clone(&existing.local_store)));
            self.hydrator.set_s3(Some(S3Fallback {
                store,
                keys: domain_keys,
            }));
            self.mesh.set_auth(Some(peer_auth)).await?;
            if let Some(ws) = workspace {
                self.attach_workspace_locked(
                    existing,
                    ws,
                    lease_mode.unwrap_or(LeaseMode::Strict),
                    false,
                )
                .await?;
            }
            self.publish_peer_presence(existing, now).await;
            return Ok(SpaceIpcResponse::Ok);
        }

        let attached = self
            .initialize_attached(
                config,
                grant,
                subkeys,
                default_vcs,
                ignore,
                store,
                host_endpoint,
                mountpoint,
            )
            .await?;
        self.content
            .set_local(Some(Arc::clone(&attached.local_store)));
        self.hydrator.set_s3(Some(S3Fallback {
            store: Arc::clone(&attached.store),
            keys: domain_keys,
        }));
        self.mesh.set_auth(Some(peer_auth)).await?;
        guard.attached = Some(attached);
        if let Some(existing) = guard.attached.as_mut() {
            if let Some(ws) = workspace {
                self.attach_workspace_locked(
                    existing,
                    ws,
                    lease_mode.unwrap_or(LeaseMode::Strict),
                    false,
                )
                .await?;
            }
            self.publish_peer_presence(existing, now).await;
        }
        Ok(SpaceIpcResponse::Ok)
    }

    #[allow(clippy::too_many_arguments)]
    async fn initialize_attached(
        &self,
        config: SpaceConfig,
        grant: SpaceGrant,
        subkeys: AttachSubkeys,
        default_vcs: VcsMode,
        ignore: SpaceIgnore,
        store: Arc<dyn ObjectStore>,
        host_endpoint: IrohEndpointId,
        mountpoint: Option<String>,
    ) -> Result<AttachedSpace> {
        let local_salt: [u8; 32] = random_bytes()?;
        let k_local = subkeys.domain_keys.derive_local_key(&local_salt);
        let run_tag: [u8; 8] = random_bytes()?;
        let run_state_dir = self
            .options
            .state_dir
            .join(config.space_name.as_str())
            .join(format!("run-{}", hex_bytes(&run_tag)));
        let cache_max_bytes = self
            .options
            .cache_max_bytes_override
            .unwrap_or_else(|| u64::from(config.cache_max_gib).saturating_mul(BYTES_PER_GIB));
        let local_store = Arc::new(EncryptedLocalStore::open(
            &run_state_dir,
            *k_local,
            cache_max_bytes,
        )?);
        let hydrator: Arc<dyn ChunkHydrator> = Arc::clone(&self.hydrator) as Arc<dyn ChunkHydrator>;
        let vfs = Arc::new(SpaceVfs::new(
            config.space_name.clone(),
            Arc::clone(&local_store),
            hydrator,
            ColdReadPolicy::default(),
        )?);
        let nfs = NfsServer::bind_loopback(Arc::clone(&vfs)).await?;
        let mut os_mounted = false;
        let mount_path = mountpoint.map(PathBuf::from);
        if let Some(mp) = &mount_path {
            vfs.set_mount_root(Some(mp.display().to_string()));
            if self.options.allow_os_mount {
                if let Err(err) = mount_space(nfs.port(), &config.space_name, mp).await {
                    nfs.shutdown().await;
                    let _ = std::fs::remove_dir_all(&run_state_dir);
                    return Err(err);
                }
                os_mounted = true;
            }
        }
        info!(
            space = %config.space_name,
            nfs_port = nfs.port(),
            os_mounted,
            "attached Space and bound loopback NFSv3"
        );
        Ok(AttachedSpace {
            config,
            grant,
            subkeys: Some(subkeys),
            default_vcs,
            ignore,
            store,
            host_endpoint,
            nfs,
            vfs,
            local_store,
            run_state_dir,
            mountpoint: mount_path,
            os_mounted,
            leases: BTreeMap::new(),
            certs_by_id: BTreeMap::new(),
            attestations_by_payload: BTreeMap::new(),
        })
    }

    async fn publish_peer_presence(&self, attached: &AttachedSpace, now: u64) {
        let Ok(subkeys) = attached.require_live_subkeys(now) else {
            return;
        };
        let signed_at = now.max(attached.grant.issued_at);
        let leased: Vec<WorkspaceName> = attached.leases.keys().cloned().collect();
        let Ok(presence) = sign_peer_presence(
            &self.member_signer,
            attached.config.space_id,
            attached.host_endpoint,
            Some(attached.grant.clone()),
            None,
            Vec::new(),
            leased,
            signed_at,
        ) else {
            return;
        };
        let key = s3_keys::peer_presence(&subkeys.domain_keys, &attached.host_endpoint);
        let _ = put_sealed(
            attached.store.as_ref(),
            &subkeys.domain_keys,
            &key,
            PEER_PRESENCE_AAD,
            &presence,
            PutCondition::Unconditional,
        )
        .await;
    }

    async fn handle_status(&self) -> Result<SpaceIpcResponse> {
        let now = self.options.clock.now_unix();
        let online_peers = self.mesh.online_peer_count().await;
        let guard = self.state.lock().await;
        let attached = guard
            .attached
            .as_ref()
            .ok_or_else(|| SpaceError::NotFound {
                key: format!("attached space '{}'", self.options.space),
            })?;
        let _ = attached.require_live_subkeys(now)?;
        Ok(SpaceIpcResponse::Status {
            space_name: attached.config.space_name.clone(),
            space_id: attached.config.space_id,
            mounted: true,
            mountpoint: attached
                .mountpoint
                .as_ref()
                .map(|p| p.display().to_string()),
            leased_workspaces: attached.leases.keys().cloned().collect(),
            online_peers,
        })
    }

    async fn handle_unmount(&self, force: bool, offline: bool) -> Result<SpaceIpcResponse> {
        let mut guard = self.state.lock().await;
        if let Some(attached) = guard.attached.as_mut() {
            let now = self.options.clock.now_unix();
            if !offline && attached.require_live_subkeys(now).is_ok() {
                if let Err(err) = self.release_all_leases(attached).await {
                    if !force {
                        return Err(err);
                    }
                    warn!(error = %err, "force unmount ignoring lease flush/release error");
                }
                if let Some(subkeys) = &attached.subkeys {
                    let peer_key =
                        s3_keys::peer_presence(&subkeys.domain_keys, &attached.host_endpoint);
                    let _ = attached.store.delete(&peer_key).await;
                }
            }
        }
        let attached = guard.attached.take();
        drop(guard);
        self.teardown_attached(attached, force).await?;
        Ok(SpaceIpcResponse::Ok)
    }

    /// Tear down any remaining attached Space, `NFSv3` server, and in-memory keys on exit.
    pub async fn shutdown_cleanup(&self) -> Result<()> {
        let attached = self.state.lock().await.attached.take();
        self.teardown_attached(attached, true).await
    }

    async fn teardown_attached(&self, attached: Option<AttachedSpace>, force: bool) -> Result<()> {
        self.hydrator.set_s3(None);
        self.packlet_index.clear();
        self.content.clear();
        self.mesh.unregister().await;
        let Some(attached) = attached else {
            return Ok(());
        };
        let AttachedSpace {
            nfs,
            mountpoint,
            os_mounted,
            run_state_dir,
            ..
        } = attached;
        if os_mounted {
            if let Some(mp) = &mountpoint {
                if let Err(e) = unmount_space(mp, force).await {
                    if !force {
                        nfs.shutdown().await;
                        return Err(e);
                    }
                    warn!(error = %e, "force unmount ignoring OS umount error");
                }
            }
        }
        nfs.shutdown().await;
        let _ = std::fs::remove_dir_all(&run_state_dir);
        let _ = &self.shutdown;
        Ok(())
    }

    async fn flush_workspace_locked(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
    ) -> Result<Blake3Digest> {
        let now = self.options.clock.now_unix();
        let active = attached
            .leases
            .get(workspace)
            .ok_or_else(|| SpaceError::NotFound {
                key: format!("active lease '{workspace}'"),
            })?;
        let (epoch, next_seq, etag, mode, vcs) = (
            active.epoch,
            active.seq.saturating_add(1),
            active.etag.clone(),
            active.mode,
            active.vcs,
        );
        let parent_snapshot =
            (active.snapshot != empty_workspace_digest()).then_some(active.snapshot);
        let subkeys = attached.require_live_subkeys(now)?.clone();
        verify_space_grant(
            &attached.grant,
            &attached.config.space_id,
            &subkeys.root_public_key,
            now,
        )?;

        let (snap_digest, bundle) = build_and_upload_workspace_snapshot(WorkspaceFlushParams {
            vfs: &attached.vfs,
            store: attached.store.as_ref(),
            packlet_index: &self.packlet_index,
            content: &self.content,
            signer: &self.member_signer,
            grant: &attached.grant,
            keys: &subkeys.domain_keys,
            space_id: attached.config.space_id,
            workspace,
            epoch,
            seq: next_seq,
            parent_snapshot,
            host_endpoint: attached.host_endpoint,
            now_unix: now,
            ignore: attached.ignore.clone(),
        })
        .await?;

        let mgr = WorkspaceLeaseManager::new(
            attached.config.space_id,
            &subkeys.root_public_key,
            &subkeys.domain_keys,
            attached.store.as_ref(),
        );
        let outcome = mgr
            .flush_or_fence(
                &self.member_signer,
                Some(attached.grant.clone()),
                workspace,
                attached.host_endpoint,
                epoch,
                etag,
                mode,
                vcs,
                snap_digest,
                now.max(attached.grant.issued_at),
            )
            .await?;

        match outcome {
            FlushOutcome::Flushed { new_etag } => {
                self.record_flushed_snapshot(
                    attached,
                    workspace,
                    epoch,
                    next_seq,
                    new_etag,
                    snap_digest,
                )
                .await;
                Ok(snap_digest)
            }
            FlushOutcome::Fenced {
                quarantine,
                winning_lease,
                ..
            } => {
                self.apply_fenced_quarantine(
                    attached,
                    &subkeys,
                    workspace,
                    &bundle,
                    quarantine.fenced_epoch,
                    winning_lease.epoch,
                    &winning_lease.root_snapshot,
                    now,
                )
                .await
            }
        }
    }

    async fn record_flushed_snapshot(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
        epoch: u64,
        seq: u64,
        new_etag: String,
        snap_digest: Blake3Digest,
    ) {
        if let Some(slot) = attached.leases.get_mut(workspace) {
            slot.etag = new_etag;
            slot.snapshot = snap_digest;
            slot.seq = seq;
        }
        let _ = self
            .mesh
            .announce(&ControlFrame::AnnounceSnapshot {
                slice: SliceKind::LeasedWorkspace,
                workspace: Some(workspace.clone()),
                epoch,
                seq,
                snapshot_b3: snap_digest,
                inline_small_tree: None,
            })
            .await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_fenced_quarantine(
        &self,
        attached: &mut AttachedSpace,
        subkeys: &AttachSubkeys,
        workspace: &WorkspaceName,
        orphaned_bundle: &space_core::merkle::SnapshotBundle,
        fenced_epoch: u64,
        winning_epoch: u64,
        winning_snapshot: &Blake3Digest,
        now: u64,
    ) -> Result<Blake3Digest> {
        attached.vfs.fence_workspace(workspace);
        attached.leases.remove(workspace);
        let quarantine_dir = format!("ws/.quarantine/{workspace}@epoch-{fenced_epoch}");
        let _ = materialize_bundle_into_vfs(&attached.vfs, orphaned_bundle, &quarantine_dir);
        let ws_dir = format!("ws/{workspace}");
        let _ = hydrate_snapshot_into_vfs(
            &attached.vfs,
            &self.mesh,
            attached.store.as_ref(),
            &subkeys.domain_keys,
            attached.config.space_id,
            &subkeys.root_public_key,
            winning_snapshot,
            &ws_dir,
        )
        .await;
        self.publish_peer_presence(attached, now).await;
        Err(SpaceError::LeaseFenced {
            workspace: workspace.to_string(),
            local_epoch: fenced_epoch,
            remote_epoch: winning_epoch,
        })
    }

    async fn release_all_leases(&self, attached: &mut AttachedSpace) -> Result<()> {
        let workspaces: Vec<WorkspaceName> = attached.leases.keys().cloned().collect();
        for ws in workspaces {
            self.release_workspace_locked(attached, &ws).await?;
        }
        Ok(())
    }

    async fn release_workspace_locked(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
    ) -> Result<()> {
        let final_snapshot = self.flush_workspace_locked(attached, workspace).await?;
        let now = self.options.clock.now_unix();
        let subkeys = attached.require_live_subkeys(now)?;
        let mgr = WorkspaceLeaseManager::new(
            attached.config.space_id,
            &subkeys.root_public_key,
            &subkeys.domain_keys,
            attached.store.as_ref(),
        );
        mgr.release(
            &self.member_signer,
            Some(attached.grant.clone()),
            workspace,
            attached.host_endpoint,
            final_snapshot,
            now.max(attached.grant.issued_at),
        )
        .await?;
        attached.vfs.release_workspace_lease(workspace);
        // Removing ActiveLease drops and zeroizes its memory-only commit-signing key.
        attached.leases.remove(workspace);
        Ok(())
    }

    async fn handle_ws_attach(
        &self,
        workspace: WorkspaceName,
        mode: LeaseMode,
        takeover: bool,
    ) -> Result<SpaceIpcResponse> {
        let now = self.options.clock.now_unix();
        let mut guard = self.state.lock().await;
        let attached = guard
            .attached
            .as_mut()
            .ok_or_else(|| SpaceError::NotFound {
                key: format!("attached space '{}'", self.options.space),
            })?;
        self.attach_workspace_locked(attached, workspace, mode, takeover)
            .await?;
        self.publish_peer_presence(attached, now).await;
        Ok(SpaceIpcResponse::Ok)
    }

    async fn attach_workspace_locked(
        &self,
        attached: &mut AttachedSpace,
        workspace: WorkspaceName,
        mode: LeaseMode,
        takeover: bool,
    ) -> Result<()> {
        if !attached.grant.allows_workspace_write(&workspace) {
            return Err(SpaceError::Unauthorized {
                reason: format!("SpaceGrant does not permit writing workspace '{workspace}'"),
            });
        }
        let now = self.options.clock.now_unix();
        let subkeys = attached.require_live_subkeys(now)?.clone();
        verify_space_grant(
            &attached.grant,
            &attached.config.space_id,
            &subkeys.root_public_key,
            now,
        )?;
        let signed_at = now.max(attached.grant.issued_at);
        let mgr = WorkspaceLeaseManager::new(
            attached.config.space_id,
            &subkeys.root_public_key,
            &subkeys.domain_keys,
            attached.store.as_ref(),
        );
        let (lease, etag, hydrate_existing) = if mgr.fetch(&workspace, now).await?.is_none() {
            let (lease, etag) = mgr
                .create_initial(
                    &self.member_signer,
                    Some(attached.grant.clone()),
                    workspace.clone(),
                    Some(attached.host_endpoint),
                    mode,
                    attached.default_vcs,
                    empty_workspace_digest(),
                    signed_at,
                )
                .await?;
            (lease, etag, false)
        } else {
            let (lease, etag) = mgr
                .attach(
                    &self.member_signer,
                    Some(attached.grant.clone()),
                    &workspace,
                    attached.host_endpoint,
                    mode,
                    takeover,
                    signed_at,
                )
                .await?;
            (lease, etag, true)
        };
        attached.vfs.activate_workspace_lease(&workspace)?;
        if hydrate_existing && lease.root_snapshot != empty_workspace_digest() {
            let ws_rel = format!("ws/{workspace}");
            hydrate_snapshot_into_vfs(
                &attached.vfs,
                &self.mesh,
                attached.store.as_ref(),
                &subkeys.domain_keys,
                attached.config.space_id,
                &subkeys.root_public_key,
                &lease.root_snapshot,
                &ws_rel,
            )
            .await?;
        }

        let commit_signer = if attached.config.commit_signing {
            Some(
                self.mint_commit_signer(attached, &subkeys, &workspace, lease.epoch, now)
                    .await?,
            )
        } else {
            None
        };
        attached.leases.insert(
            workspace,
            ActiveLease {
                mode: lease.mode,
                vcs: lease.vcs,
                epoch: lease.epoch,
                seq: 0,
                etag,
                snapshot: lease.root_snapshot,
                commit_signer,
            },
        );
        Ok(())
    }

    async fn mint_commit_signer(
        &self,
        attached: &mut AttachedSpace,
        subkeys: &AttachSubkeys,
        workspace: &WorkspaceName,
        epoch: u64,
        now: u64,
    ) -> Result<CommitSigner> {
        let issued_at = now.max(attached.grant.issued_at);
        let expires_at = attached
            .grant
            .expires_at
            .min(issued_at.saturating_add(COMMIT_CERT_TTL_SECONDS));
        if expires_at <= issued_at || now >= attached.grant.expires_at {
            return Err(SpaceError::GrantExpired {
                expires_at: attached.grant.expires_at,
                now,
            });
        }
        let key = HybridSigningKeyPair::generate()?;
        let author = resolve_author(&attached.config, workspace)?;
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
        let cert_key = s3_keys::commit_cert(&subkeys.domain_keys, &cert.cert_id);
        put_sealed(
            attached.store.as_ref(),
            &subkeys.domain_keys,
            &cert_key,
            COMMIT_CERT_AAD,
            &cert,
            PutCondition::Unconditional,
        )
        .await?;
        attached.certs_by_id.insert(cert.cert_id, cert.clone());
        let all_certs: Vec<CommitSigningCert> = attached.certs_by_id.values().cloned().collect();
        attached.vfs.update_allowed_signers(&all_certs)?;
        Ok(CommitSigner { key, cert })
    }

    async fn ensure_fresh_commit_signer(
        &self,
        attached: &mut AttachedSpace,
        workspace: &WorkspaceName,
        now: u64,
    ) -> Result<()> {
        if !attached.config.commit_signing {
            return Ok(());
        }
        let subkeys = attached.require_live_subkeys(now)?.clone();
        let needs_rotation = attached.leases.get(workspace).and_then(|l| {
            let needs = l
                .commit_signer
                .as_ref()
                .is_none_or(|cs| now >= cs.cert.expires_at);
            needs.then_some(l.epoch)
        });
        if let Some(epoch) = needs_rotation {
            let fresh = self
                .mint_commit_signer(attached, &subkeys, workspace, epoch, now)
                .await?;
            if let Some(lease) = attached.leases.get_mut(workspace) {
                lease.commit_signer = Some(fresh);
            }
        }
        Ok(())
    }

    async fn handle_ws_release(&self, workspace: WorkspaceName) -> Result<SpaceIpcResponse> {
        let now = self.options.clock.now_unix();
        let mut guard = self.state.lock().await;
        let attached = guard
            .attached
            .as_mut()
            .ok_or_else(|| SpaceError::NotFound {
                key: format!("attached space '{}'", self.options.space),
            })?;
        self.release_workspace_locked(attached, &workspace).await?;
        self.publish_peer_presence(attached, now).await;
        Ok(SpaceIpcResponse::Ok)
    }

    async fn handle_exec_env(&self, workspace: &WorkspaceName) -> Result<SpaceIpcResponse> {
        let now = self.options.clock.now_unix();
        let mut guard = self.state.lock().await;
        let attached = guard
            .attached
            .as_mut()
            .ok_or_else(|| SpaceError::NotFound {
                key: format!("attached space '{}'", self.options.space),
            })?;
        let _ = attached.require_live_subkeys(now)?;
        self.ensure_fresh_commit_signer(attached, workspace, now)
            .await?;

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
        let now = self.options.clock.now_unix();
        let mut guard = self.state.lock().await;
        let attached = guard
            .attached
            .as_mut()
            .ok_or_else(|| SpaceError::NotFound {
                key: format!("attached space '{}'", self.options.space),
            })?;
        if !attached.grant.allows_workspace_write(workspace) {
            return Err(SpaceError::Unauthorized {
                reason: format!("SpaceGrant does not permit signing in workspace '{workspace}'"),
            });
        }
        self.ensure_fresh_commit_signer(attached, workspace, now)
            .await?;
        let domain_keys = attached.require_live_subkeys(now)?.domain_keys.clone();
        let active = attached
            .leases
            .get(workspace)
            .ok_or_else(|| SpaceError::NotFound {
                key: format!("active lease '{workspace}'"),
            })?;
        let cs = active
            .commit_signer
            .as_ref()
            .ok_or_else(|| SpaceError::Unauthorized {
                reason: format!("commit signing is not active for workspace '{workspace}'"),
            })?;
        let signed = sign_commit_sshsig_and_attest(
            &cs.key,
            &cs.cert,
            vcs,
            &payload,
            None,
            now.max(cs.cert.issued_at),
        )?;
        let cert_id = cs.cert.cert_id;
        let payload_blake3 = signed.attestation.payload_blake3;
        let sig_key = s3_keys::commit_sig(&domain_keys, &payload_blake3);
        put_sealed(
            attached.store.as_ref(),
            &domain_keys,
            &sig_key,
            COMMIT_SIG_AAD,
            &signed.attestation,
            PutCondition::Unconditional,
        )
        .await?;
        attached
            .attestations_by_payload
            .insert(payload_blake3, signed.attestation);
        Ok(SpaceIpcResponse::CommitSigned {
            sshsig_pem: signed.sshsig_pem,
            cert_id,
            payload_blake3,
        })
    }

    async fn handle_verify_commit(&self, rev: &str) -> Result<SpaceIpcResponse> {
        validate_rev(rev)?;
        let now = self.options.clock.now_unix();
        let guard = self.state.lock().await;
        let attached = guard
            .attached
            .as_ref()
            .ok_or_else(|| SpaceError::NotFound {
                key: format!("attached space '{}'", self.options.space),
            })?;
        let subkeys = attached.require_live_subkeys(now)?;
        let mountpoint = attached
            .mountpoint
            .as_ref()
            .ok_or_else(|| SpaceError::Validation {
                reason: "VerifyCommit over IPC requires an active mountpoint".into(),
            })?;
        let raw = read_commit_object(&mountpoint.join("repo"), rev).await?;
        let records = CombinedCommitRecords {
            local_certs: &attached.certs_by_id,
            local_atts: &attached.attestations_by_payload,
            s3: S3CommitRecords {
                store: attached.store.as_ref(),
                keys: &subkeys.domain_keys,
            },
        };
        let (cert_id, author) = verify_commit_object(
            &raw,
            &attached.config.space_id,
            &subkeys.root_public_key,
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
        let attached = guard
            .attached
            .as_mut()
            .ok_or_else(|| SpaceError::NotFound {
                key: format!("attached space '{}'", self.options.space),
            })?;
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
        let attached = guard
            .attached
            .as_ref()
            .ok_or_else(|| SpaceError::NotFound {
                key: format!("attached space '{}'", self.options.space),
            })?;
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

fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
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
