//! Monotonic epoch workspace lease fencing, quarantine publication, and Git ref lock/journal.

use crate::{
    authority::{put_record, seal_record, AcceptedLease, RecordAuthority},
    crypto::{
        hybrid::HybridSigningKeyPair,
        kdf::s3_keys,
        records::{
            sign_git_ref_lock, sign_quarantine_record, sign_workspace_lease, verify_git_ref_lock,
            verify_quarantine_record, verify_workspace_lease,
        },
    },
    error::{RecordTimeReason, Result, SpaceError},
    limits::{GIT_LOCK_TTL_SECONDS, LEASE_STRICT_GRACE_SECONDS},
    model::{
        Blake3Digest, GitRefLock, IrohEndpointId, LeaseMode, QuarantineRecord, SpaceGrant, VcsMode,
        WorkspaceLease, WorkspaceName,
    },
    ports::{LeaseMarkStore, ObjectStore, PutCondition},
    record_time::StoreTime,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

pub use crate::authority::{GIT_LOCK_AAD, LEASE_AAD, QUARANTINE_AAD};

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
    /// S3 lease updated cleanly at the current epoch.
    Flushed {
        /// Lease now stored, which the next flush replaces.
        lease: Box<AcceptedLease>,
    },
    /// Remote epoch superseded ours; local edits were quarantined and lease is now read-only.
    Fenced {
        /// Published signed quarantine record.
        quarantine: Box<QuarantineRecord>,
        /// Anonymized S3 key of the quarantine record.
        quarantine_key: String,
        /// Winning remote lease.
        winning_lease: Box<AcceptedLease>,
    },
}

/// Coordinates S3 CAS lease creation, attachment, release, strict-grace enforcement,
/// and HTTP `412` split-brain quarantine publication.
///
/// Every lease is dated by the store's time, sampled immediately before it is signed, and every
/// lease that is read must pass this host's mark.
pub struct WorkspaceLeaseManager<'a> {
    authority: RecordAuthority<'a>,
    store: &'a dyn ObjectStore,
    marks: &'a dyn LeaseMarkStore,
}

/// Contents of a lease that is about to be signed; its time is chosen by the manager.
struct LeaseDraft<'d> {
    signer: &'d HybridSigningKeyPair,
    grant: Option<SpaceGrant>,
    workspace: &'d WorkspaceName,
    holder: Option<IrohEndpointId>,
    epoch: u64,
    mode: LeaseMode,
    vcs: VcsMode,
    root_snapshot: Blake3Digest,
}

/// Lease without a holder that an operator publishes to repair a workspace.
pub struct RecoveredLease<'d> {
    /// Workspace to repair.
    pub workspace: &'d WorkspaceName,
    /// Epoch above every known mark.
    pub epoch: u64,
    /// Offline policy to record.
    pub mode: LeaseMode,
    /// VCS mode to record.
    pub vcs: VcsMode,
    /// Snapshot to restore.
    pub root_snapshot: Blake3Digest,
    /// Stored lease being replaced, if it passed the rules for stored records.
    pub replaced: Option<&'d WorkspaceLease>,
    /// Condition that ties the write to the object that was examined.
    pub condition: PutCondition,
}

impl<'a> WorkspaceLeaseManager<'a> {
    /// Construct a lease manager from what judges stored records, the store, and the marks.
    #[must_use]
    pub const fn new(
        authority: RecordAuthority<'a>,
        store: &'a dyn ObjectStore,
        marks: &'a dyn LeaseMarkStore,
    ) -> Self {
        Self {
            authority,
            store,
            marks,
        }
    }

    /// Fetch the current [`WorkspaceLease`], judge it by its storage time and this host's mark,
    /// and save its mark before returning it.
    ///
    /// The holder's grant may have expired since the lease was stored, so workspaces remain
    /// recoverable via `attach` / `--takeover` after a prior node's `SpaceGrant` has lapsed.
    pub async fn fetch(&self, workspace: &WorkspaceName) -> Result<Option<AcceptedLease>> {
        let key = s3_keys::workspace_lease(self.authority.keys, workspace);
        // Read the mark first: a lease that is stored and marked while this read is under way
        // must not make the one that was current when it began look like an older one.
        let mark = self.marks.mark(workspace)?;
        let found = match self.store.get_record(&key).await? {
            Some(stored) => Some(self.authority.lease(&key, &stored)?),
            None => None,
        };
        let accepted = self.authority.check_mark(workspace, found, mark)?;
        if let Some(lease) = &accepted {
            assert_eq!(lease.lease().workspace, *workspace);
            self.marks.save(workspace, lease.mark())?;
        }
        Ok(accepted)
    }

    /// Check, before a flush uploads anything, that the stored lease is acceptable and is `held`
    /// or a newer one, and return the lease that the flush is to replace.
    ///
    /// A missing or older lease fails the flush here. One with a higher epoch fences it later, so
    /// `held` is returned. A newer one of the same epoch from the same holder and key is an
    /// earlier flush of this host whose reply was lost: the flush goes on from it, because its
    /// `ETag` is the one to replace.
    pub async fn check_held(&self, held: &AcceptedLease) -> Result<AcceptedLease> {
        let ours = held.lease();
        let found = self.fetch(&ours.workspace).await?;
        let found_mark = found.as_ref().map(AcceptedLease::mark);
        let Some(found) = found.filter(|found| found.mark().passes(&held.mark())) else {
            return Err(SpaceError::LeaseRolledBack {
                space: self.authority.space_name.clone(),
                workspace: ours.workspace.clone(),
                found: found_mark.map(Box::new),
                mark: Box::new(held.mark()),
            });
        };
        let stored = found.lease();
        let same_writer =
            stored.holder == ours.holder && stored.signer_public_key == ours.signer_public_key;
        if stored.epoch == ours.epoch && same_writer {
            assert!(stored.updated_at >= ours.updated_at);
            return Ok(found);
        }
        Ok(held.clone())
    }

    async fn fetch_existing(&self, workspace: &WorkspaceName) -> Result<AcceptedLease> {
        self.fetch(workspace)
            .await?
            .ok_or_else(|| SpaceError::NotFound {
                key: workspace.to_string(),
            })
    }

    /// Date, sign and store a lease that replaces `replaced`, then save its mark.
    async fn publish(
        &self,
        draft: LeaseDraft<'_>,
        replaced: Option<&WorkspaceLease>,
        condition: PutCondition,
    ) -> Result<AcceptedLease> {
        let key = s3_keys::workspace_lease(self.authority.keys, draft.workspace);
        let time = StoreTime::sample(self.store).await?;
        let after_replaced = replaced.map(|lease| lease.updated_at.saturating_add(1));
        let updated_at = time.date_record(&key, draft.grant.as_ref(), after_replaced)?;
        let lease = sign_workspace_lease(
            draft.signer,
            self.authority.space_id,
            draft.workspace.clone(),
            draft.holder,
            draft.holder.map(|_| draft.signer.public_key().clone()),
            draft.epoch,
            draft.mode,
            draft.vcs,
            draft.root_snapshot,
            updated_at,
            draft.grant,
        )?;
        verify_workspace_lease(
            &lease,
            &self.authority.space_id,
            self.authority.root_public_key,
            &time.record_time(&key),
        )?;
        assert!(replaced.is_none_or(|old| lease.updated_at > old.updated_at));
        let body = seal_record(self.authority.keys, LEASE_AAD, &lease)?;
        let etag = put_record(self.store, &key, body, condition).await?;
        let written = AcceptedLease::written(lease, etag);
        if let Err(err) = self.marks.save(draft.workspace, written.mark()) {
            // The lease is stored, so failing now would misreport it. The next read saves it.
            tracing::warn!(error = %err, workspace = %draft.workspace, "lease mark not saved");
        }
        Ok(written)
    }

    /// Create the initial lease record at `epoch = 1` using `If-None-Match: "*"`.
    #[allow(clippy::too_many_arguments)] // One argument per field of the new lease.
    pub async fn create_initial(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        workspace: &WorkspaceName,
        holder: Option<IrohEndpointId>,
        mode: LeaseMode,
        vcs: VcsMode,
        initial_snapshot: Blake3Digest,
    ) -> Result<AcceptedLease> {
        if self.fetch(workspace).await?.is_some() {
            return Err(SpaceError::AlreadyExists {
                key: s3_keys::workspace_lease(self.authority.keys, workspace),
            });
        }
        self.marks.ensure_room(workspace)?;
        let draft = LeaseDraft {
            signer,
            grant,
            workspace,
            holder,
            epoch: 1,
            mode,
            vcs,
            root_snapshot: initial_snapshot,
        };
        let created = self
            .publish(draft, None, PutCondition::IfNoneMatchStar)
            .await?;
        assert_eq!(created.lease().epoch, 1);
        Ok(created)
    }

    /// Attach to an existing workspace via `If-Match`, incrementing `epoch` by 1.
    ///
    /// Refuses attachment when currently held by another endpoint unless `takeover` is `true`.
    pub async fn attach(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        workspace: &WorkspaceName,
        holder: IrohEndpointId,
        mode: LeaseMode,
        takeover: bool,
    ) -> Result<AcceptedLease> {
        let accepted = self.fetch_existing(workspace).await?;
        let current = accepted.lease();
        if let Some(existing_holder) = current.holder {
            if existing_holder != holder && !takeover {
                return Err(SpaceError::Conflict {
                    reason: format!(
                        "workspace '{workspace}' is held by {existing_holder} at epoch {}; \
                         pass --takeover to fence",
                        current.epoch
                    ),
                });
            }
        }
        let draft = LeaseDraft {
            signer,
            grant,
            workspace,
            holder: Some(holder),
            epoch: next_epoch(current.epoch)?,
            mode,
            vcs: current.vcs,
            root_snapshot: current.root_snapshot,
        };
        let condition = PutCondition::IfMatch(accepted.etag().to_owned());
        let next = self.publish(draft, Some(current), condition).await?;
        assert_eq!(next.lease().epoch, current.epoch + 1);
        Ok(next)
    }

    /// Release an active workspace lease via `If-Match`, incrementing `epoch` and preserving
    /// `root_snapshot` with `holder = None` (never deleting the lease object).
    pub async fn release(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        workspace: &WorkspaceName,
        expected_holder: IrohEndpointId,
        final_snapshot: Blake3Digest,
    ) -> Result<AcceptedLease> {
        let accepted = self.fetch_existing(workspace).await?;
        let current = accepted.lease();
        if current.holder != Some(expected_holder) {
            return Err(SpaceError::LeaseFenced {
                workspace: workspace.to_string(),
                local_epoch: current.epoch,
                remote_epoch: current.epoch,
            });
        }
        let draft = LeaseDraft {
            signer,
            grant,
            workspace,
            holder: None,
            epoch: next_epoch(current.epoch)?,
            mode: current.mode,
            vcs: current.vcs,
            root_snapshot: final_snapshot,
        };
        let condition = PutCondition::IfMatch(accepted.etag().to_owned());
        let released = self.publish(draft, Some(current), condition).await?;
        assert!(released.lease().holder.is_none());
        assert_eq!(released.lease().epoch, current.epoch + 1);
        Ok(released)
    }

    /// Publish a lease without a holder for a workspace whose stored lease was refused or lost.
    ///
    /// The caller has examined the stored object and the marks; see "Recovery" in
    /// `06-ipc-and-daemon.md`.
    pub async fn publish_recovered(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        recovered: RecoveredLease<'_>,
    ) -> Result<AcceptedLease> {
        let draft = LeaseDraft {
            signer,
            grant,
            workspace: recovered.workspace,
            holder: None,
            epoch: recovered.epoch,
            mode: recovered.mode,
            vcs: recovered.vcs,
            root_snapshot: recovered.root_snapshot,
        };
        let written = self
            .publish(draft, recovered.replaced, recovered.condition)
            .await?;
        assert!(written.lease().holder.is_none());
        assert_eq!(written.lease().epoch, recovered.epoch);
        Ok(written)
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

    /// Replace `held`, the lease this host holds, with one that names `dirty_snapshot`.
    ///
    /// If S3 returns `PreconditionFailed` (`HTTP 412`), reads the winning remote lease,
    /// publishes a signed [`QuarantineRecord`] preserving `dirty_snapshot` under
    /// `quarantine/<quarantine_mac>.sealed`, and returns [`FlushOutcome::Fenced`]. If the stored
    /// lease is missing, refused, or does not pass this host's mark, no newer lease has won: the
    /// flush fails and writes nothing.
    pub async fn flush_or_fence(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        held: &AcceptedLease,
        dirty_snapshot: Blake3Digest,
    ) -> Result<FlushOutcome> {
        let current = held.lease();
        let workspace = &current.workspace;
        let holder = current.holder.ok_or_else(|| SpaceError::Validation {
            reason: format!("workspace '{workspace}' has no lease holder to flush for"),
        })?;
        let draft = LeaseDraft {
            signer,
            grant: grant.clone(),
            workspace,
            holder: Some(holder),
            epoch: current.epoch,
            mode: current.mode,
            vcs: current.vcs,
            root_snapshot: dirty_snapshot,
        };
        let condition = PutCondition::IfMatch(held.etag().to_owned());
        match self.publish(draft, Some(current), condition).await {
            Ok(lease) => {
                assert_eq!(lease.lease().epoch, current.epoch);
                return Ok(FlushOutcome::Flushed {
                    lease: Box::new(lease),
                });
            }
            Err(SpaceError::PreconditionFailed { .. }) => {}
            Err(e) => return Err(e),
        }
        let winning = self.fetch_existing(workspace).await?;
        if winning.lease().epoch <= current.epoch {
            return Err(SpaceError::Conflict {
                reason: format!(
                    "412 Precondition Failed without epoch advance (local={}, remote={})",
                    current.epoch,
                    winning.lease().epoch
                ),
            });
        }
        let (quarantine, quarantine_key) = self
            .publish_quarantine(signer, grant, current, holder, &winning, dirty_snapshot)
            .await?;
        Ok(FlushOutcome::Fenced {
            quarantine: Box::new(quarantine),
            quarantine_key,
            winning_lease: Box::new(winning),
        })
    }

    async fn publish_quarantine(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        fenced: &WorkspaceLease,
        holder: IrohEndpointId,
        winning: &AcceptedLease,
        orphaned_snapshot: Blake3Digest,
    ) -> Result<(QuarantineRecord, String)> {
        let workspace = &fenced.workspace;
        let key = s3_keys::quarantine(self.authority.keys, workspace, fenced.epoch, &holder);
        let time = StoreTime::sample(self.store).await?;
        let created_at = time.date_record(&key, grant.as_ref(), None)?;
        let quarantine = sign_quarantine_record(
            signer,
            self.authority.space_id,
            workspace.clone(),
            fenced.epoch,
            winning.lease().epoch,
            holder,
            orphaned_snapshot,
            created_at,
            grant,
        )?;
        verify_quarantine_record(
            &quarantine,
            &self.authority.space_id,
            self.authority.root_public_key,
            &time.record_time(&key),
        )?;
        let body = seal_record(self.authority.keys, QUARANTINE_AAD, &quarantine)?;
        put_record(self.store, &key, body, PutCondition::Unconditional).await?;
        assert!(quarantine.winning_epoch > quarantine.fenced_epoch);
        Ok((quarantine, key))
    }
}

fn next_epoch(current: u64) -> Result<u64> {
    current
        .checked_add(1)
        .ok_or_else(|| SpaceError::Validation {
            reason: "workspace lease epoch overflow".into(),
        })
}

/// Manager for short-lived `refs/git_lock.sealed` locks with stale TTL recovery (`15 s`).
pub struct GitRefLockManager<'a> {
    authority: RecordAuthority<'a>,
    store: &'a dyn ObjectStore,
}

/// A lock object that may be replaced now.
struct ReplaceableLock {
    etag: String,
    /// `acquired_at` of the old lock, if it passed the rules for stored records.
    acquired_at: Option<u64>,
}

impl<'a> GitRefLockManager<'a> {
    /// Construct a Git ref lock manager.
    #[must_use]
    pub const fn new(authority: RecordAuthority<'a>, store: &'a dyn ObjectStore) -> Self {
        Self { authority, store }
    }

    /// Acquire `refs/git_lock.sealed` via `If-None-Match: "*"`, or replace a lock that has aged
    /// `GIT_LOCK_TTL_SECONDS` in the store, or that says it has ended, via `If-Match`.
    pub async fn acquire(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        holder: IrohEndpointId,
        workspace: &WorkspaceName,
    ) -> Result<(GitRefLock, String)> {
        let sign = |time: StoreTime, not_before: Option<u64>| {
            self.sign(signer, grant.clone(), holder, workspace, time, not_before)
        };
        let key = s3_keys::git_lock();
        let (lock, body) = sign(StoreTime::sample(self.store).await?, None)?;
        match put_record(self.store, key, body, PutCondition::IfNoneMatchStar).await {
            Ok(etag) => return Ok((lock, etag)),
            Err(SpaceError::AlreadyExists { .. } | SpaceError::PreconditionFailed { .. }) => {}
            Err(e) => return Err(e),
        }
        let old = self.replaceable_lock().await?;
        let (lock, body) = sign(StoreTime::sample(self.store).await?, old.acquired_at)?;
        let etag = put_record(self.store, key, body, PutCondition::IfMatch(old.etag)).await?;
        assert_eq!(lock.expires_at - lock.acquired_at, GIT_LOCK_TTL_SECONDS);
        Ok((lock, etag))
    }

    fn sign(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        holder: IrohEndpointId,
        workspace: &WorkspaceName,
        time: StoreTime,
        not_before: Option<u64>,
    ) -> Result<(GitRefLock, Vec<u8>)> {
        let key = s3_keys::git_lock();
        let acquired_at = time.date_record(key, grant.as_ref(), not_before)?;
        let lock = sign_git_ref_lock(
            signer,
            self.authority.space_id,
            holder,
            workspace.clone(),
            acquired_at,
            acquired_at.saturating_add(GIT_LOCK_TTL_SECONDS),
            grant,
        )?;
        verify_git_ref_lock(
            &lock,
            &self.authority.space_id,
            self.authority.root_public_key,
            &time.record_time(key),
        )?;
        let body = seal_record(self.authority.keys, GIT_LOCK_AAD, &lock)?;
        Ok((lock, body))
    }

    /// Read the existing lock and fail with `Conflict` while it still blocks.
    ///
    /// Age is the store's time minus the store's modification time. Nothing inside the lock can
    /// extend it, and a lock that cannot be opened or verified ages in the same way.
    async fn replaceable_lock(&self) -> Result<ReplaceableLock> {
        let key = s3_keys::git_lock();
        let contended = || SpaceError::Conflict {
            reason: "refs/git_lock.sealed contended".into(),
        };
        let (etag, stored_at_unix, lock) = match self.store.get_record(key).await {
            Ok(Some(stored)) => {
                let lock = self.authority.git_lock(&stored).ok();
                (stored.etag, stored.stored_at_unix, lock)
            }
            Ok(None) => return Err(contended()),
            Err(SpaceError::RecordTimeRejected {
                reason: RecordTimeReason::Multipart,
                ..
            }) => {
                let listed = self.store.list(key).await?;
                let meta = listed.into_iter().find(|meta| meta.key == key);
                let meta = meta.ok_or_else(contended)?;
                (meta.etag, meta.stored_at_unix, None)
            }
            Err(e) => return Err(e),
        };
        let now = StoreTime::sample(self.store).await?.unix();
        let age = now.saturating_sub(stored_at_unix);
        let lock = lock.map(crate::authority::Accepted::into_record);
        let ended = lock.as_ref().is_some_and(|lock| now >= lock.expires_at);
        if age < GIT_LOCK_TTL_SECONDS && !ended {
            let holder = lock.map_or_else(|| "an unverified holder".into(), |l| l.holder.to_hex());
            return Err(SpaceError::Conflict {
                reason: format!(
                    "refs/git_lock.sealed held by {holder} for {age} s; it can be replaced \
                     after {GIT_LOCK_TTL_SECONDS} s"
                ),
            });
        }
        Ok(ReplaceableLock {
            etag,
            acquired_at: lock.map(|lock| lock.acquired_at),
        })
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
