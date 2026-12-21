//! Monotonic epoch workspace lease fencing, quarantine publication, and Git ref lock/journal.

use crate::{
    crypto::{
        aead::{open_envelope, seal_envelope},
        hybrid::HybridSigningKeyPair,
        kdf::{s3_keys, SpaceDomainKeys},
        records::{
            sign_git_ref_lock, sign_quarantine_record, sign_workspace_lease, verify_git_ref_lock,
            verify_space_grant, verify_workspace_lease,
        },
    },
    error::{Result, SpaceError},
    limits::{GIT_LOCK_TTL_SECONDS, LEASE_STRICT_GRACE_SECONDS},
    model::{
        Blake3Digest, GitRefLock, HybridSigningPublicKey, IrohEndpointId, LeaseMode,
        QuarantineRecord, SealedEnvelope, SpaceGrant, SpaceId, VcsMode, WorkspaceLease,
        WorkspaceName,
    },
    ports::{ObjectStore, PutCondition},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// AEAD associated data for `leases/ws-<ws_mac>.sealed` envelopes.
pub const LEASE_AAD: &[u8] = b"kleya-space-lease-v1";
/// AEAD associated data for `quarantine/<quarantine_mac>.sealed` envelopes.
pub const QUARANTINE_AAD: &[u8] = b"kleya-space-quarantine-v1";
/// AEAD associated data for `refs/git_lock.sealed` envelopes.
pub const GIT_LOCK_AAD: &[u8] = b"kleya-space-git-lock-v1";

/// Local lifecycle state of a workspace lease on a participating host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseState {
    /// Workspace exists in S3 with no active holder.
    Unleased {
        /// Latest known S3 epoch.
        epoch: u64,
        /// Latest committed snapshot digest.
        root_snapshot: Blake3Digest,
    },
    /// This host holds an active unfenced writer lease.
    Active {
        /// Active monotonic epoch held locally.
        epoch: u64,
        /// Current S3 `ETag` of `leases/ws-<ws_mac>.sealed`.
        etag: String,
        /// Latest flushed snapshot digest.
        root_snapshot: Blake3Digest,
        /// Offline continuation mode.
        mode: LeaseMode,
    },
    /// Network cut off while holding local uncommitted edits.
    OfflineDirty {
        /// Local lease epoch prior to disconnect.
        epoch: u64,
        /// Last known S3 `ETag` prior to disconnect.
        etag: String,
        /// Local dirty snapshot digest pending flush.
        pending_snapshot: Blake3Digest,
        /// Offline continuation mode.
        mode: LeaseMode,
        /// Unix timestamp when offline writes began.
        offline_since_unix: u64,
    },
    /// Lease was superseded (`412` with higher epoch) or exceeded strict offline grace.
    Fenced {
        /// Local epoch that was fenced.
        fenced_epoch: u64,
        /// Winning remote epoch (equals `fenced_epoch` if triggered by strict grace expiry).
        winning_epoch: u64,
        /// Optional quarantine S3 key where orphaned edits were preserved.
        quarantine_key: Option<String>,
        /// Winning snapshot adopted after fencing.
        adopted_snapshot: Blake3Digest,
    },
}

/// Result of calling [`WorkspaceLeaseManager::flush_or_fence`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FlushOutcome {
    /// S3 lease updated cleanly at the current epoch; returns new `ETag`.
    Flushed {
        /// New S3 `ETag` after `If-Match` update.
        new_etag: String,
    },
    /// Remote epoch superseded ours; local edits were quarantined and lease is now read-only.
    Fenced {
        /// Published signed quarantine record.
        quarantine: Box<QuarantineRecord>,
        /// Anonymized S3 key of the quarantine record.
        quarantine_key: String,
        /// Winning remote lease record.
        winning_lease: Box<WorkspaceLease>,
    },
}

fn encode_sealed_json(env: &SealedEnvelope) -> Result<Vec<u8>> {
    serde_json::to_vec(env).map_err(|e| SpaceError::Serialization {
        reason: format!("failed to serialize SealedEnvelope: {e}"),
    })
}

fn decode_sealed_json(bytes: &[u8]) -> Result<SealedEnvelope> {
    serde_json::from_slice(bytes).map_err(|e| SpaceError::Serialization {
        reason: format!("failed to deserialize SealedEnvelope: {e}"),
    })
}

/// Coordinates S3 CAS lease creation, attachment, release, strict-grace enforcement,
/// and HTTP `412` split-brain quarantine publication.
pub struct WorkspaceLeaseManager<'a> {
    space_id: SpaceId,
    root_public_key: &'a HybridSigningPublicKey,
    keys: &'a SpaceDomainKeys,
    store: &'a dyn ObjectStore,
}

impl<'a> WorkspaceLeaseManager<'a> {
    /// Construct a lease manager bound to a Space's cryptographic context and [`ObjectStore`].
    #[must_use]
    pub const fn new(
        space_id: SpaceId,
        root_public_key: &'a HybridSigningPublicKey,
        keys: &'a SpaceDomainKeys,
        store: &'a dyn ObjectStore,
    ) -> Self {
        Self {
            space_id,
            root_public_key,
            keys,
            store,
        }
    }

    /// Fetch and verify the current [`WorkspaceLease`] and its S3 `ETag`.
    ///
    /// Persisted S3 leases are verified against the timestamp at which they were signed
    /// (`lease.updated_at`), so workspaces remain recoverable via `attach` / `--takeover`
    /// even after a prior node's 24-hour `SpaceGrant` has expired.
    pub async fn fetch(
        &self,
        workspace: &WorkspaceName,
        _now_unix: u64,
    ) -> Result<Option<(WorkspaceLease, String)>> {
        let key = s3_keys::workspace_lease(self.keys, workspace);
        let Some(obj) = self.store.get(&key).await? else {
            return Ok(None);
        };
        let env = decode_sealed_json(&obj.bytes)?;
        let lease: WorkspaceLease = open_envelope(self.keys, LEASE_AAD, &env)?;
        verify_workspace_lease(
            &lease,
            &self.space_id,
            self.root_public_key,
            lease.updated_at,
        )?;
        if lease.workspace != *workspace {
            return Err(SpaceError::Unauthorized {
                reason: "decrypted WorkspaceLease workspace name mismatch".into(),
            });
        }
        Ok(Some((lease, obj.etag)))
    }

    fn verify_acting_grant(&self, grant: Option<&SpaceGrant>, now_unix: u64) -> Result<()> {
        if let Some(g) = grant {
            verify_space_grant(g, &self.space_id, self.root_public_key, now_unix)?;
        }
        Ok(())
    }

    /// Create the initial lease record at `epoch = 1` using `If-None-Match: "*"`.
    #[allow(clippy::too_many_arguments)]
    pub async fn create_initial(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        workspace: WorkspaceName,
        holder: Option<IrohEndpointId>,
        mode: LeaseMode,
        vcs: VcsMode,
        initial_snapshot: Blake3Digest,
        now_unix: u64,
    ) -> Result<(WorkspaceLease, String)> {
        self.verify_acting_grant(grant.as_ref(), now_unix)?;
        let holder_pk = holder.as_ref().map(|_| signer.public_key().clone());
        let lease = sign_workspace_lease(
            signer,
            self.space_id,
            workspace.clone(),
            holder,
            holder_pk,
            1,
            mode,
            vcs,
            initial_snapshot,
            now_unix,
            grant,
        )?;
        verify_workspace_lease(&lease, &self.space_id, self.root_public_key, now_unix)?;
        let key = s3_keys::workspace_lease(self.keys, &workspace);
        let env = seal_envelope(self.keys, LEASE_AAD, &lease)?;
        let etag = self
            .store
            .put(
                &key,
                encode_sealed_json(&env)?,
                PutCondition::IfNoneMatchStar,
            )
            .await?;
        assert_eq!(lease.epoch, 1);
        Ok((lease, etag))
    }

    /// Attach to an existing workspace via `If-Match`, incrementing `epoch` by 1.
    ///
    /// Refuses attachment when currently held by another endpoint unless `takeover` is `true`.
    #[allow(clippy::too_many_arguments)]
    pub async fn attach(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        workspace: &WorkspaceName,
        holder: IrohEndpointId,
        mode: LeaseMode,
        takeover: bool,
        now_unix: u64,
    ) -> Result<(WorkspaceLease, String)> {
        self.verify_acting_grant(grant.as_ref(), now_unix)?;
        let (current, etag) =
            self.fetch(workspace, now_unix)
                .await?
                .ok_or_else(|| SpaceError::NotFound {
                    key: workspace.to_string(),
                })?;
        if let Some(existing_holder) = current.holder {
            if existing_holder != holder && !takeover {
                return Err(SpaceError::Conflict {
                    reason: format!(
                        "workspace '{workspace}' is held by {existing_holder} at epoch {}; pass --takeover to fence",
                        current.epoch
                    ),
                });
            }
        }
        let next_epoch = current
            .epoch
            .checked_add(1)
            .ok_or_else(|| SpaceError::Validation {
                reason: "workspace lease epoch overflow".into(),
            })?;
        let next = sign_workspace_lease(
            signer,
            self.space_id,
            workspace.clone(),
            Some(holder),
            Some(signer.public_key().clone()),
            next_epoch,
            mode,
            current.vcs,
            current.root_snapshot,
            now_unix,
            grant,
        )?;
        verify_workspace_lease(&next, &self.space_id, self.root_public_key, now_unix)?;
        let key = s3_keys::workspace_lease(self.keys, workspace);
        let env = seal_envelope(self.keys, LEASE_AAD, &next)?;
        let new_etag = self
            .store
            .put(&key, encode_sealed_json(&env)?, PutCondition::IfMatch(etag))
            .await?;
        assert_eq!(next.epoch, current.epoch + 1);
        Ok((next, new_etag))
    }

    /// Release an active workspace lease via `If-Match`, incrementing `epoch` and preserving
    /// `root_snapshot` with `holder = None` (never deleting the lease object).
    #[allow(clippy::too_many_arguments)]
    pub async fn release(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        workspace: &WorkspaceName,
        expected_holder: IrohEndpointId,
        final_snapshot: Blake3Digest,
        now_unix: u64,
    ) -> Result<(WorkspaceLease, String)> {
        self.verify_acting_grant(grant.as_ref(), now_unix)?;
        let (current, etag) =
            self.fetch(workspace, now_unix)
                .await?
                .ok_or_else(|| SpaceError::NotFound {
                    key: workspace.to_string(),
                })?;
        if current.holder != Some(expected_holder) {
            return Err(SpaceError::LeaseFenced {
                workspace: workspace.to_string(),
                local_epoch: current.epoch,
                remote_epoch: current.epoch,
            });
        }
        let next_epoch = current
            .epoch
            .checked_add(1)
            .ok_or_else(|| SpaceError::Validation {
                reason: "workspace lease epoch overflow".into(),
            })?;
        let released = sign_workspace_lease(
            signer,
            self.space_id,
            workspace.clone(),
            None,
            None,
            next_epoch,
            current.mode,
            current.vcs,
            final_snapshot,
            now_unix,
            grant,
        )?;
        verify_workspace_lease(&released, &self.space_id, self.root_public_key, now_unix)?;
        let key = s3_keys::workspace_lease(self.keys, workspace);
        let env = seal_envelope(self.keys, LEASE_AAD, &released)?;
        let new_etag = self
            .store
            .put(&key, encode_sealed_json(&env)?, PutCondition::IfMatch(etag))
            .await?;
        assert!(released.holder.is_none());
        assert_eq!(released.epoch, current.epoch + 1);
        Ok((released, new_etag))
    }

    /// Enforce `LEASE_STRICT_GRACE_SECONDS` while offline in `LeaseMode::Strict`.
    pub fn check_strict_grace(
        state: &mut LeaseState,
        workspace: &WorkspaceName,
        now_unix: u64,
    ) -> Result<()> {
        if let LeaseState::OfflineDirty {
            epoch,
            pending_snapshot,
            mode: LeaseMode::Strict,
            offline_since_unix,
            ..
        } = state
        {
            if now_unix.saturating_sub(*offline_since_unix) >= LEASE_STRICT_GRACE_SECONDS {
                let fenced_epoch = *epoch;
                let adopted = *pending_snapshot;
                *state = LeaseState::Fenced {
                    fenced_epoch,
                    winning_epoch: fenced_epoch,
                    quarantine_key: None,
                    adopted_snapshot: adopted,
                };
                return Err(SpaceError::LeaseFenced {
                    workspace: workspace.to_string(),
                    local_epoch: fenced_epoch,
                    remote_epoch: fenced_epoch,
                });
            }
        }
        Ok(())
    }

    /// Attempt to flush a dirty workspace snapshot via `If-Match`.
    ///
    /// If S3 returns `PreconditionFailed` (`HTTP 412`), reads the winning remote lease,
    /// publishes a signed [`QuarantineRecord`] preserving `dirty_snapshot` under
    /// `quarantine/<quarantine_mac>.sealed`, and returns [`FlushOutcome::Fenced`].
    #[allow(clippy::too_many_arguments)]
    pub async fn flush_or_fence(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        workspace: &WorkspaceName,
        holder: IrohEndpointId,
        local_epoch: u64,
        expected_etag: String,
        mode: LeaseMode,
        vcs: VcsMode,
        dirty_snapshot: Blake3Digest,
        now_unix: u64,
    ) -> Result<FlushOutcome> {
        self.verify_acting_grant(grant.as_ref(), now_unix)?;
        let updated = sign_workspace_lease(
            signer,
            self.space_id,
            workspace.clone(),
            Some(holder),
            Some(signer.public_key().clone()),
            local_epoch,
            mode,
            vcs,
            dirty_snapshot,
            now_unix,
            grant.clone(),
        )?;
        verify_workspace_lease(&updated, &self.space_id, self.root_public_key, now_unix)?;
        let key = s3_keys::workspace_lease(self.keys, workspace);
        let env = seal_envelope(self.keys, LEASE_AAD, &updated)?;
        match self
            .store
            .put(
                &key,
                encode_sealed_json(&env)?,
                PutCondition::IfMatch(expected_etag),
            )
            .await
        {
            Ok(new_etag) => Ok(FlushOutcome::Flushed { new_etag }),
            Err(SpaceError::PreconditionFailed { .. }) => {
                let (winning_lease, _) =
                    self.fetch(workspace, now_unix)
                        .await?
                        .ok_or_else(|| SpaceError::NotFound {
                            key: workspace.to_string(),
                        })?;
                if winning_lease.epoch <= local_epoch {
                    return Err(SpaceError::Conflict {
                        reason: format!(
                            "412 Precondition Failed without epoch advance (local={local_epoch}, remote={})",
                            winning_lease.epoch
                        ),
                    });
                }
                let quarantine = sign_quarantine_record(
                    signer,
                    self.space_id,
                    workspace.clone(),
                    local_epoch,
                    winning_lease.epoch,
                    holder,
                    dirty_snapshot,
                    now_unix,
                    grant,
                )?;
                let q_key = s3_keys::quarantine(self.keys, workspace, local_epoch, &holder);
                let q_env = seal_envelope(self.keys, QUARANTINE_AAD, &quarantine)?;
                let _ = self
                    .store
                    .put(
                        &q_key,
                        encode_sealed_json(&q_env)?,
                        PutCondition::Unconditional,
                    )
                    .await?;
                Ok(FlushOutcome::Fenced {
                    quarantine: Box::new(quarantine),
                    quarantine_key: q_key,
                    winning_lease: Box::new(winning_lease),
                })
            }
            Err(e) => Err(e),
        }
    }
}

/// Manager for short-lived `refs/git_lock.sealed` locks with stale TTL recovery (`15 s`).
pub struct GitRefLockManager<'a> {
    space_id: SpaceId,
    root_public_key: &'a HybridSigningPublicKey,
    keys: &'a SpaceDomainKeys,
    store: &'a dyn ObjectStore,
}

impl<'a> GitRefLockManager<'a> {
    /// Construct a Git ref lock manager.
    #[must_use]
    pub const fn new(
        space_id: SpaceId,
        root_public_key: &'a HybridSigningPublicKey,
        keys: &'a SpaceDomainKeys,
        store: &'a dyn ObjectStore,
    ) -> Self {
        Self {
            space_id,
            root_public_key,
            keys,
            store,
        }
    }

    /// Acquire `refs/git_lock.sealed` via `If-None-Match: "*"`, breaking an expired lock
    /// via `If-Match` when `now_unix >= existing.expires_at`.
    pub async fn acquire(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        holder: IrohEndpointId,
        workspace: WorkspaceName,
        now_unix: u64,
    ) -> Result<(GitRefLock, String)> {
        if let Some(g) = grant.as_ref() {
            verify_space_grant(g, &self.space_id, self.root_public_key, now_unix)?;
        }
        let expires_at = now_unix.saturating_add(GIT_LOCK_TTL_SECONDS);
        let lock = sign_git_ref_lock(
            signer,
            self.space_id,
            holder,
            workspace,
            now_unix,
            expires_at,
            grant,
        )?;
        verify_git_ref_lock(&lock, &self.space_id, self.root_public_key, now_unix)?;
        let env = seal_envelope(self.keys, GIT_LOCK_AAD, &lock)?;
        let body = encode_sealed_json(&env)?;
        let key = s3_keys::git_lock();

        match self
            .store
            .put(key, body.clone(), PutCondition::IfNoneMatchStar)
            .await
        {
            Ok(etag) => Ok((lock, etag)),
            Err(SpaceError::AlreadyExists { .. } | SpaceError::PreconditionFailed { .. }) => {
                // Check whether the existing lock is stale past GIT_LOCK_TTL_SECONDS.
                let Some(existing_obj) = self.store.get(key).await? else {
                    return Err(SpaceError::Conflict {
                        reason: "refs/git_lock.sealed contended".into(),
                    });
                };
                let existing_env = decode_sealed_json(&existing_obj.bytes)?;
                let existing: GitRefLock = open_envelope(self.keys, GIT_LOCK_AAD, &existing_env)?;
                // Stale lock recovery verifies signature authority at `existing.acquired_at`
                // while rejecting forged/unauthorized locks.
                verify_git_ref_lock(
                    &existing,
                    &self.space_id,
                    self.root_public_key,
                    existing.acquired_at,
                )?;
                if now_unix < existing.expires_at {
                    return Err(SpaceError::Conflict {
                        reason: format!(
                            "refs/git_lock.sealed held by {} until {}",
                            existing.holder, existing.expires_at
                        ),
                    });
                }
                let etag = self
                    .store
                    .put(key, body, PutCondition::IfMatch(existing_obj.etag))
                    .await?;
                Ok((lock, etag))
            }
            Err(e) => Err(e),
        }
    }

    /// Release `refs/git_lock.sealed`.
    pub async fn release(&self) -> Result<()> {
        self.store.delete(s3_keys::git_lock()).await
    }
}

/// Offline Git ref transition recorded while partitioned from S3.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfflineGitRefTransition {
    /// Full Git ref name (e.g. `"refs/heads/main"`).
    pub ref_name: String,
    /// Previous target OID (`None` when newly created).
    pub old_oid: Option<String>,
    /// New target OID produced offline.
    pub new_oid: String,
}

/// Outcome of replaying one [`OfflineGitRefTransition`] against current remote refs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefReplayOutcome {
    /// Fast-forward / clean CAS update onto `ref_name`.
    Updated {
        /// Canonical ref updated.
        ref_name: String,
        /// Applied OID.
        oid: String,
    },
    /// Remote `ref_name` moved away from `old_oid`; preserved locally at a diverged ref.
    Diverged {
        /// Original canonical ref left untouched.
        original_ref: String,
        /// Diverged ref path `refs/heads/space-diverged/<branch>-<endpoint_short>`.
        diverged_ref: String,
        /// Preserved offline OID.
        oid: String,
    },
}

/// Replay offline Git ref transitions against `remote_refs` via compare-and-swap,
/// preserving divergent commits at `refs/heads/space-diverged/<branch>-<endpoint_short>`.
#[must_use]
pub fn replay_offline_git_refs(
    remote_refs: &mut BTreeMap<String, String>,
    transitions: &[OfflineGitRefTransition],
    endpoint_id: &IrohEndpointId,
) -> Vec<RefReplayOutcome> {
    let short = endpoint_id.short_hex();
    let mut outcomes = Vec::with_capacity(transitions.len());
    for tx in transitions {
        let current = remote_refs.get(&tx.ref_name).cloned();
        if current == tx.old_oid {
            remote_refs.insert(tx.ref_name.clone(), tx.new_oid.clone());
            outcomes.push(RefReplayOutcome::Updated {
                ref_name: tx.ref_name.clone(),
                oid: tx.new_oid.clone(),
            });
        } else {
            let branch = tx
                .ref_name
                .strip_prefix("refs/heads/")
                .unwrap_or(&tx.ref_name);
            let diverged_ref = format!("refs/heads/space-diverged/{branch}-{short}");
            remote_refs.insert(diverged_ref.clone(), tx.new_oid.clone());
            outcomes.push(RefReplayOutcome::Diverged {
                original_ref: tx.ref_name.clone(),
                diverged_ref,
                oid: tx.new_oid.clone(),
            });
        }
    }
    outcomes
}
