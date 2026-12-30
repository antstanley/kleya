//! One-shot unmounted `kleya-spaced worker` stdio protocol.
//!
//! `kleya space init`, `gc`, `recover`, `members`, `revoke`, `rotate-keys`, unmounted
//! `kleya space verify-commit`, and every command that signs a grant spawn
//! `kleya-spaced worker`, write exactly one [`WorkerRequest`] JSON document to its stdin,
//! and read exactly one [`WorkerResponse`] JSON document from its stdout, so the `kleya`
//! CLI never links `aws-sdk-s3` or `redb`.

use crate::{
    access::AccessReading,
    crypto::AttachSubkeys,
    error::{Result, SpaceError},
    limits::{ACCESS_BRANCHES_MAX, ACCESS_UNLISTED_MAX, ED25519_SEED_BYTES, ML_DSA_65_SEED_BYTES},
    model::{
        access::{BranchKey, SpaceAccess, UndeliveredMember},
        access_search::{AccessFound, RemovedMember},
        format::SpaceFormat,
        identifiers::{AuthorIdentity, Blake3Digest, IrohEndpointId, WorkspaceName},
        init_state::{InitState, LayoutName},
        ipc::SpaceIpcErrorCode,
        lease_mark::LeaseMark,
        records::{validate_store_copies, SpaceConfig, SpaceGrant, SpaceManifest, StoreCopyWindow},
        root_mark::RootMarks,
        root_repair::RootPlan,
    },
};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Maximum encoded [`WorkerRequest`] size accepted on stdin (1 MiB).
pub const WORKER_REQUEST_BYTES_MAX: usize = 1024 * 1024;

/// Maximum revision specifier length accepted by worker `verify-commit` (bytes).
pub const WORKER_REV_BYTES_MAX: usize = 256;

/// Short-lived writer authority with which worker `gc` and `recover` hold
/// `refs/git_lock.sealed`, and with which `recover` signs a lease.
///
/// The CLI mints a fresh member keypair, signs a bounded writer [`SpaceGrant`] for it
/// with the root key, and passes only the member seeds (never root seeds) to the worker.
#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(deny_unknown_fields)]
pub struct WorkerLockAuthority {
    /// Endpoint identifier named in `grant.member`.
    #[zeroize(skip)]
    pub member: IrohEndpointId,
    /// Workspace recorded in the `GitRefLock`.
    #[zeroize(skip)]
    pub workspace: WorkspaceName,
    /// Base64 of the 32-byte member `ML-DSA-65` seed.
    pub mldsa65_seed_b64: String,
    /// Base64 of the 32-byte member `Ed25519` seed.
    pub ed25519_seed_b64: String,
    /// Root-signed writer grant for the member key.
    #[zeroize(skip)]
    pub grant: SpaceGrant,
}

impl std::fmt::Debug for WorkerLockAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerLockAuthority")
            .field("member", &self.member)
            .field("workspace", &self.workspace)
            .field("mldsa65_seed_b64", &"<redacted>")
            .field("ed25519_seed_b64", &"<redacted>")
            .finish_non_exhaustive()
    }
}

impl WorkerLockAuthority {
    /// Validate seed encoding lengths (`32` bytes each -> `44` base64 chars).
    pub fn validate(&self) -> Result<()> {
        let b64_len = |n: usize| n.div_ceil(3) * 4;
        if self.mldsa65_seed_b64.len() != b64_len(ML_DSA_65_SEED_BYTES)
            || self.ed25519_seed_b64.len() != b64_len(ED25519_SEED_BYTES)
        {
            return Err(SpaceError::Validation {
                reason: "worker lock authority seeds must be 44-char base64".into(),
            });
        }
        if self.grant.member != self.member {
            return Err(SpaceError::Validation {
                reason: "worker lock authority member does not match grant.member".into(),
            });
        }
        Ok(())
    }
}

/// One-shot request written to `kleya-spaced worker` stdin.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum WorkerRequest {
    /// Say what is in the prefix. Changes nothing.
    InitCheck {
        /// Public Space configuration (bucket, prefix, endpoint).
        config: Box<SpaceConfig>,
        /// Derived domain subkeys, root verifying key, and optional scoped S3 credentials.
        subkeys: Box<AttachSubkeys>,
        /// Whether the root key is of an earlier `init`, so that what is there can be of the same
        /// Space. The worker then reads it. A new key opens nothing.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        is_repeat: bool,
    },
    /// Publish a root-signed `manifest.sealed` with `If-None-Match: "*"`.
    Init {
        /// Public Space configuration (bucket, prefix, endpoint).
        config: Box<SpaceConfig>,
        /// Root-signed manifest to seal and publish.
        manifest: Box<SpaceManifest>,
        /// Derived domain subkeys, root verifying key, and optional scoped S3 credentials.
        subkeys: Box<AttachSubkeys>,
    },
    /// Mark-and-sweep unreferenced `snapshots/` and `packlets/`.
    Gc {
        /// Public Space configuration.
        config: Box<SpaceConfig>,
        /// Derived domain subkeys, root verifying key, and optional scoped S3 credentials.
        subkeys: Box<AttachSubkeys>,
        /// Report only; never delete when `true`.
        dry_run: bool,
        /// Writer authority required to hold `refs/git_lock.sealed` when deleting.
        #[serde(default)]
        lock: Option<Box<WorkerLockAuthority>>,
    },
    /// Verify a signed commit chain in a local repository checkout.
    VerifyCommit {
        /// Public Space configuration.
        config: Box<SpaceConfig>,
        /// Derived domain subkeys, root verifying key, and optional scoped S3 credentials.
        subkeys: Box<AttachSubkeys>,
        /// Absolute path to the Git repository (`<mount>/repo` or a local clone).
        repo_path: String,
        /// Revision specifier passed to `git cat-file commit`.
        rev: String,
    },
    /// Check every stored record against the rules for stored records and this host's marks.
    RecoverCheck {
        /// Public Space configuration.
        config: Box<SpaceConfig>,
        /// Derived domain subkeys, root verifying key, and optional scoped S3 credentials.
        subkeys: Box<AttachSubkeys>,
    },
    /// Replace `manifest.sealed` if every record passes under the copy windows of `manifest`.
    RecoverCopied {
        /// Public Space configuration.
        config: Box<SpaceConfig>,
        /// Derived domain subkeys, root verifying key, and optional scoped S3 credentials.
        subkeys: Box<AttachSubkeys>,
        /// Root-signed manifest with the copy window added.
        manifest: Box<SpaceManifest>,
        /// `ETag` of the stored manifest that `manifest` was made from.
        if_match: String,
    },
    /// Plan, or carry out, a new lease for `authority.workspace` when the stored one fails.
    RecoverLease {
        /// Public Space configuration.
        config: Box<SpaceConfig>,
        /// Derived domain subkeys, root verifying key, and optional scoped S3 credentials.
        subkeys: Box<AttachSubkeys>,
        /// Writer authority limited to the workspace to recover.
        authority: Box<WorkerLockAuthority>,
        /// Mark given by the operator, in addition to this host's.
        #[serde(deserialize_with = "Option::deserialize")]
        mark: Option<LeaseMark>,
        /// Take the first snapshot that can be read, without the files it has lost.
        accept_loss: bool,
        /// `None` to make a plan and change nothing, else the plan the operator confirmed.
        #[serde(deserialize_with = "Option::deserialize")]
        apply: Option<ConfirmedPlan>,
    },
    /// Plan, or carry out, new roots of the shared slices when a stored one fails.
    RecoverRoots {
        /// Public Space configuration.
        config: Box<SpaceConfig>,
        /// Derived domain subkeys, root verifying key, and optional scoped S3 credentials.
        subkeys: Box<AttachSubkeys>,
        /// Writer authority that is not limited to workspaces.
        authority: Box<WorkerLockAuthority>,
        /// Marks given by the operator, in addition to this host's.
        marks: RootMarks,
        /// Take the first snapshots that can be read, without the files they have lost.
        accept_loss: bool,
        /// `None` to make a plan and change nothing, else the digest of the confirmed plans,
        /// see [`root_plans_digest`](crate::model::root_plans_digest).
        #[serde(deserialize_with = "Option::deserialize")]
        apply: Option<Blake3Digest>,
    },
    /// Read the access record, and with `with_members` everything the next one depends on.
    AccessRead {
        /// Public Space configuration.
        config: Box<SpaceConfig>,
        /// Keys of the generation in `copy`, or of the first one.
        subkeys: Box<AttachSubkeys>,
        /// Keys of every record that is current or in conflict. Empty for the first generation.
        branches: Vec<BranchKey>,
        /// Copy saved by this machine. Never a record whose write is not confirmed, because it
        /// is stored again if the store has an older record or none.
        #[serde(deserialize_with = "Option::deserialize")]
        copy: Option<Box<SpaceAccess>>,
        /// Whether to look for members and leases.
        with_members: bool,
        /// Member about to be revoked. It is left out of the members.
        #[serde(deserialize_with = "Option::deserialize")]
        revoked: Option<IrohEndpointId>,
    },
    /// Look through every stored object for generations that no known access record lists, and
    /// for what a record that replaces them depends on. Changes nothing.
    AccessSearch {
        /// Public Space configuration.
        config: Box<SpaceConfig>,
        /// Keys of the generation in `copy`, or of the first one.
        subkeys: Box<AttachSubkeys>,
        /// Keys of every record that is current or in conflict.
        branches: Vec<BranchKey>,
        /// Copy saved by this machine.
        #[serde(deserialize_with = "Option::deserialize")]
        copy: Option<Box<SpaceAccess>>,
        /// Keys of unlisted generations that an earlier reply named, to be tested.
        candidates: Vec<BranchKey>,
        /// Lost revocations by which the leases are judged.
        removed: Vec<RemovedMember>,
    },
    /// Store the next access record and release the workspaces of the members it ends.
    AccessReplace {
        /// Public Space configuration.
        config: Box<SpaceConfig>,
        /// Keys of the generation in `record`.
        subkeys: Box<AttachSubkeys>,
        /// Keys of the records that `record` was made from.
        branches: Vec<BranchKey>,
        /// Record to store.
        record: Box<SpaceAccess>,
        /// `ETag` from `access-state`, or `None` to create the first record.
        #[serde(deserialize_with = "Option::deserialize")]
        if_match: Option<String>,
        /// Writer authority of the new generation, with which leases are released.
        authority: Box<WorkerLockAuthority>,
        /// Accept members that cannot get keys. One that can still stops the write.
        allow_undelivered: bool,
    },
    /// Raise the format of the Space, or only read it.
    RaiseFormat {
        /// Public Space configuration.
        config: Box<SpaceConfig>,
        /// Keys of any generation. Only the root key and the credentials are used.
        subkeys: Box<AttachSubkeys>,
        /// Record to store, or `None` to only read. One that is not higher than the stored one
        /// changes nothing.
        #[serde(deserialize_with = "Option::deserialize")]
        record: Option<Box<SpaceFormat>>,
    },
}

/// What the operator has confirmed. The worker writes only if the plan it makes again, while it
/// holds the lock, has the same values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfirmedPlan {
    /// `base_snapshot` of the plan.
    #[serde(deserialize_with = "Option::deserialize")]
    pub base_snapshot: Option<Blake3Digest>,
    /// Snapshot of `newer` in the plan.
    #[serde(deserialize_with = "Option::deserialize")]
    pub newer_snapshot: Option<Blake3Digest>,
    /// `lease_etag` of the plan.
    #[serde(deserialize_with = "Option::deserialize")]
    pub lease_etag: Option<String>,
    /// `lost_digest` of the plan.
    #[serde(deserialize_with = "Option::deserialize")]
    pub lost_digest: Option<Blake3Digest>,
}

impl WorkerRequest {
    /// Configuration and keys of the Space.
    #[must_use]
    pub fn space(&self) -> (&SpaceConfig, &AttachSubkeys) {
        match self {
            Self::InitCheck {
                config, subkeys, ..
            }
            | Self::Init {
                config, subkeys, ..
            }
            | Self::Gc {
                config, subkeys, ..
            }
            | Self::VerifyCommit {
                config, subkeys, ..
            }
            | Self::RecoverCheck { config, subkeys }
            | Self::RecoverCopied {
                config, subkeys, ..
            }
            | Self::RecoverLease {
                config, subkeys, ..
            }
            | Self::RecoverRoots {
                config, subkeys, ..
            }
            | Self::AccessRead {
                config, subkeys, ..
            }
            | Self::AccessSearch {
                config, subkeys, ..
            }
            | Self::AccessReplace {
                config, subkeys, ..
            }
            | Self::RaiseFormat {
                config, subkeys, ..
            } => (config, subkeys),
        }
    }

    /// Validate structural bounds before executing any storage operation.
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Init {
                config, manifest, ..
            } => {
                config.validate()?;
                if manifest.space_id != config.space_id {
                    return Err(SpaceError::Validation {
                        reason: "manifest.space_id does not match config.space_id".into(),
                    });
                }
            }
            Self::Gc {
                config,
                dry_run,
                lock,
                ..
            } => {
                config.validate()?;
                validate_gc_lock(lock.as_deref(), *dry_run)?;
            }
            Self::VerifyCommit {
                config,
                repo_path,
                rev,
                ..
            } => {
                config.validate()?;
                if repo_path.is_empty() || !std::path::Path::new(repo_path).is_absolute() {
                    return Err(SpaceError::Validation {
                        reason: "verify-commit repo_path must be absolute".into(),
                    });
                }
                validate_rev(rev)?;
            }
            Self::InitCheck { config, .. } | Self::RecoverCheck { config, .. } => {
                config.validate()?;
            }
            Self::RecoverCopied {
                config,
                manifest,
                if_match,
                ..
            } => validate_recover_copied(config, manifest, if_match)?,
            Self::RecoverLease {
                config,
                authority,
                mark,
                apply,
                ..
            } => {
                config.validate()?;
                mark.as_ref().map_or(Ok(()), LeaseMark::validate)?;
                validate_recover_lease(authority, apply.as_ref())?;
            }
            Self::RecoverRoots {
                config,
                authority,
                marks,
                ..
            } => {
                config.validate()?;
                marks.validate()?;
                validate_unlimited(authority, "recover-roots")?;
            }
            Self::AccessRead {
                config, branches, ..
            } => {
                config.validate()?;
                validate_branches(branches)?;
            }
            Self::AccessSearch {
                config,
                branches,
                candidates,
                removed,
                ..
            } => {
                config.validate()?;
                validate_branches(branches)?;
                validate_candidates(candidates)?;
                RemovedMember::validate_all(removed)?;
            }
            Self::AccessReplace {
                config,
                branches,
                if_match,
                authority,
                ..
            } => {
                config.validate()?;
                validate_branches(branches)?;
                validate_access_replace(authority, if_match.as_deref())?;
            }
            Self::RaiseFormat { config, record, .. } => {
                config.validate()?;
                record.as_ref().map_or(Ok(()), |it| it.validate())?;
            }
        }
        Ok(())
    }
}

fn validate_gc_lock(lock: Option<&WorkerLockAuthority>, dry_run: bool) -> Result<()> {
    match lock {
        Some(lock) => lock.validate(),
        None if dry_run => Ok(()),
        None => Err(SpaceError::Validation {
            reason: "gc without --dry-run requires a git_lock writer authority".into(),
        }),
    }
}

fn validate_unlimited(authority: &WorkerLockAuthority, request: &str) -> Result<()> {
    authority.validate()?;
    if !authority.grant.workspaces.is_empty() {
        return Err(SpaceError::Validation {
            reason: format!("{request} requires a grant for all workspaces"),
        });
    }
    Ok(())
}

fn validate_access_replace(authority: &WorkerLockAuthority, etag: Option<&str>) -> Result<()> {
    validate_unlimited(authority, "access-replace")?;
    if etag.is_some_and(str::is_empty) {
        return Err(SpaceError::Validation {
            reason: "access-replace requires an ETag that is not empty".into(),
        });
    }
    Ok(())
}

fn validate_branches(branches: &[BranchKey]) -> Result<()> {
    if branches.len() > ACCESS_BRANCHES_MAX {
        return Err(SpaceError::Validation {
            reason: format!("a request carries the keys of at most {ACCESS_BRANCHES_MAX} records"),
        });
    }
    Ok(())
}

fn validate_candidates(candidates: &[BranchKey]) -> Result<()> {
    if candidates.len() > ACCESS_UNLISTED_MAX {
        return Err(SpaceError::Validation {
            reason: format!("access-search tests at most {ACCESS_UNLISTED_MAX} generations"),
        });
    }
    Ok(())
}

fn validate_recover_lease(
    authority: &WorkerLockAuthority,
    apply: Option<&ConfirmedPlan>,
) -> Result<()> {
    authority.validate()?;
    if authority.grant.workspaces != [authority.workspace.clone()] {
        return Err(SpaceError::Validation {
            reason: "recover-lease requires a grant limited to its workspace".into(),
        });
    }
    let etag = apply.and_then(|plan| plan.lease_etag.as_deref());
    if etag.is_some_and(str::is_empty) {
        return Err(SpaceError::Validation {
            reason: "recover-lease requires a lease ETag that is not empty".into(),
        });
    }
    Ok(())
}

fn validate_recover_copied(
    config: &SpaceConfig,
    manifest: &SpaceManifest,
    if_match: &str,
) -> Result<()> {
    config.validate()?;
    validate_store_copies(&manifest.store_copies)?;
    if manifest.space_id != config.space_id || manifest.store_copies.is_empty() {
        return Err(SpaceError::Validation {
            reason: "recover-copied requires a manifest of this Space with a copy window".into(),
        });
    }
    if if_match.is_empty() {
        return Err(SpaceError::Validation {
            reason: "recover-copied requires the ETag of the stored manifest".into(),
        });
    }
    Ok(())
}

/// Validate a revision specifier before passing it to `git cat-file commit`.
pub fn validate_rev(rev: &str) -> Result<()> {
    if rev.is_empty()
        || rev.len() > WORKER_REV_BYTES_MAX
        || rev.starts_with('-')
        || rev.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(SpaceError::Validation {
            reason: "revision must be 1..=256 non-whitespace characters not starting with '-'"
                .into(),
        });
    }
    Ok(())
}

/// Why a record failed `recover-check`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecordFailureReason {
    /// Only the storage time disagrees with the record's own time.
    Time,
    /// The object was written by a multipart upload.
    Multipart,
    /// The grant was not live at the record's time, or does not permit the record.
    Grant,
    /// The object cannot be opened or verified, or is at the wrong key.
    Invalid,
    /// The lease is missing or does not pass this host's mark.
    RolledBack,
    /// The record is acceptable, but the snapshot it names is not completely stored.
    Incomplete,
    /// The record was stored after its writer's access was revoked.
    Revoked,
}

impl RecordFailureReason {
    /// Written form used in messages and on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Time => "time",
            Self::Multipart => "multipart",
            Self::Grant => "grant",
            Self::Invalid => "invalid",
            Self::RolledBack => "rolled-back",
            Self::Incomplete => "incomplete",
            Self::Revoked => "revoked",
        }
    }
}

/// Why the stored lease of a workspace fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LeaseFailureReason {
    /// No lease is stored.
    Missing,
    /// Only the storage time disagrees with the lease's own time.
    Time,
    /// The object was written by a multipart upload.
    Multipart,
    /// The grant was not live at the lease's time, or does not permit the lease.
    Grant,
    /// The object cannot be opened or verified.
    Invalid,
    /// The lease does not pass a mark.
    RolledBack,
    /// The snapshot that the lease names is not completely stored.
    Incomplete,
    /// The lease was stored after its writer's access was revoked.
    Revoked,
}

impl LeaseFailureReason {
    /// Written form used in messages and on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Time => RecordFailureReason::Time.as_str(),
            Self::Multipart => RecordFailureReason::Multipart.as_str(),
            Self::Grant => RecordFailureReason::Grant.as_str(),
            Self::Invalid => RecordFailureReason::Invalid.as_str(),
            Self::RolledBack => RecordFailureReason::RolledBack.as_str(),
            Self::Incomplete => RecordFailureReason::Incomplete.as_str(),
            Self::Revoked => RecordFailureReason::Revoked.as_str(),
        }
    }
}

impl From<RecordFailureReason> for LeaseFailureReason {
    fn from(reason: RecordFailureReason) -> Self {
        match reason {
            RecordFailureReason::Time => Self::Time,
            RecordFailureReason::Multipart => Self::Multipart,
            RecordFailureReason::Grant => Self::Grant,
            RecordFailureReason::Invalid => Self::Invalid,
            RecordFailureReason::RolledBack => Self::RolledBack,
            RecordFailureReason::Incomplete => Self::Incomplete,
            RecordFailureReason::Revoked => Self::Revoked,
        }
    }
}

/// One stored record that failed `recover-check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordFailure {
    /// Object key relative to the Space's prefix.
    pub key: String,
    /// Why the record failed.
    pub reason: RecordFailureReason,
}

/// Workspace that a revoked member held, or that the access record keeps a mark for, whose lease
/// was not released.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnreleasedLease {
    /// Workspace handle.
    pub workspace: WorkspaceName,
    /// Object key of the lease.
    pub key: String,
    /// Whether the access record keeps the last good lease.
    pub marked: bool,
    /// Why the lease does not pass. `None` if the store failed or something changed meanwhile.
    #[serde(deserialize_with = "Option::deserialize")]
    pub reason: Option<LeaseFailureReason>,
}

/// Where the snapshot of a recovered lease came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecoveredSource {
    /// The newer of this host's mark and the given one.
    Mark,
    /// The stored lease, which passes every rule except the marks.
    Store,
    /// Another stored snapshot of the workspace, which no accepted lease vouches for.
    Other,
    /// Nothing could be read, and the workspace starts empty.
    Empty,
}

impl RecoveredSource {
    /// Written form used in messages and on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Mark => "mark",
            Self::Store => "store",
            Self::Other => "other",
            Self::Empty => "empty",
        }
    }
}

/// Where the snapshot of a planned lease comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlanSource {
    /// See [`RecoveredSource::Mark`].
    Mark,
    /// See [`RecoveredSource::Store`].
    Store,
    /// See [`RecoveredSource::Other`].
    Other,
    /// See [`RecoveredSource::Empty`].
    Empty,
    /// No snapshot is complete, so nothing can be restored without accepting a loss.
    None,
}

/// Complete snapshot that is newer than the one a plan restores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewerSnapshot {
    /// Digest of the `.snap` object.
    pub snapshot: Blake3Digest,
    /// Epoch in its header.
    pub epoch: u64,
    /// Creation time in its header.
    pub created_at: u64,
    /// Host that wrote it.
    pub author: IrohEndpointId,
    /// Value of `--mark` that selects it.
    pub mark: LeaseMark,
}

/// Reply to `recover-lease` without `apply`: what the command would do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoverPlan {
    /// Workspace to repair.
    pub workspace: WorkspaceName,
    /// Why its stored lease fails.
    pub reason: LeaseFailureReason,
    /// Where `base_snapshot` comes from.
    pub source: PlanSource,
    /// Snapshot to restore. `None` if there is none, or if the workspace would start empty.
    #[serde(deserialize_with = "Option::deserialize")]
    pub base_snapshot: Option<Blake3Digest>,
    /// Epoch in the header of `base_snapshot`. The empty workspace has no header.
    #[serde(deserialize_with = "Option::deserialize")]
    pub base_epoch: Option<u64>,
    /// Creation time in the same header.
    #[serde(deserialize_with = "Option::deserialize")]
    pub base_created_at: Option<u64>,
    /// Host that wrote `base_snapshot`.
    #[serde(deserialize_with = "Option::deserialize")]
    pub base_author: Option<IrohEndpointId>,
    /// Newest complete snapshot, if it is newer than `base_snapshot`.
    #[serde(deserialize_with = "Option::deserialize")]
    pub newer: Option<NewerSnapshot>,
    /// Snapshot that has lost files.
    #[serde(deserialize_with = "Option::deserialize")]
    pub lost_from: Option<Blake3Digest>,
    /// Epoch in the header of `lost_from`.
    #[serde(deserialize_with = "Option::deserialize")]
    pub lost_epoch: Option<u64>,
    /// Creation time in the same header.
    #[serde(deserialize_with = "Option::deserialize")]
    pub lost_created_at: Option<u64>,
    /// Files lost from it, up to `RECOVER_LOST_FILES_MAX` and `RECOVER_LOST_BYTES_MAX`.
    pub lost_files: Vec<String>,
    /// Number of lost files, including those not listed.
    pub lost_files_total: u64,
    /// Number of lost parts of its contribution. Nothing tells which files they listed.
    pub lost_parts: u64,
    /// Digest over the paths of all lost files and the number of lost parts.
    #[serde(deserialize_with = "Option::deserialize")]
    pub lost_digest: Option<Blake3Digest>,
    /// `ETag` of the stored lease.
    #[serde(deserialize_with = "Option::deserialize")]
    pub lease_etag: Option<String>,
}

impl RecoverPlan {
    /// The part of the plan that the worker compares before it writes.
    #[must_use]
    pub fn confirmed(&self) -> ConfirmedPlan {
        ConfirmedPlan {
            base_snapshot: self.base_snapshot,
            newer_snapshot: self.newer.as_ref().map(|newer| newer.snapshot),
            lease_etag: self.lease_etag.clone(),
            lost_digest: self.lost_digest,
        }
    }
}

/// One-shot response written to `kleya-spaced worker` stdout.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum WorkerResponse {
    /// Operation completed with no extra payload.
    Ok,
    /// Garbage-collection mark-and-sweep report.
    GcReport {
        /// Whether the run only reported candidates.
        dry_run: bool,
        /// Snapshots at least `GC_RETENTION_SECONDS` old that nothing references.
        unreferenced_snapshots: Vec<Blake3Digest>,
        /// Packlets at least `GC_RETENTION_SECONDS` old that hold no referenced chunk.
        unreferenced_packlets: Vec<Blake3Digest>,
        /// Snapshots and packlets younger than `GC_RETENTION_SECONDS`, which were not considered.
        retained_recent: u64,
        /// Claims at least `CLAIM_RETENTION_SECONDS` old that no longer count.
        expired_claims: u64,
        /// Number of objects deleted (always `0` when `dry_run`).
        deleted: u64,
    },
    /// Signed commit verification result.
    CommitVerified {
        /// Whether all three verification checks passed.
        verified: bool,
        /// Verified certificate identifier.
        cert_id: Blake3Digest,
        /// Attested author identity.
        author: AuthorIdentity,
    },
    /// The commit is there, and is not signed for this Space, or its signature does not count.
    CommitNotVerified {
        /// Which of the checks it fails, for people.
        reason: String,
    },
    /// Reply to `recover-check`, and to `recover-copied` when the manifest was not replaced.
    RecoverReport {
        /// Number of stored records examined.
        records_checked: u64,
        /// Failing records, up to `RECOVER_FAILURES_MAX`.
        failures: Vec<RecordFailure>,
        /// Number of failing records, including those not listed.
        failures_total: u64,
        /// Window that would cover every record failing on its storage time alone.
        proposed_window: Option<StoreCopyWindow>,
        /// Manifest now in the store.
        manifest: Box<SpaceManifest>,
        /// `ETag` of the manifest now in the store.
        manifest_etag: String,
    },
    /// Reply to `recover-lease` without `apply`.
    RecoverPlan(Box<RecoverPlan>),
    /// Reply to `recover-lease` once a lease was written and its snapshot found complete.
    LeaseRecovered {
        /// Repaired workspace.
        workspace: WorkspaceName,
        /// Epoch of the new lease.
        epoch: u64,
        /// Snapshot of the new lease.
        root_snapshot: Blake3Digest,
        /// Where that snapshot came from.
        source: RecoveredSource,
        /// Lost files that the new lease leaves out.
        files_left_out: u64,
    },
    /// Reply to `recover-roots` without `apply`: one plan for each root that is replaced.
    RecoverRootsPlan {
        /// The plans, `union-cas` first.
        roots: Vec<RootPlan>,
    },
    /// Reply to `recover-roots` once the roots were written and their snapshots found complete.
    RootsRecovered {
        /// Marks of the new roots.
        roots: RootMarks,
    },
    /// Reply to `access-read` when the keys cover exactly the records that are left.
    AccessState(Box<AccessReading>),
    /// Reply to `access-search`.
    AccessFound(Box<AccessFound>),
    /// Reply to `access-replace`: the record is in force.
    AccessReplaced {
        /// Workspaces whose leases were released.
        released: Vec<WorkspaceName>,
        /// Workspaces that need more work.
        unreleased: Vec<UnreleasedLease>,
        /// Live members without a delivery, or `None` if the look after the write failed.
        #[serde(deserialize_with = "Option::deserialize")]
        undelivered: Option<Vec<UndeliveredMember>>,
        /// Number of them, including those not listed.
        #[serde(deserialize_with = "Option::deserialize")]
        undelivered_total: Option<usize>,
    },
    /// Reply to `raise-format`.
    FormatState {
        /// Format of the Space afterwards, at least `1`.
        format: u32,
    },
    /// Reply to `init-check`, and to `init` if the manifest that is stored is not the one that was
    /// sent: `Occupied` for one of another root key, `Complete` for one with other settings.
    InitState {
        /// What the prefix is for the Space that is to be made there.
        state: InitState,
        /// The first name of the layout that is in use, or `None` if the prefix is empty.
        #[serde(deserialize_with = "Option::deserialize")]
        found: Option<LayoutName>,
    },
    /// Reply to any request except `init-check`, `init` and `raise-format` whose keys are not those of the
    /// current records, or that was overtaken before it changed anything.
    AccessChanged {
        /// The records that are left, none in the first generation.
        records: Vec<SpaceAccess>,
    },
    /// Structured failure.
    Error {
        /// Machine-readable error category.
        code: SpaceIpcErrorCode,
        /// Non-secret reason.
        reason: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_and_its_confirmation_have_every_field_on_the_wire() {
        let plan = RecoverPlan {
            workspace: WorkspaceName::new("agent-1").unwrap(),
            reason: LeaseFailureReason::RolledBack,
            source: PlanSource::None,
            base_snapshot: None,
            base_epoch: None,
            base_created_at: None,
            base_author: None,
            newer: None,
            lost_from: None,
            lost_epoch: None,
            lost_created_at: None,
            lost_files: Vec::new(),
            lost_files_total: 0,
            lost_parts: 0,
            lost_digest: None,
            lease_etag: None,
        };
        let response = WorkerResponse::RecoverPlan(Box::new(plan.clone()));
        let mut json = serde_json::to_value(&response).unwrap();
        assert_eq!(json["kind"], "recover-plan");
        assert_eq!(json["reason"], "rolled-back");
        assert_eq!(json["source"], "none");
        assert_eq!(json.as_object().unwrap().len(), 17);
        let read: WorkerResponse = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(read, response);
        // A value that is unknown is null, never left out.
        json.as_object_mut().unwrap().remove("lease_etag").unwrap();
        assert!(serde_json::from_value::<WorkerResponse>(json).is_err());
        let mut confirmed = serde_json::to_value(plan.confirmed()).unwrap();
        assert_eq!(confirmed.as_object().unwrap().len(), 4);
        confirmed.as_object_mut().unwrap().remove("newer_snapshot");
        assert!(serde_json::from_value::<ConfirmedPlan>(confirmed).is_err());
    }

    #[test]
    fn rev_validation_rejects_option_injection_and_whitespace() {
        assert!(validate_rev("HEAD").is_ok());
        assert!(validate_rev("refs/heads/main~2").is_ok());
        for bad in ["", "--output=/tmp/x", "-n", "a b", "a\nb", &"a".repeat(257)] {
            assert!(validate_rev(bad).is_err(), "accepted {bad:?}");
        }
    }
}
