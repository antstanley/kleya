//! One-shot unmounted `kleya-spaced worker` stdio protocol.
//!
//! `kleya space init`, `gc`, `recover`, and unmounted `kleya space verify-commit` spawn
//! `kleya-spaced worker`, write exactly one [`WorkerRequest`] JSON document to its stdin,
//! and read exactly one [`WorkerResponse`] JSON document from its stdout, so the `kleya`
//! CLI never links `aws-sdk-s3` or `redb`.

use crate::{
    crypto::AttachSubkeys,
    error::{Result, SpaceError},
    limits::{ED25519_SEED_BYTES, ML_DSA_65_SEED_BYTES},
    model::{
        identifiers::{AuthorIdentity, Blake3Digest, IrohEndpointId, WorkspaceName},
        ipc::SpaceIpcErrorCode,
        lease_mark::LeaseMark,
        records::{validate_store_copies, SpaceConfig, SpaceGrant, SpaceManifest, StoreCopyWindow},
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
    /// Publish a lease for `authority.workspace` when the stored one is refused or missing.
    RecoverLease {
        /// Public Space configuration.
        config: Box<SpaceConfig>,
        /// Derived domain subkeys, root verifying key, and optional scoped S3 credentials.
        subkeys: Box<AttachSubkeys>,
        /// Writer authority limited to the workspace to recover.
        authority: Box<WorkerLockAuthority>,
        /// Mark given by the operator, in addition to this host's.
        mark: Option<LeaseMark>,
    },
}

impl WorkerRequest {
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
                match lock {
                    Some(l) => l.validate()?,
                    None if !*dry_run => {
                        return Err(SpaceError::Validation {
                            reason: "gc without --dry-run requires a git_lock writer authority"
                                .into(),
                        });
                    }
                    None => {}
                }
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
            Self::RecoverCheck { config, .. } => config.validate()?,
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
                ..
            } => {
                config.validate()?;
                authority.validate()?;
                if authority.grant.workspaces != [authority.workspace.clone()] {
                    return Err(SpaceError::Validation {
                        reason: "recover-lease requires a grant limited to its workspace".into(),
                    });
                }
                mark.as_ref().map_or(Ok(()), LeaseMark::validate)?;
            }
        }
        Ok(())
    }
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

/// Where the snapshot of a recovered lease came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RecoveredSource {
    /// The newer of this host's mark and the given one.
    Mark,
    /// The stored lease, which passes every rule except the marks.
    Store,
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
        /// Snapshot digests unreachable from every slice root, lease, and quarantine record.
        unreferenced_snapshots: Vec<Blake3Digest>,
        /// Packlet digests containing zero reachable chunks.
        unreferenced_packlets: Vec<Blake3Digest>,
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
    /// Reply to `recover-lease` when a lease was written.
    LeaseRecovered {
        /// Repaired workspace.
        workspace: WorkspaceName,
        /// Epoch of the new lease.
        epoch: u64,
        /// Snapshot of the new lease.
        root_snapshot: Blake3Digest,
        /// Where that snapshot came from.
        source: RecoveredSource,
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
    fn rev_validation_rejects_option_injection_and_whitespace() {
        assert!(validate_rev("HEAD").is_ok());
        assert!(validate_rev("refs/heads/main~2").is_ok());
        for bad in ["", "--output=/tmp/x", "-n", "a b", "a\nb", &"a".repeat(257)] {
            assert!(validate_rev(bad).is_err(), "accepted {bad:?}");
        }
    }
}
