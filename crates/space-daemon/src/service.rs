//! Core `SpaceDaemon` service handling `SpaceIpcRequest`s, the owner-only `NFSv3` mount,
//! workspace leases, causal `.spack` → `.snap` → `WorkspaceLease` flushes, HTTP `412`
//! split-brain fencing/quarantine, memory-only commit signing, and session credentials.

use crate::{
    access::{saved_access_path, AccessFollower},
    attestations::{journal, upload_journal, PendingAttestation},
    bus::{query_host, query_host_endpoint, KleyadSockets},
    claims::Claims,
    content::ContentStore,
    contributions::reader::RepoReader,
    format::{saved_format_path, FormatFollower},
    host_files::HostFiles,
    hydrate::PackletIndex,
    lease_watch::LeaseWatch,
    limits::{
        COMMIT_CERT_TTL_SECONDS, COMMIT_OBJECT_BYTES_MAX, DAEMON_REVISION, HOST_INFO_TIMEOUT,
        LAST_WRITE_BACK_PATIENCE, PEER_ADDRS_MAX, SIGNING_STORE_TIMEOUT,
    },
    local_store::{Setting, StoreDir, Wish},
    mesh::{Mesh, PeerClient},
    os_mount::OsMounts,
    peers::PeerConnector,
    quarantine::progress::Restores,
    records::{
        put_sealed, read_commit_object, verify_commit_object, CommitRecords, CommitVerdict,
        S3CommitRecords,
    },
    snapshot_sync::empty_workspace_digest,
    sources::MeshHydrator,
    store_move::Moves,
    store_time::{SigningTime, StoreClock},
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_core::secrets::is_credential_variable;
use kleya_ipc::ProgramPlace;
use serde::Deserialize;
use space_core::{
    access::Revocations,
    authority::{AcceptedLease, COMMIT_CERT_AAD, PEER_PRESENCE_AAD},
    crypto::{
        format_openssh_ed25519_pubkey, open_credentials, s3_keys, sign_commit_signing_cert,
        sign_commit_sshsig_and_attest, sign_peer_presence, AttachSubkeys, HybridSigningKeyPair,
        MlKem768KeyPair, SnapshotRoots, SpaceDomainKeys,
    },
    leases::HeldLease,
    limits::SPACE_FORMAT_FIRST,
    model::{
        worker::validate_rev, Blake3Digest, CommitAttestation, CommitSigningCert, CommitVcs,
        ControlFrame, HostBuild, HydrationStatus, IrohEndpointId, KeyId, LeaseMode, MountSupport,
        SealedCredentials, SpaceConfig, SpaceGrant, SpaceIpcErrorCode, SpaceIpcRequest,
        SpaceIpcResponse, SpaceName, WorkspaceName,
    },
    ports::{Clock, Moment, ObjectStore, PutCondition},
    record_time::{attestation_too_late, RecordTime, StoreTime},
    Result, SpaceError,
};
use space_nfs::{crash_point, EncryptedLocalStore, NfsAddress, SpaceVfs, StuckMount};
use space_s3::{S3ObjectStore, S3StoreConfig, StaticS3Credentials};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::{atomic::AtomicBool, Arc, PoisonError, Weak},
    time::Duration,
};
use tokio::sync::Mutex;
use tracing::warn;
use zeroize::Zeroize;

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
        | SpaceError::LeaseRolledBack { .. }
        | SpaceError::RootRolledBack { .. } => SpaceIpcErrorCode::Unauthorized,
        SpaceError::NotFound { .. } => SpaceIpcErrorCode::NotFound,
        SpaceError::InvalidIdentifier { .. }
        | SpaceError::Validation { .. }
        | SpaceError::PayloadTooLarge { .. }
        | SpaceError::Outdated(_)
        | SpaceError::OutdatedCommand { .. }
        | SpaceError::AlreadyExists { .. }
        | SpaceError::Conflict { .. } => SpaceIpcErrorCode::Invalid,
        SpaceError::Crypto { .. }
        | SpaceError::Storage { .. }
        | SpaceError::PreconditionFailed { .. }
        | SpaceError::Serialization { .. }
        | SpaceError::Compression { .. }
        | SpaceError::IntegrityMismatch { .. }
        | SpaceError::FlushIncomplete { .. }
        | SpaceError::PublicationIncomplete { .. }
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

/// Why something has ended that nobody waits for any more.
fn stopped(what: &str) -> SpaceError {
    SpaceError::Io(std::io::Error::other(format!("{what} was stopped")))
}

mod access;
mod announced;
mod attach;
mod author;
mod checkouts;
mod contribute;
mod copy;
mod durable;
mod flush;
mod flusher;
mod heartbeat;
mod host_files;
mod jj_setting;
mod names;
mod narrow;
mod place;
mod publish;
mod quarantine;
pub(crate) mod refused;
mod release;
mod state;
mod store_place;
mod takeover;
mod teardown;
mod turns;

use access::AccessAttempts;
use attach::AttachRequest;
use author::{author_env, space_author};
use contribute::Contributions;
use names::NameCalls;
use place::Place;
use publish::Publications;
use quarantine::RestoreRequest;
use refused::Asked;
use state::{not_attached, AttachedSpace, DaemonState, SpaceState};
use teardown::Teardown;
use turns::Flushes;

/// Configuration for launching a [`SpaceDaemon`].
#[derive(Clone)]
pub struct DaemonOptions {
    /// Space handle served by this process.
    pub space: SpaceName,
    /// `kleyad` runtime directory (`<run>/caps/spaces/<space>.sock`).
    pub run_dir: PathBuf,
    /// Base local state directory (`<state>/<space>/store`).
    pub state_dir: PathBuf,
    /// Home directory below which a Space is mounted if nobody says where.
    pub home_dir: Option<PathBuf>,
    /// Directory for caches of the user who runs this daemon, below which host files are.
    pub cache_home: Option<PathBuf>,
    /// `XDG_CONFIG_HOME` of the user, if it is set. `jj` keeps the settings of repositories there.
    pub config_home: Option<PathBuf>,
    /// Paths to `kleyad.sock` and `kleyad-streams.sock`.
    pub sockets: KleyadSockets,
    /// Optional in-memory or custom object store (used by integration tests).
    pub object_store_override: Option<Arc<dyn ObjectStore>>,
    /// Optional local cache size cap override in bytes.
    pub cache_max_bytes_override: Option<u64>,
    /// How to mount and unmount the mountpoint that `AttachGrant` names.
    pub os_mounts: Arc<dyn OsMounts>,
    /// Clocks of the host.
    pub clock: Arc<dyn Clock>,
    /// Limit on writing back and unmounting a Space whose grant has ended.
    pub last_write_back_timeout: Duration,
    /// Check leases only when [`SpaceDaemon::heartbeat`] is called (used by integration tests that
    /// decide on the order of all requests).
    pub heartbeats_on_request: bool,
    /// Whether workspaces are flushed, and a local copy is copied in and kept in step, without
    /// being asked to. A test that decides about each flush itself turns this off, and calls
    /// [`SpaceDaemon::tend_local_copy`].
    pub flushes_in_background: bool,
    /// Whether shared data and contributions of other hosts are looked for without being asked to,
    /// and shared data is published. A test that decides about each look calls
    /// [`SpaceDaemon::publish_shared`] and [`SpaceDaemon::apply_contributions`].
    pub follows_contributions: bool,
    /// Newest format of shared data that this daemon knows: `SPACE_FORMAT`, unless a test runs an
    /// older or a newer daemon.
    pub space_format: u32,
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
    carry: Arc<BTreeSet<Blake3Digest>>,
    /// Snapshot last known to be complete. The next one names it as its parent, which keeps it
    /// stored for hosts that are still working from it.
    confirmed: Blake3Digest,
    /// A moment at which the stored lease was this host's, or [`Moment::LONG_AGO`]. Heartbeats
    /// note later ones in the [`LeaseWatch`] only.
    checked: Moment,
    /// Roots of its trees. A flush of the same trees uploads nothing.
    confirmed_roots: Option<SnapshotRoots>,
    /// Why its contribution is not the newest, if it is not.
    contribution_error: Option<String>,
    /// When this host last stored a snapshot of it with the newest contribution.
    last_contributed_at: Option<u64>,
    /// When this host last confirmed a flush.
    last_flush_at: Option<u64>,
    /// Why the last flush failed, unless one has succeeded since.
    last_error: Option<String>,
    /// Another host has the workspace, and its quarantine is not confirmed yet. It is never
    /// writable again under this lease.
    is_superseded: bool,
    commit_signer: Option<CommitSigner>,
}

/// Record this daemon signed itself, with the time by which it is judged here.
#[derive(Clone)]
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
    access: Arc<AccessFollower>,
    /// The format of the Space as this host follows it. Survives re-attachment as well.
    format: Arc<FormatFollower>,
    /// The files in `shared/claims/`.
    claims: Arc<Claims>,
    /// The held leases as heartbeats and writes see them.
    leases: Arc<LeaseWatch>,
    /// Survives re-attachment, so that commit signing always has a sample to estimate from.
    store_clock: Arc<StoreClock>,
    /// What Git and `jj` have said about the repository.
    repo_reader: Arc<RepoReader>,
    /// What other hosts contribute. A pass over it comes before `state`, but not before a turn.
    contributions: Contributions,
    /// The shared slices. A pass over them comes after a turn and before `state`.
    publications: Publications,
    /// Requests about names in `shared/`. They never lock `state`.
    names: Arc<NameCalls>,
    /// Where the local store is or will be.
    store_dir: StoreDir,
    /// Files that tools keep outside the mount.
    host_files: Arc<HostFiles>,
    /// Held while the record of its place is read or changed on another thread. Comes after
    /// `state`, and nothing else is locked after it.
    placing: Mutex<()>,
    /// The move of the local store that is under way.
    moves: Moves,
    /// Restores of quarantines under way. Whoever asks how far one is locks nothing else.
    restores: Restores,
    /// Set while the daemon deletes what an interrupted change of the place has left.
    is_tidying: AtomicBool,
    /// Flushes under way. Their turns come before `state`.
    flushes: Flushes,
    /// Notified when the local copy has something to do at once.
    copy_wanted: tokio::sync::Notify,
    /// Held for a whole teardown, which locks `state` only at times.
    teardown: Mutex<()>,
    /// Held from when a new grant is about to replace the last one until it has. Comes before
    /// turns and `state`.
    attaching: Mutex<()>,
    /// Held while a Space whose grant has ended is written back and unmounted. Comes before
    /// `state`, which is locked for the last step only.
    suspending: Mutex<()>,
    /// What programs have written before the end of a grant and could not be stored.
    lost_writes: std::sync::Mutex<Option<String>>,
    /// Whether the system says that some of it was refused, and the server knows nothing of that.
    has_unseen_refusal: Arc<AtomicBool>,
    /// What mounts that were removed by force have left, the oldest first.
    stuck_mounts: std::sync::Mutex<Vec<StuckMount>>,
    /// Whether this host can mount, once that is known for good. Locked during a trial, and with
    /// no other lock.
    mount_support: Mutex<Option<MountSupport>>,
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
        let access = saved_access_path(&options.state_dir, &options.space);
        let access = Arc::new(AccessFollower::new(access));
        let format = saved_format_path(&options.state_dir, &options.space);
        let format = FormatFollower::new(format, options.space.clone(), options.space_format);
        let store_dir = StoreDir::new(&options.state_dir, &options.space);
        let home = options.home_dir.clone();
        let host_files = HostFiles::new(options.cache_home.clone(), store_dir.clone());
        let leases = Arc::new(LeaseWatch::new(Arc::clone(&options.clock)));
        let store_clock = Arc::new(StoreClock::default());
        let claims = Claims::new(
            Arc::clone(&options.clock),
            Arc::clone(&store_clock),
            Arc::clone(&access),
            Arc::clone(&leases),
        );
        Ok(Arc::new_cyclic(|this| Self {
            names: NameCalls::new(Weak::clone(this)),
            claims,
            leases,
            store_dir,
            host_files: Arc::new(host_files),
            placing: Mutex::new(()),
            moves: Moves::new(Weak::clone(this)),
            restores: Restores::default(),
            is_tidying: AtomicBool::new(false),
            options,
            member_signer,
            kem,
            peers: PeerConnector::new(Arc::clone(&mesh)),
            mesh,
            content,
            packlet_index,
            hydrator,
            access,
            format: Arc::new(format),
            store_clock,
            repo_reader: Arc::default(),
            contributions: Contributions::new(home),
            publications: Publications::default(),
            flushes: Flushes::default(),
            copy_wanted: tokio::sync::Notify::new(),
            teardown: Mutex::new(()),
            attaching: Mutex::new(()),
            suspending: Mutex::new(()),
            lost_writes: std::sync::Mutex::default(),
            has_unseen_refusal: Arc::default(),
            stuck_mounts: std::sync::Mutex::default(),
            mount_support: Mutex::default(),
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
        dir.has_store().then(|| dir.path())
    }

    /// Give up the lock of a place that an earlier version has used, when the daemon ends.
    pub(crate) fn release_place(&self) {
        self.store_dir.release_place();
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

    /// Publish a chunk into the encrypted local cache so peers can fetch it.
    pub fn publish_chunk(&self, bytes: &[u8]) -> Result<Blake3Digest> {
        self.content.publish_chunk(bytes)
    }

    /// Drop every sealed `.snap` that is kept in memory.
    pub fn forget_snapshots(&self) {
        self.content.forget_snapshots();
    }

    /// Retain a sealed `.snap` payload for peer `FETCH_SNAPSHOT` streams.
    pub fn publish_snapshot(&self, workspace: &WorkspaceName, bytes: Vec<u8>) -> Blake3Digest {
        self.content.publish_snapshot(workspace, bytes)
    }

    /// Dial a peer over `kleyad` and complete the inner post-quantum handshake.
    pub async fn connect_peer(
        &self,
        peer: IrohEndpointId,
        relay_url: Option<String>,
        direct_addrs: Vec<String>,
    ) -> Result<Arc<PeerClient>> {
        self.end_grant(Some(LAST_WRITE_BACK_PATIENCE)).await;
        self.mesh.connect_peer(peer, relay_url, direct_addrs).await
    }

    /// Dispatch one validated [`SpaceIpcRequest`], returning `(response, should_exit)`.
    pub async fn handle_ipc(&self, req: SpaceIpcRequest) -> (SpaceIpcResponse, bool) {
        if let Err(e) = req.validate() {
            return (error_response(&e), false);
        }
        let is_unmount = matches!(req, SpaceIpcRequest::Unmount { .. });
        let answer = self.dispatch_ipc(req).await;
        match self.with_what_waits(answer).await {
            Ok(resp) => (resp, is_unmount),
            Err(e) if is_unmount => (self.explain_failed_unmount(&e).await, false),
            Err(e) => (error_response(&e), false),
        }
    }

    /// Have a refusal because this host is outdated say whether shared changes wait here.
    async fn with_what_waits(&self, answer: Result<SpaceIpcResponse>) -> Result<SpaceIpcResponse> {
        let Err(SpaceError::Outdated(mut outdated)) = answer else {
            return answer;
        };
        if let Ok(attached) = self.lock_attached().await {
            // The refusal says more than why this cannot be read.
            let durability = attached.durability(&BTreeSet::new(), &self.shared_reports());
            outdated.changes_wait =
                durability.is_ok_and(|durability| durability.status.shared.is_pending());
        }
        Err(SpaceError::Outdated(outdated))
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

    /// End a grant that is over before `request` is looked at.
    ///
    /// A refresh reads before it waits for the state, and then suspends the Space itself. Who asks
    /// for the state of a lease is not to wait for the state of the Space, which can be locked
    /// while the store is slow to answer.
    async fn end_grant_before(&self, request: &SpaceIpcRequest) {
        if !matches!(
            request,
            SpaceIpcRequest::RefreshAccess { .. }
                | SpaceIpcRequest::WsLease { .. }
                | SpaceIpcRequest::MoveStore { .. }
                | SpaceIpcRequest::RestoreProgress { .. }
        ) {
            self.end_grant(Some(LAST_WRITE_BACK_PATIENCE)).await;
        }
    }

    /// Fail if the local store is being moved and `request` would open it or end the daemon.
    fn check_not_moving(&self, request: &SpaceIpcRequest) -> Result<()> {
        match request {
            SpaceIpcRequest::UseStoreDir { .. }
            | SpaceIpcRequest::AttachGrant { .. }
            | SpaceIpcRequest::Unmount { .. } => self.moves.check_idle(),
            _ => Ok(()),
        }
    }

    /// End a move of the local store, because the daemon ends. Returns whether none is under way
    /// any more.
    pub(crate) async fn end_move(&self) -> bool {
        self.moves.end().await
    }

    /// What comes before every request is answered, or refused.
    async fn prepare_for(&self, request: &SpaceIpcRequest) -> Result<()> {
        self.end_grant_before(request).await;
        self.check_not_moving(request)
    }

    fn ws_lease(&self, workspace: &WorkspaceName) -> SpaceIpcResponse {
        let state = self.leases.lease_state(workspace);
        SpaceIpcResponse::WsLease { state }
    }

    async fn dispatch_ipc(&self, req: SpaceIpcRequest) -> Result<SpaceIpcResponse> {
        self.prepare_for(&req).await?;
        match req {
            SpaceIpcRequest::EnrollInfo { .. } => self.handle_enroll_info().await,
            SpaceIpcRequest::AttachGrant {
                config,
                grant,
                mlkem768_ciphertext_b64,
                sealed_subkeys_b64,
                mountpoint,
                headless,
                copy,
                workspace,
                lease_mode,
                ..
            } => {
                Box::pin(self.handle_attach_grant(AttachRequest {
                    config: *config,
                    grant: *grant,
                    mlkem768_ciphertext_b64,
                    sealed_subkeys_b64,
                    place: Place::asked_for(mountpoint, headless, copy),
                    workspace,
                    lease_mode,
                }))
                .await
            }
            SpaceIpcRequest::Status { .. } => self.handle_status_with_host_files().await,
            SpaceIpcRequest::Checkouts { .. } => self.handle_checkouts().await,
            SpaceIpcRequest::UseStoreDir { dir, .. } => self.handle_use_store_dir(dir).await,
            SpaceIpcRequest::MoveStore { dir, cancel, .. } => self.moves.handle(dir, cancel).await,
            SpaceIpcRequest::WsLease { workspace, .. } => Ok(self.ws_lease(&workspace)),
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
            SpaceIpcRequest::WsFlush { workspace, .. } => self.handle_ws_flush(&workspace).await,
            SpaceIpcRequest::ListArtifacts { after, .. } => self.handle_list_artifacts(after).await,
            SpaceIpcRequest::ListQuarantines { name, after, .. } => {
                Box::pin(self.handle_list_quarantines(name.as_ref(), after.as_ref())).await
            }
            SpaceIpcRequest::RestoreQuarantine {
                id,
                snapshot,
                workspace,
                dry_run,
                ..
            } => {
                let wanted = RestoreRequest::new(id, snapshot, workspace, dry_run);
                Box::pin(self.handle_restore_quarantine(&wanted)).await
            }
            SpaceIpcRequest::RestoreProgress { id, workspace, .. } => {
                self.restores.progress(id, workspace)
            }
            SpaceIpcRequest::DeleteQuarantine {
                id,
                snapshot,
                discard_commits,
                ..
            } => Box::pin(self.handle_delete_quarantine(&id, snapshot, discard_commits)).await,
            SpaceIpcRequest::ExecEnv {
                workspace,
                sign_program,
                host_files,
                ..
            } => (self.handle_exec_env(&workspace, sign_program, host_files)).await,
            SpaceIpcRequest::CleanHostFiles { .. } => self.handle_clean_host_files().await,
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
        // A trial can take seconds, in which a grant can end. The key is replaced then, and the
        // earlier one would be of no use, so it is read afterwards.
        let mount_support = Some(self.mount_support().await);
        Ok(SpaceIpcResponse::EnrollInfo {
            endpoint_id,
            member_public_key: self.member_signer.public_key().clone(),
            mlkem768_encaps_key_b64: self
                .with_encapsulation_key(MlKem768KeyPair::encapsulation_key_b64)?,
            mount_support,
            format: Some(self.format.known()).filter(|known| *known > SPACE_FORMAT_FIRST),
        })
    }

    /// Whether this host can mount. A trial that failed is repeated the next time.
    async fn mount_support(&self) -> MountSupport {
        let mut known = self.mount_support.lock().await;
        if let Some(support) = known.as_ref() {
            return support.clone();
        }
        let (mounts, run_dir) = (&self.options.os_mounts, &self.options.run_dir);
        let support = mounts.mount_support(run_dir, &self.options.space).await;
        match &support {
            MountSupport::Yes | MountSupport::Impossible { .. } => *known = Some(support.clone()),
            MountSupport::Failed { reason } => {
                warn!(%reason, "cannot tell whether this host can mount a Space");
            }
        }
        support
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
            Some(HostBuild {
                revision: DAEMON_REVISION.to_owned(),
                format: self.options.space_format,
            }),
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
        let own = &attached.attestations_by_payload;
        let discard = |payload: &Blake3Digest| {
            own.lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(payload);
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

    /// List the artifacts that come after a key, as many as fit into one answer.
    async fn handle_list_artifacts(&self, after: Option<String>) -> Result<SpaceIpcResponse> {
        let vfs = self.vfs().await.ok_or_else(|| SpaceError::Validation {
            reason: "the Space is not attached here".into(),
        })?;
        // A directory can have many names, and the threads of the daemon have others to serve.
        let runtime = tokio::runtime::Handle::current();
        let listing = tokio::task::spawn_blocking(move || {
            runtime.block_on(vfs.list_artifacts(after.as_deref()))
        });
        let page = listing.await.map_err(std::io::Error::other)??;
        Ok(SpaceIpcResponse::Artifacts {
            artifacts: page.artifacts,
            more: page.more,
        })
    }

    /// Report the Space, also while it is suspended and there are no keys.
    async fn handle_status(&self) -> Result<SpaceIpcResponse> {
        let online_peers = self.mesh.online_peer_count().await;
        let (site, sources, blocked) = self.hydrator.status().await;
        let state = self.state.lock().await;
        let copy = state.space.copy().and_then(|copy| copy.status());
        let (config, mounted, mountpoint, leases) = match &state.space {
            SpaceState::Attached(space) => (
                &space.config,
                space.is_mounted() && copy.is_none(),
                &space.mountpoint,
                &space.leases,
            ),
            SpaceState::Suspended(space) => {
                let is_mounted = space.is_ending() && space.nfs.is_some();
                (&space.config, is_mounted, &space.mountpoint, &space.leases)
            }
            SpaceState::Detached => {
                drop(state);
                return self.retained_status().await;
            }
        };
        let mut durability = match &state.space {
            SpaceState::Attached(space) => {
                Some(space.durability(&self.flushes.flushing(), &self.shared_reports())?)
            }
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
        let (grant, quarantines) = match &state.space {
            SpaceState::Attached(space) => {
                let grant = Box::new(space.grant.clone());
                (Some(grant), Some(space.unrestored_quarantines()?))
            }
            // The grant has ended, or was never here.
            SpaceState::Suspended(_) | SpaceState::Detached => (None, None),
        };
        let refused = state.space.refused_writes();
        let manifest_missing =
            matches!(&state.space, SpaceState::Attached(space) if space.manifest_missing);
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
            grant,
            stuck_mount: self.stuck_mount(),
            lost_writes: self.noted_lost_writes().clone(),
            refused_writes: refused.writes,
            refused_writes_left_out: refused.left_out,
            copy: copy.map(Box::new).or_else(|| self.left_copy_status()),
            store_dir: Some(self.shown_place()),
            quarantines,
            host_files: Vec::new(),
            manifest_missing,
        })
    }

    /// Report the store that an earlier run has left, for which this daemon has no key.
    async fn retained_status(&self) -> Result<SpaceIpcResponse> {
        let space = &self.options.space;
        let record = self.beside(StoreDir::record).await?;
        let copy = self.copy_record()?;
        let space_id = match (&record, &copy) {
            (Some(store), _) => store.space_id,
            (None, Some(copy)) => copy.space_id,
            (None, None) => return Err(not_attached(space)),
        };
        Ok(SpaceIpcResponse::Status {
            space_name: space.clone(),
            space_id,
            mounted: false,
            mountpoint: None,
            leased_workspaces: Vec::new(),
            online_peers: 0,
            store_retained: record.is_some(),
            durability: None,
            hydration: None,
            host_files: Vec::new(),
            grant: None,
            stuck_mount: self.stuck_mount(),
            lost_writes: self.noted_lost_writes().clone(),
            refused_writes: Vec::new(),
            refused_writes_left_out: 0,
            copy: self.left_copy_status(),
            store_dir: Some(self.shown_place()),
            quarantines: None,
            manifest_missing: false,
        })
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

    async fn handle_ws_attach(
        &self,
        workspace: WorkspaceName,
        mode: Option<LeaseMode>,
        takeover: bool,
    ) -> Result<SpaceIpcResponse> {
        let (of_space, copied_to) = {
            let attached = self.lock_attached().await?;
            (attached.lease_mode, attached.copied_to())
        };
        let mode = mode.or(of_space);
        let mut attached = match copied_to {
            Some(path) => self.attach_copied(workspace, mode, takeover, &path).await?,
            None => self.attach_workspace(workspace, mode, takeover).await?,
        };
        self.publish_peer_presence(&mut attached).await;
        drop(attached);
        self.await_restored().await;
        self.flushes.wanted.notify_one();
        Ok(SpaceIpcResponse::Ok)
    }

    /// Store every edit that programs have made in a workspace before this.
    async fn handle_ws_flush(&self, workspace: &WorkspaceName) -> Result<SpaceIpcResponse> {
        let mount = {
            let attached = self.lock_attached().await?;
            attached.active_lease(workspace)?;
            attached.mount()
        };
        self.write_back(mount.as_ref()).await?;
        let flushed = self.flush_for_user(workspace).await?;
        self.report_refused(mount.as_ref(), Asked::Flush(workspace))?;
        Ok(flushed)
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
        let found = mgr.fetch(workspace).await;
        if !matches!(found, Ok(None)) {
            // Its record or its snapshot may be of a newer format.
            attached.source.check_format().await?;
        }
        if found?.is_some() {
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
        let author = space_author(&attached.config, workspace)?;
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
    ///
    /// A certificate with another author than the Space has now is replaced too, but stays in use
    /// while the store cannot be reached.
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
        let is_estimated = matches!(time, SigningTime::Estimated(_));
        let author = space_author(&attached.config, workspace)?;
        if signer.is_some_and(|signer| {
            let is_current = is_estimated || signer.cert.author == author;
            is_current && signer.is_valid(time.unix(), revocations)
        }) {
            return Ok(Some(time));
        }
        if is_estimated {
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

    async fn handle_exec_env(
        &self,
        workspace: &WorkspaceName,
        sign_program: String,
        host_files: bool,
    ) -> Result<SpaceIpcResponse> {
        let now = self.options.clock.now_unix();
        let mut guard = self.state.lock().await;
        let attached = guard.attached_mut(&self.options.space, self.options.clock.now_unix())?;
        let _ = attached.require_live_subkeys(now)?;
        self.ensure_fresh_commit_signer(attached, workspace).await?;

        let credentials = self.content.active_creds_values(now);
        let author = space_author(&attached.config, workspace)?;
        let mut env = author_env(&credentials, &author);
        // Every variable has passed the rule when the packet came.
        env.extend(credentials);
        let space = attached.config.space_name.as_str().to_owned();
        env.insert("KLEYA_SPACE".into(), space);
        env.insert("KLEYA_SPACE_WS".into(), workspace.as_str().to_owned());
        env.extend(git_signing_env(attached, workspace, sign_program)?);
        let copy = attached.live_copy();
        if let Some(copy) = copy.filter(|copy| !copy.has(workspace)) {
            return Err(copy::not_there(copy, workspace));
        }
        let mountpoint = attached.files_at();
        let mountpoint = mountpoint.map(|path| path.display().to_string());
        drop(guard);
        let host_files = if host_files {
            self.host_files_for(workspace).await
        } else {
            None
        };
        Ok(SpaceIpcResponse::ExecEnv {
            env,
            mountpoint,
            host_files,
        })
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
        attached
            .attestations_by_payload
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(payload_blake3, own);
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
        let mountpoint = attached.files_at().ok_or_else(|| SpaceError::Validation {
            reason: "VerifyCommit over IPC requires a mounted Space".into(),
        })?;
        let place = ProgramPlace {
            home: self.options.home_dir.clone(),
            mountpoint: Some(mountpoint.clone()),
        };
        let raw = read_commit_object(&place, &mountpoint.join("repo"), rev).await?;
        let attestations = attached.attestations_by_payload.lock();
        let attestations = attestations.unwrap_or_else(PoisonError::into_inner).clone();
        let records = CombinedCommitRecords {
            local_certs: &attached.certs_by_id,
            local_atts: &attestations,
            unstored: attached.local.store().journal_keys()?,
            store_time: self.store_clock.estimate(),
            s3: S3CommitRecords {
                store: attached.store.as_ref(),
                authority: attached.authority(subkeys),
            },
        };
        let verdict = verify_commit_object(
            &raw,
            &attached.config.space_id,
            &subkeys.root_public_key,
            attached.known.revocations(),
            &records,
        )
        .await?;
        Ok(match verdict {
            CommitVerdict::Verified { cert_id, author } => SpaceIpcResponse::CommitVerified {
                verified: true,
                cert_id,
                author,
            },
            CommitVerdict::NotVerified { reason } => SpaceIpcResponse::CommitNotVerified { reason },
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
            // The message of the parser can quote a value.
            serde_json::from_slice(&plaintext).map_err(|_| SpaceError::Serialization {
                reason: "failed to parse decrypted SessionPacket".into(),
            })?;
        check_variables(packet.values.keys())?;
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

pub(crate) fn error_response(err: &SpaceError) -> SpaceIpcResponse {
    SpaceIpcResponse::Error {
        code: error_code(err),
        reason: err.to_string(),
    }
}

/// Settings with which Git signs the commits in `workspace`, if this host can sign there.
fn git_signing_env(
    attached: &AttachedSpace,
    workspace: &WorkspaceName,
    sign_program: String,
) -> Result<BTreeMap<String, String>> {
    let lease = attached.leases.get(workspace);
    let signer = lease.and_then(|lease| lease.commit_signer.as_ref());
    let Some(signer) = signer.filter(|_| attached.config.commit_signing) else {
        return Ok(BTreeMap::new());
    };
    let public_key = format_openssh_ed25519_pubkey(&signer.cert.commit_public_key)?;
    let mut settings = vec![
        ("gpg.format", "ssh".to_owned()),
        ("commit.gpgsign", "true".to_owned()),
        ("user.signingkey", format!("key::{public_key}")),
        ("gpg.ssh.program", sign_program),
    ];
    if let Some(mountpoint) = attached.files_at().or_else(|| attached.mountpoint.clone()) {
        let signers = mountpoint.join("repo/.git/kleya-space/allowed_signers");
        settings.push(("gpg.ssh.allowedSignersFile", signers.display().to_string()));
    }
    let count = ("GIT_CONFIG_COUNT".to_owned(), settings.len().to_string());
    let numbered = settings
        .into_iter()
        .enumerate()
        .flat_map(|(at, (key, value))| {
            [
                (format!("GIT_CONFIG_KEY_{at}"), key.to_owned()),
                (format!("GIT_CONFIG_VALUE_{at}"), value),
            ]
        });
    Ok(numbered.chain([count]).collect())
}

/// Refuse a packet with a variable that is not that of a secret. Leaving it out would hide that a
/// program does not get what was sent for it.
fn check_variables<'a>(mut variables: impl Iterator<Item = &'a String>) -> Result<()> {
    if variables.all(|variable| is_credential_variable(variable)) {
        return Ok(());
    }
    // Not repeated, because it can be the secret itself.
    Err(SpaceError::Validation {
        reason: "the packet has a variable that a secret may not have; nothing was installed"
            .into(),
    })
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
    fn a_packet_with_one_bad_variable_is_refused_as_a_whole() {
        let check = |variables: &[&str]| {
            let variables: Vec<String> = variables.iter().map(|&it| it.to_owned()).collect();
            check_variables(variables.iter())
        };
        let presets = [
            "GIT_AUTHOR_NAME",
            "GIT_AUTHOR_EMAIL",
            "GIT_COMMITTER_NAME",
            "GIT_COMMITTER_EMAIL",
            "AWS_ACCESS_KEY_ID",
            "AZURE_CLIENT_ID",
            "AZURE_TENANT_ID",
        ];
        check(&presets).unwrap();
        check(&["GH_TOKEN", "AWS_SESSION_TOKEN", "DATABASE_URL"]).unwrap();
        for bad in [
            "",
            "A",
            "lower_case",
            "1LEADING_DIGIT",
            "BAD-DASH",
            "PATH",
            "HOME",
            "NODE_OPTIONS",
            "ANTHROPIC_BASE_URL",
            "SENTRY_DSN",
            "MY_DATABASE_URL",
            "DATABASE_URL_2",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "GIT_SSH_COMMAND",
            "GIT_CONFIG_COUNT",
            "KLEYA_SPACE",
            "JJ_USER",
            "SSH_AUTH_SOCK",
            "marker-value-0815",
        ] {
            let refusal = check(&["GH_TOKEN", bad]).unwrap_err().to_string();
            assert!(bad.len() < 4 || !refusal.contains(bad), "{refusal}");
        }
    }
}
