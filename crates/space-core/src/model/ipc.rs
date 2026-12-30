//! Local `0600` Unix-socket IPC request/response frames for `kleya-spaced`.

use crate::{
    artifacts::{validate_artifact_key, ArtifactEntry},
    error::{Result, SpaceError},
    limits::{
        IPC_VERSION_V1, ML_KEM_768_CT_B64_LEN, ML_KEM_768_EK_B64_LEN, MOUNTPOINT_BYTES_MAX,
        SIGN_PROGRAM_BYTES_MAX, SPACE_FORMAT_FIRST,
    },
    model::{
        checkouts::{RepositoryContent, WorkspaceCheckout},
        copy_status::LocalCopyStatus,
        durability::{DurabilityStatus, WorkspaceLeaseState},
        host_files::{validate_host_path, HostFilesPlace, HostFilesStatus},
        hydration::HydrationStatus,
        identifiers::{
            AuthorIdentity, Blake3Digest, CommitVcs, IrohEndpointId, KeyId, LeaseMode, SpaceId,
            SpaceName, VcsMode, WorkspaceName,
        },
        mount_support::MountSupport,
        quarantine::{
            QuarantineId, QuarantineInfo, QuarantineName, RefusedQuarantine, RestoreReport,
            UnrestoredQuarantines,
        },
        records::{HybridSigningPublicKey, SealedCredentials, SpaceConfig, SpaceGrant},
        refused_writes::{RefusedWrite, RefusedWrites},
    },
};
use kleya_core::limits::STORE_PATH_BYTES_MAX;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Structured error category returned in [`SpaceIpcResponse::Error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SpaceIpcErrorCode {
    /// Invalid request, arguments, or unsupported IPC version.
    Invalid,
    /// Workspace lease is fenced (`75`).
    Fenced,
    /// Missing or expired grant/authorization.
    Unauthorized,
    /// Space, workspace, or commit artifact not found.
    NotFound,
    /// Storage, NFS, or internal I/O failure.
    Io,
}

/// Control request sent from `kleya space ...` (or forwarded via `kleyad`'s
/// `CoreFrame::CapabilityControl`) to `kleya-spaced` over `caps/spaces/<space>.sock`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum SpaceIpcRequest {
    /// Request the daemon's `(endpoint_id, member_public_key, mlkem768_encaps_key_b64)`.
    EnrollInfo {
        /// Protocol version (`1`).
        ipc_version: u32,
    },
    /// Deliver `SpaceConfig`, root-signed `SpaceGrant`, and `ML-KEM-768`-encapsulated subkeys.
    AttachGrant {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// Public Space configuration.
        config: Box<SpaceConfig>,
        /// Root-signed member capability grant.
        grant: Box<SpaceGrant>,
        /// Base64 of the 1,088-byte `ML-KEM-768` ciphertext (1,452 chars).
        mlkem768_ciphertext_b64: String,
        /// Base64 of the AEAD-sealed subkey + optional scoped S3 credential bundle.
        sealed_subkeys_b64: String,
        /// Where to mount the Space. Without it, where it was mounted before on this host, or else
        /// `~/space/<name>` of the user who runs the daemon.
        #[serde(default)]
        mountpoint: Option<String>,
        /// Attach without a mount.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        headless: bool,
        /// Keep the Space as a local copy, for which `mountpoint` is the path. It needs
        /// `workspace`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        copy: bool,
        /// Optional workspace handle to attach immediately.
        #[serde(default)]
        workspace: Option<WorkspaceName>,
        /// Optional lease mode override.
        #[serde(default)]
        lease_mode: Option<LeaseMode>,
    },
    /// Query current mount, lease, and peer connectivity status.
    Status {
        /// Protocol version (`1`).
        ipc_version: u32,
    },
    /// Compare the setting for the local store with the record of where it is, and use the place
    /// that it names if no store has to be moved for that. Answered with `store-place`.
    UseStoreDir {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// `store_dir` of the configuration for this Space. `None` means the default place.
        dir: Option<String>,
    },
    /// Begin, follow or cancel a move of the local store to the place that the setting names.
    /// Answered within `STORE_MOVE_ANSWER_SECONDS` with `store-move`, and repeated until that says
    /// `done` or `cancelled`.
    MoveStore {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// `store_dir` of the configuration for this Space. `None` means the default place.
        dir: Option<String>,
        /// Whether to stop, if the new place does not count yet.
        #[serde(default)]
        cancel: bool,
    },
    /// Flush dirty snapshots, release leases (unless `offline`), and stop the daemon. Answered
    /// with `unmounted`.
    Unmount {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// Go on although the mountpoint is busy or a flush fails.
        force: bool,
        /// Store and release nothing.
        offline: bool,
        /// Delete the local store, also if something in it is stored nowhere else.
        discard: bool,
    },
    /// Attach or take over a workspace lease.
    WsAttach {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// Target workspace handle.
        workspace: WorkspaceName,
        /// Offline lease continuation mode. Without it, that with which the Space was last
        /// mounted or attached on this host.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<LeaseMode>,
        /// Explicit operator takeover flag (default `false`).
        #[serde(default)]
        takeover: bool,
    },
    /// Ask whether programs may go on in a workspace. It is answered at once, also during a flush.
    WsLease {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// Target workspace handle.
        workspace: WorkspaceName,
    },
    /// Ask in which held workspaces work cannot begin yet, or goes where no other host sees it.
    /// Answered with `checkouts`.
    Checkouts {
        /// Protocol version (`1`).
        ipc_version: u32,
    },
    /// Gracefully flush and release a leased workspace.
    WsRelease {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// Target workspace handle.
        workspace: WorkspaceName,
    },
    /// Store every edit that was made in a leased workspace before this request.
    WsFlush {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// Target workspace handle.
        workspace: WorkspaceName,
    },
    /// List files in `artifacts/`, some at a time.
    ListArtifacts {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// Key of the last file that the client knows. Without it, the listing begins.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
    },
    /// List the quarantines of the Space, some at a time.
    ListQuarantines {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// Only those with this name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<QuarantineName>,
        /// The last one that the client knows. Without it, the listing begins.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<QuarantineId>,
    },
    /// Bring the edits of a quarantine back to a workspace that this host holds. Answered with
    /// `quarantine-restored`.
    RestoreQuarantine {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// Which one.
        id: QuarantineId,
        /// The snapshot that its record names, as it was listed.
        snapshot: Blake3Digest,
        /// The workspace that gets the files.
        workspace: WorkspaceName,
        /// Only say what would be done.
        #[serde(default)]
        dry_run: bool,
    },
    /// Ask how far a restore is that another request waits for. It is answered at once, with
    /// `restore-progress`, or `not-found` if there is none.
    RestoreProgress {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// The quarantine that is being restored.
        id: QuarantineId,
        /// The workspace that gets the files.
        workspace: WorkspaceName,
    },
    /// Delete one quarantine from the bucket and from this host.
    DeleteQuarantine {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// Which one.
        id: QuarantineId,
        /// The snapshot that its record names, as the user was told. `None` if there was no
        /// record.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        snapshot: Option<Blake3Digest>,
        /// Delete it also if it has commits, branches or artifacts that the host has nowhere else.
        /// Without this, that is refused.
        #[serde(default)]
        discard_commits: bool,
    },
    /// Request scoped environment variables for `kleya space exec`.
    ExecEnv {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// Target workspace handle.
        workspace: WorkspaceName,
        /// Absolute path of the `kleya` that asks, which Git calls to sign and to verify.
        sign_program: String,
        /// Whether to create the directory for host files, and to answer with it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        host_files: bool,
    },
    /// Delete the host files of every workspace of the Space on this host. Answered with `ok`, or
    /// with `error` and code `io` if something is left.
    CleanHostFiles {
        /// Protocol version (`1`).
        ipc_version: u32,
    },
    /// Sign a Git or Jujutsu commit payload using the memory-only workspace subkey.
    SignCommit {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// Target workspace handle.
        workspace: WorkspaceName,
        /// VCS producing the commit buffer.
        vcs: CommitVcs,
        /// Base64-encoded unsigned commit payload `P`.
        payload_b64: String,
    },
    /// Verify a commit's `CommitSigningCert` + `CommitAttestation` + `SSHSIG` chain.
    VerifyCommit {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// Revision specifier (`rev`).
        rev: String,
    },
    /// Install a root-signed `SealedCredentials` packet in daemon memory (and optionally S3).
    InstallCreds {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// Root-signed sealed credential packet.
        sealed: SealedCredentials,
        /// Persist `grants/current.sealed` to S3 when `true`.
        persist_s3: bool,
    },
    /// Zeroize cached credentials and broadcast revocation.
    RevokeCreds {
        /// Protocol version (`1`).
        ipc_version: u32,
    },
    /// Read the access record now. Answered with `ok` once the record `key_id`, or one that
    /// replaces it, is followed and its keys are held, or the Space is suspended.
    RefreshAccess {
        /// Protocol version (`1`).
        ipc_version: u32,
        /// Generation of the record that was just stored.
        key_id: KeyId,
    },
}

impl SpaceIpcRequest {
    /// Return the IPC protocol version carried by this request.
    #[must_use]
    pub const fn ipc_version(&self) -> u32 {
        match self {
            Self::EnrollInfo { ipc_version }
            | Self::AttachGrant { ipc_version, .. }
            | Self::Status { ipc_version }
            | Self::UseStoreDir { ipc_version, .. }
            | Self::MoveStore { ipc_version, .. }
            | Self::Unmount { ipc_version, .. }
            | Self::WsAttach { ipc_version, .. }
            | Self::WsLease { ipc_version, .. }
            | Self::Checkouts { ipc_version }
            | Self::WsRelease { ipc_version, .. }
            | Self::WsFlush { ipc_version, .. }
            | Self::ListArtifacts { ipc_version, .. }
            | Self::ListQuarantines { ipc_version, .. }
            | Self::RestoreQuarantine { ipc_version, .. }
            | Self::RestoreProgress { ipc_version, .. }
            | Self::DeleteQuarantine { ipc_version, .. }
            | Self::ExecEnv { ipc_version, .. }
            | Self::CleanHostFiles { ipc_version }
            | Self::SignCommit { ipc_version, .. }
            | Self::VerifyCommit { ipc_version, .. }
            | Self::InstallCreds { ipc_version, .. }
            | Self::RevokeCreds { ipc_version }
            | Self::RefreshAccess { ipc_version, .. } => *ipc_version,
        }
    }

    /// Validate protocol version and structural field bounds.
    pub fn validate(&self) -> Result<()> {
        if self.ipc_version() != IPC_VERSION_V1 {
            return Err(SpaceError::Validation {
                reason: format!("unsupported ipc_version {}", self.ipc_version()),
            });
        }
        match self {
            Self::AttachGrant {
                config,
                mlkem768_ciphertext_b64,
                sealed_subkeys_b64,
                mountpoint,
                headless,
                copy,
                workspace,
                ..
            } => {
                config.validate()?;
                if *copy && (*headless || workspace.is_none()) {
                    return Err(SpaceError::Validation {
                        reason: "a local copy needs a workspace, and a place for its files".into(),
                    });
                }
                if mlkem768_ciphertext_b64.len() != ML_KEM_768_CT_B64_LEN {
                    return Err(SpaceError::Validation {
                        reason: format!(
                            "mlkem768_ciphertext_b64 must be {ML_KEM_768_CT_B64_LEN} chars"
                        ),
                    });
                }
                if sealed_subkeys_b64.is_empty() {
                    return Err(SpaceError::Validation {
                        reason: "sealed_subkeys_b64 must not be empty".into(),
                    });
                }
                if mountpoint.as_deref().is_some_and(str::is_empty) {
                    return Err(SpaceError::Validation {
                        reason: "mountpoint must not be empty when set".into(),
                    });
                }
                if *headless && mountpoint.is_some() {
                    return Err(SpaceError::Validation {
                        reason: "a Space that is not to be mounted has no mountpoint".into(),
                    });
                }
            }
            Self::ListArtifacts {
                after: Some(after), ..
            } => validate_artifact_key(after)?,
            Self::SignCommit { payload_b64, .. } if payload_b64.is_empty() => {
                return Err(SpaceError::Validation {
                    reason: "payload_b64 must not be empty".into(),
                });
            }
            Self::UseStoreDir { dir: Some(dir), .. } | Self::MoveStore { dir: Some(dir), .. } => {
                validate_store_dir(dir)?;
            }
            Self::ExecEnv { sign_program, .. } => {
                validate_path("sign_program", sign_program, SIGN_PROGRAM_BYTES_MAX)?;
            }
            Self::VerifyCommit { rev, .. } if rev.is_empty() => {
                return Err(SpaceError::Validation {
                    reason: "rev must not be empty".into(),
                });
            }
            _ => {}
        }
        Ok(())
    }
}

/// Check the `store_dir` that a request names.
pub fn validate_store_dir(dir: &str) -> Result<()> {
    let is_plain = dir.starts_with('/') && !dir.chars().any(|c| c.is_ascii_control());
    if !is_plain || dir.len() > STORE_PATH_BYTES_MAX {
        return Err(SpaceError::Validation {
            reason: format!(
                "store_dir must be an absolute path of at most {STORE_PATH_BYTES_MAX} bytes \
                 without control characters"
            ),
        });
    }
    Ok(())
}

/// The volume on which a place for a local store lies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoreVolume {
    /// Where it is mounted.
    pub mountpoint: String,
    /// Type of its file system, for example `apfs`.
    pub file_system: String,
    /// Free bytes that the owner of the store may use.
    pub available_bytes: u64,
    /// Whether every user of the host counts as the owner of every file on it.
    pub ignores_owners: bool,
}

/// Whether the setting and the record agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StorePlaceState {
    /// They do, and the place can be used.
    Ready,
    /// A store has to be moved first. Nothing was changed.
    Differs,
}

/// How far a move of the local store is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StoreMoveState {
    /// Both places are looked at. Nothing is new yet.
    Checking,
    /// Files are copied. The old store counts.
    Copying,
    /// The copy is read back from the disk. The old store counts.
    Comparing,
    /// What does not count any more is deleted: the old store, or a copy that was given up.
    Deleting,
    /// The store is at the place that the setting names.
    Done,
    /// The old store counts, and nothing is left of the copy.
    Cancelled,
}

/// How far a restore of a quarantine is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RestoreState {
    /// The workspace is stored, and it is found out which files are needed.
    Reading,
    /// The content of the files is brought to where the workspace has its own.
    Copying,
    /// The files have their names, and are stored in the bucket.
    Storing,
}

/// Refuse an answer that says it has done more than there is to do.
fn check_progress(what: &str, done_bytes: u64, total_bytes: u64) -> Result<()> {
    if done_bytes <= total_bytes {
        return Ok(());
    }
    Err(SpaceError::Validation {
        reason: format!("a {what} cannot have done more than there is to do"),
    })
}

fn validate_path(field: &str, path: &str, bytes_max: usize) -> Result<()> {
    if !path.starts_with('/') || path.len() > bytes_max {
        return Err(SpaceError::Validation {
            reason: format!("{field} must be an absolute path of at most {bytes_max} bytes"),
        });
    }
    Ok(())
}

/// What a daemon answers to a request that would use a Space while it is being unmounted, or has
/// been. The next daemon can answer it, or this one if the unmount fails. Earlier versions say the
/// same.
pub const DAEMON_STOPPING_REASON: &str = "kleya-spaced is stopping; repeat the command";

/// Local `0600` Unix-socket control response returned by `kleya-spaced`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum SpaceIpcResponse {
    /// Command succeeded with no extra payload.
    Ok,
    /// Ephemeral daemon identity and `ML-KEM-768` encapsulation key for enrollment.
    EnrollInfo {
        /// Host `iroh` endpoint ID reported by `kleyad`.
        endpoint_id: IrohEndpointId,
        /// Ephemeral daemon-scoped hybrid public key.
        member_public_key: HybridSigningPublicKey,
        /// Base64 of the 1,184-byte `ML-KEM-768` encapsulation key (1,580 chars).
        mlkem768_encaps_key_b64: String,
        /// Whether the host can mount a Space. An earlier daemon does not say it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mount_support: Option<MountSupport>,
        /// Newest format of shared data that the daemon knows. One from before format 2 does not
        /// say it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        format: Option<u32>,
    },
    /// Current mounted Space status summary.
    Status {
        /// Space handle.
        space_name: SpaceName,
        /// Cryptographic Space identity.
        space_id: SpaceId,
        /// Whether the loopback `NFSv3` mount is active.
        mounted: bool,
        /// Active mountpoint path if mounted.
        #[serde(default)]
        mountpoint: Option<String>,
        /// Workspaces currently leased by this daemon.
        leased_workspaces: Vec<WorkspaceName>,
        /// Number of online authenticated peers.
        online_peers: u64,
        /// Whether the Space is not attached while its local store is kept.
        store_retained: bool,
        /// What exists on this host only. Absent if the daemon has had no key for the store.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        durability: Option<DurabilityStatus>,
        /// Where chunks come from, and the local cache. Absent only if the daemon has had no
        /// grant since it started.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hydration: Option<Box<HydrationStatus>>,
        /// The grant that the Space is attached under. Absent if it has ended.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        grant: Option<Box<SpaceGrant>>,
        /// What a mount that was removed by force can still make wait, and how to end that.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stuck_mount: Option<String>,
        /// What programs have written before the end of a grant, and could not be stored.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lost_writes: Option<String>,
        /// Files that may lack something that a program has written to them, the latest first.
        /// Absent if there are none, because an older `kleya` does not know it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refused_writes: Vec<RefusedWrite>,
        /// Number of such files that are not listed.
        #[serde(default, skip_serializing_if = "is_zero")]
        refused_writes_left_out: u64,
        /// The local copy, if this host has the Space as one or has files of one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        copy: Option<Box<LocalCopyStatus>>,
        /// The place of the local store. A daemon of an earlier version does not send it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        store_dir: Option<String>,
        /// Quarantines of this host that are not restored. Absent while the Space is not attached,
        /// and from a daemon of an earlier version.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        quarantines: Option<UnrestoredQuarantines>,
        /// What each workspace has outside the mount.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        host_files: Vec<HostFilesStatus>,
        /// Whether the Space was attached without `manifest.sealed`, and so has the default
        /// settings. Absent if not, because an older `kleya` does not know it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        manifest_missing: bool,
    },
    /// Answer to [`SpaceIpcRequest::UseStoreDir`]. Places are paths of `<dir>/<space>`.
    StorePlace {
        /// Whether the setting and the record agree.
        state: StorePlaceState,
        /// The place that counts now.
        store_dir: String,
        /// The place that the setting names.
        configured_store_dir: String,
        /// Whether there is a store. If not, the next attach makes one.
        has_store: bool,
        /// Whether this host had a record or a store before the request.
        was_recorded: bool,
        /// Whether this request took over what an earlier version has left.
        taken_over: bool,
        /// The volume of `store_dir`. Absent if the state is `differs`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        volume: Option<StoreVolume>,
    },
    /// Answer to [`SpaceIpcRequest::MoveStore`].
    StoreMove {
        /// How far the move is.
        state: StoreMoveState,
        /// The place that counts now.
        store_dir: String,
        /// Bytes that were copied, or compared in that state.
        done_bytes: u64,
        /// Size of the files to copy. `0` if there is nothing to copy.
        total_bytes: u64,
        /// The volume of the new place. Absent until it is checked.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        volume: Option<StoreVolume>,
        /// Path of an old store that could not be deleted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        leftover: Option<String>,
    },
    /// The Space is unmounted, and the daemon ends.
    Unmounted {
        /// Whether the local store is kept.
        store_retained: bool,
        /// What exists on this host only. Absent if the daemon has had no key for the store.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        durability: Option<DurabilityStatus>,
        /// What a mount that was removed by force can still make wait, and how to end that.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stuck_mount: Option<String>,
        /// What programs have written before the end of a grant, and could not be stored.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lost_writes: Option<String>,
        /// Files that may lack something that a program has written to them, the latest first.
        /// Absent if there are none, because an older `kleya` does not know it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        refused_writes: Vec<RefusedWrite>,
        /// Number of such files that are not listed.
        #[serde(default, skip_serializing_if = "is_zero")]
        refused_writes_left_out: u64,
        /// Directory of the Space in which host files are left that could not be deleted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_files_left: Option<String>,
    },
    /// Answer to [`SpaceIpcRequest::WsLease`].
    WsLease {
        /// State of the workspace on this host.
        state: WorkspaceLeaseState,
    },
    /// Answer to [`SpaceIpcRequest::Checkouts`].
    Checkouts {
        /// Where the Space is mounted.
        mountpoint: String,
        /// What the Space was made for.
        vcs: VcsMode,
        /// What its Git repository has on this host.
        repository: RepositoryContent,
        /// The branch that its `HEAD` names, if that exists.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        /// Held workspaces that are in one of these states.
        workspaces: Vec<WorkspaceCheckout>,
    },
    /// Answer to [`SpaceIpcRequest::ListArtifacts`].
    Artifacts {
        /// The next files, whether or not they are published.
        artifacts: Vec<ArtifactEntry>,
        /// Whether there are files after the last one.
        more: bool,
    },
    /// Answer to [`SpaceIpcRequest::ListQuarantines`].
    Quarantines {
        /// The next ones.
        quarantines: Vec<QuarantineInfo>,
        /// Whether there are more after the last one.
        more: bool,
        /// Records that this host does not accept, as many as there is room for. With the last
        /// ones only.
        refused: Vec<RefusedQuarantine>,
        /// How many there are.
        refused_count: u64,
    },
    /// Answer to [`SpaceIpcRequest::RestoreQuarantine`].
    QuarantineRestored {
        /// What was done, or would be.
        report: Box<RestoreReport>,
    },
    /// Answer to [`SpaceIpcRequest::RestoreProgress`].
    RestoreProgress {
        /// How far the restore is.
        state: RestoreState,
        /// Bytes of the files that are copied.
        done_bytes: u64,
        /// Size of the files that the workspace needs, as far as that is known.
        total_bytes: u64,
    },
    /// Result of signing a VCS commit buffer.
    CommitSigned {
        /// OpenSSH `SSHSIG` PEM armor (`-----BEGIN SSH SIGNATURE-----...`).
        sshsig_pem: String,
        /// Certificate ID used for signing.
        cert_id: Blake3Digest,
        /// `BLAKE3` digest of the unsigned commit payload `P`.
        payload_blake3: Blake3Digest,
    },
    /// Result of verifying a signed commit chain.
    CommitVerified {
        /// Whether all three verification checks passed.
        verified: bool,
        /// Verified certificate ID.
        cert_id: Blake3Digest,
        /// Attested author identity.
        author: AuthorIdentity,
    },
    /// The commit is there, and is not signed for this Space, or its signature does not count.
    CommitNotVerified {
        /// Which of the checks it fails, for people.
        reason: String,
    },
    /// Scoped environment variables injected into `kleya space exec`.
    ExecEnv {
        /// Key-value environment map.
        env: BTreeMap<String, String>,
        /// Absolute path of the mount, unless the Space is not mounted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mountpoint: Option<String>,
        /// The directory for host files. Absent if it was not asked for, or if this host does not
        /// have the workspace mounted and writable.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_files: Option<HostFilesPlace>,
    },
    /// Structured error response.
    Error {
        /// Machine-readable error category.
        code: SpaceIpcErrorCode,
        /// Non-secret human-readable reason.
        reason: String,
    },
}

/// How `serde` asks whether a count is left out.
#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero(count: &u64) -> bool {
    *count == 0
}

impl SpaceIpcResponse {
    /// Whether the daemon has refused because of an unmount, with [`DAEMON_STOPPING_REASON`].
    #[must_use]
    pub fn is_stopping(&self) -> bool {
        matches!(self, Self::Error { reason, .. } if reason.ends_with(DAEMON_STOPPING_REASON))
    }

    /// Validate structural invariants on outgoing/incoming IPC responses.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::EnrollInfo {
                mlkem768_encaps_key_b64,
                member_public_key,
                mount_support,
                format,
                ..
            } => {
                let _ = member_public_key.decode_raw()?;
                if format.is_some_and(|format| format <= SPACE_FORMAT_FIRST) {
                    return Err(SpaceError::Validation {
                        reason: format!(
                            "a daemon that names a format has one above {SPACE_FORMAT_FIRST}"
                        ),
                    });
                }
                if let Some(support) = mount_support {
                    support.validate()?;
                }
                if mlkem768_encaps_key_b64.len() != ML_KEM_768_EK_B64_LEN {
                    return Err(SpaceError::Validation {
                        reason: format!(
                            "mlkem768_encaps_key_b64 must be {ML_KEM_768_EK_B64_LEN} chars"
                        ),
                    });
                }
            }
            Self::ExecEnv {
                mountpoint,
                host_files,
                ..
            } => {
                if let Some(mountpoint) = mountpoint {
                    validate_path("mountpoint", mountpoint, MOUNTPOINT_BYTES_MAX)?;
                }
                let host_files = host_files.as_ref();
                host_files.map_or(Ok(()), HostFilesPlace::validate)?;
            }
            // Who asks for the next files names the last one, and would go on for ever.
            Self::Artifacts { artifacts, more } if *more && artifacts.is_empty() => {
                return Err(SpaceError::Validation {
                    reason: "a listing that goes on must name a file".into(),
                });
            }
            Self::Artifacts { artifacts, .. } => {
                for entry in artifacts {
                    validate_artifact_key(&entry.key)?;
                }
            }
            Self::Quarantines {
                quarantines, more, ..
            } if *more && quarantines.is_empty() => {
                return Err(SpaceError::Validation {
                    reason: "a listing that goes on must name a quarantine".into(),
                });
            }
            Self::QuarantineRestored { report } => report.validate()?,
            Self::RestoreProgress {
                done_bytes,
                total_bytes,
                ..
            } => check_progress("restore", *done_bytes, *total_bytes)?,
            Self::CommitSigned { sshsig_pem, .. } if sshsig_pem.is_empty() => {
                return Err(SpaceError::Validation {
                    reason: "sshsig_pem must not be empty".into(),
                });
            }
            Self::CommitVerified { author, .. } => author.validate()?,
            Self::Status { .. } | Self::Unmounted { .. } => self.validate_state()?,
            Self::StorePlace {
                store_dir,
                configured_store_dir,
                ..
            } if store_dir.is_empty() || configured_store_dir.is_empty() => {
                return Err(SpaceError::Validation {
                    reason: "a place of a local store must not be empty".into(),
                });
            }
            Self::StoreMove { store_dir, .. } if store_dir.is_empty() => {
                return Err(SpaceError::Validation {
                    reason: "a place of a local store must not be empty".into(),
                });
            }
            Self::StoreMove {
                done_bytes,
                total_bytes,
                ..
            } => check_progress("move", *done_bytes, *total_bytes)?,
            Self::Error { reason, .. } | Self::CommitNotVerified { reason }
                if reason.is_empty() =>
            {
                return Err(SpaceError::Validation {
                    reason: "error reason must not be empty".into(),
                });
            }
            _ => {}
        }
        Ok(())
    }

    /// The same for an answer that says what this host has.
    fn validate_state(&self) -> Result<()> {
        let (Self::Status {
            durability,
            refused_writes,
            ..
        }
        | Self::Unmounted {
            durability,
            refused_writes,
            ..
        }) = self
        else {
            return Ok(());
        };
        RefusedWrites::validate(refused_writes)?;
        let durability = durability.as_ref();
        durability.map_or(Ok(()), DurabilityStatus::validate)?;
        match self {
            Self::Status {
                quarantines,
                host_files,
                copy,
                ..
            } => {
                host_files.iter().try_for_each(HostFilesStatus::validate)?;
                copy.as_ref().map_or(Ok(()), |copy| copy.validate())?;
                let quarantines = quarantines.as_ref();
                quarantines.map_or(Ok(()), UnrestoredQuarantines::validate)
            }
            Self::Unmounted {
                host_files_left: Some(left),
                ..
            } => validate_host_path(left),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_store_dir_is_an_absolute_path_of_bounded_length() {
        let request = |dir: Option<String>| SpaceIpcRequest::UseStoreDir {
            ipc_version: IPC_VERSION_V1,
            dir,
        };
        assert!(request(None).validate().is_ok());
        for (bytes, accepted) in [
            (STORE_PATH_BYTES_MAX - 1, true),
            (STORE_PATH_BYTES_MAX, true),
            (STORE_PATH_BYTES_MAX + 1, false),
        ] {
            let path = format!("/{}", "k".repeat(bytes - 1));
            assert_eq!(request(Some(path)).validate().is_ok(), accepted, "{bytes}");
        }
        for refused in ["", "stores", "~/stores", "/a\nb", "/a\0"] {
            assert!(
                request(Some(refused.into())).validate().is_err(),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn a_restore_has_not_copied_more_than_there_is() {
        for (done_bytes, is_valid) in [(0, true), (9, true), (10, true), (11, false)] {
            let answer = SpaceIpcResponse::RestoreProgress {
                state: RestoreState::Copying,
                done_bytes,
                total_bytes: 10,
            };
            assert_eq!(answer.validate().is_ok(), is_valid, "{done_bytes}");
        }
        let request = r#"{"kind":"restore-progress","ipc_version":2,"workspace":"main",
            "id":{"name":"main@epoch-3","host":"HOST"}}"#;
        let request = request.replace("HOST", &"01".repeat(32));
        let of_another_version: SpaceIpcRequest = serde_json::from_str(&request).unwrap();
        assert!(of_another_version.validate().is_err());
    }

    #[test]
    fn a_move_names_a_place_and_is_never_ahead_of_itself() {
        let request = |dir: &str| SpaceIpcRequest::MoveStore {
            ipc_version: IPC_VERSION_V1,
            dir: Some(dir.into()),
            cancel: false,
        };
        assert!(request("/stores").validate().is_ok());
        assert!(request("stores").validate().is_err());
        let sent = r#"{"ipc_version":1,"kind":"move-store","dir":null}"#;
        let read: SpaceIpcRequest = serde_json::from_str(sent).unwrap();
        assert!(matches!(
            read,
            SpaceIpcRequest::MoveStore { cancel: false, .. }
        ));

        let answer = |store_dir: &str, done_bytes| SpaceIpcResponse::StoreMove {
            state: StoreMoveState::Copying,
            store_dir: store_dir.into(),
            done_bytes,
            total_bytes: 8,
            volume: None,
            leftover: None,
        };
        for (done_bytes, is_valid) in [(7, true), (8, true), (9, false)] {
            assert_eq!(answer("/a", done_bytes).validate().is_ok(), is_valid);
        }
        assert!(answer("", 0).validate().is_err());
        let sent = serde_json::to_value(answer("/a", 1)).unwrap();
        assert_eq!(
            (&sent["kind"], &sent["state"]),
            (&"store-move".into(), &"copying".into())
        );
    }

    #[test]
    fn a_mountpoint_in_an_answer_is_an_absolute_path_within_its_limit() {
        let answer = |mountpoint: Option<String>| SpaceIpcResponse::ExecEnv {
            env: BTreeMap::new(),
            mountpoint,
            host_files: None,
        };
        for (bytes, accepted) in [
            (MOUNTPOINT_BYTES_MAX - 1, true),
            (MOUNTPOINT_BYTES_MAX, true),
            (MOUNTPOINT_BYTES_MAX + 1, false),
        ] {
            let path = format!("/{}", "m".repeat(bytes - 1));
            assert_eq!(answer(Some(path)).validate().is_ok(), accepted, "{bytes}");
        }
        for refused in ["", "space", "~/space"] {
            assert!(answer(Some(refused.into())).validate().is_err());
        }
        answer(None).validate().unwrap();
        let text = serde_json::to_string(&answer(None)).unwrap();
        assert_eq!(text, r#"{"kind":"exec-env","env":{}}"#);
    }

    #[test]
    fn a_signing_program_is_an_absolute_path_of_bounded_length() {
        let request = |sign_program: String| SpaceIpcRequest::ExecEnv {
            ipc_version: IPC_VERSION_V1,
            workspace: WorkspaceName::new("main").unwrap(),
            sign_program,
            host_files: false,
        };
        for (bytes, accepted) in [
            (SIGN_PROGRAM_BYTES_MAX - 1, true),
            (SIGN_PROGRAM_BYTES_MAX, true),
            (SIGN_PROGRAM_BYTES_MAX + 1, false),
        ] {
            let path = format!("/{}", "k".repeat(bytes - 1));
            assert_eq!(request(path).validate().is_ok(), accepted, "{bytes}");
        }
        for refused in ["", "kleya", "./kleya", " /kleya"] {
            assert!(request(refused.into()).validate().is_err(), "{refused:?}");
        }
    }
}
