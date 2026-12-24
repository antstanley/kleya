//! Monotonic epoch workspace lease fencing, quarantine publication, and Git ref lock/journal.

use crate::{
    access::KnownAccess,
    authority::{open_record, put_record, seal_record, AcceptedLease, RecordAuthority},
    crypto::{
        hybrid::HybridSigningKeyPair,
        kdf::s3_keys,
        records::{
            sign_git_ref_lock, sign_quarantine_record, sign_workspace_lease, verify_git_ref_lock,
            verify_quarantine_record, verify_workspace_lease,
        },
    },
    error::{RecordTimeReason, Result, SpaceError},
    limits::{
        FLUSH_COMMIT_SECONDS_MAX, GC_RETENTION_SECONDS, GIT_LOCK_TTL_SECONDS,
        LEASE_STRICT_GRACE_SECONDS,
    },
    model::{
        Blake3Digest, GitRefLock, IrohEndpointId, LeaseMark, LeaseMode, QuarantineRecord,
        SpaceGrant, VcsMode, WorkspaceLease, WorkspaceName,
    },
    ports::{LeaseMarkStore, ObjectStore, PutCondition, StoredRecord},
    record_time::StoreTime,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

mod held;

pub use held::HeldLease;
use held::OwnLease;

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
    /// The stored lease names the new snapshot. The caller confirms the commit, and saves the
    /// mark only then.
    Flushed {
        /// Lease now stored, which the next flush replaces.
        lease: Box<AcceptedLease>,
    },
    /// Nothing was written, because an earlier update by this daemon had taken effect without
    /// its knowledge, or an earlier [`WorkspaceLeaseManager::reattach`], whose lease has a newer
    /// epoch. The next attempt replaces that lease.
    OwnUpdate {
        /// Lease now stored.
        lease: Box<AcceptedLease>,
    },
    /// Nothing was written, because an earlier release by this daemon had taken effect without
    /// its knowledge. The next attempt needs [`WorkspaceLeaseManager::reattach`] first.
    OwnRelease {
        /// Lease now stored, without a holder.
        lease: Box<AcceptedLease>,
    },
    /// Nothing was written, because someone else has taken the workspace. Its edits here belong
    /// in a quarantine, see [`WorkspaceLeaseManager::publish_quarantine`].
    Taken {
        /// Winning lease, which has a newer epoch than the held one.
        winning_lease: Box<AcceptedLease>,
    },
}

/// The stored lease of a workspace, seen from the host that holds or held it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CurrentLease {
    /// This host stored it last, to hold the workspace or to release it. It is the one that the
    /// next lease of this host replaces.
    Own(AcceptedLease),
    /// This host stored it last, to hold the workspace, but too late or after its access had
    /// ended. No other host accepts it, and parts of its snapshot may have been deleted before
    /// it was stored. So the next lease must name a new snapshot.
    OwnRefused(AcceptedLease),
    /// Someone else has taken the workspace, with a newer epoch.
    Taken(AcceptedLease),
}

/// When one attempt to flush a workspace began, by the store's time.
///
/// Everything the attempt uploads is stored after this moment. As long as the lease names it
/// within `FLUSH_COMMIT_SECONDS_MAX`, garbage collection still counts it as recent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlushStart {
    workspace: WorkspaceName,
    at: StoreTime,
}

impl FlushStart {
    /// Begin an attempt. Call this before the first upload.
    ///
    /// Fails with `AccessChanged` if `access` is no longer what the store has.
    pub async fn sample(
        store: &dyn ObjectStore,
        access: &KnownAccess,
        workspace: &WorkspaceName,
    ) -> Result<Self> {
        Ok(Self {
            workspace: workspace.clone(),
            at: StoreTime::sample(store, access).await?,
        })
    }

    /// Fail with `FlushIncomplete` if too much time has passed at `now` to commit.
    fn check(&self, now: StoreTime) -> Result<()> {
        let elapsed = now.unix().saturating_sub(self.at.unix());
        const { assert!(FLUSH_COMMIT_SECONDS_MAX < GC_RETENTION_SECONDS) };
        if elapsed > FLUSH_COMMIT_SECONDS_MAX {
            return Err(self.incomplete(format!(
                "it took {elapsed} s, longer than {FLUSH_COMMIT_SECONDS_MAX} s"
            )));
        }
        Ok(())
    }

    fn incomplete(&self, reason: String) -> SpaceError {
        SpaceError::FlushIncomplete {
            workspace: self.workspace.clone(),
            reason,
        }
    }
}

/// How the stored lease relates to the one this daemon holds.
enum StoredLease {
    /// The object this daemon wrote or read last.
    Held,
    /// This daemon's lease of the same epoch, but another object than the one it knows. Or the
    /// one with which it took the workspace back after its own release of the held lease.
    OwnUpdate(AcceptedLease),
    /// A release of the held lease, signed by this daemon.
    OwnRelease(AcceptedLease),
    /// Any other acceptable lease that is newer than the held one.
    Other(AcceptedLease),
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
    /// Mode that flushes record in place of the held lease's own.
    flush_mode: Option<LeaseMode>,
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
            flush_mode: None,
        }
    }

    /// Record `mode` in the leases that flushes write from now on.
    #[must_use]
    pub const fn recording_mode(mut self, mode: LeaseMode) -> Self {
        self.flush_mode = Some(mode);
        self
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
    /// A missing or older lease fails here. An update by this host whose answer was lost is
    /// returned in place of `held`, because its `ETag` is the one to replace. It has a newer
    /// epoch if it is the end of an unanswered [`WorkspaceLeaseManager::reattach`]. Its mark is not
    /// saved: nothing has confirmed yet that its snapshot will last. Any other newer lease is
    /// dealt with by the flush, so `held` is returned.
    pub async fn check_held(&self, held: &HeldLease) -> Result<AcceptedLease> {
        match self.compare_with_held(held).await?.0 {
            StoredLease::OwnUpdate(own) => {
                assert_eq!(own.lease().holder, held.lease().holder);
                assert!(own.lease().epoch >= held.lease().epoch);
                Ok(own)
            }
            StoredLease::Held | StoredLease::OwnRelease(_) | StoredLease::Other(_) => {
                Ok(held.accepted().clone())
            }
        }
    }

    /// Find out who has stored the current lease of the workspace of `held`.
    ///
    /// Fails if it is missing, refused, older than what this host knows, or of the same epoch as
    /// `held` although this host has not stored it.
    pub async fn current(&self, held: &HeldLease) -> Result<CurrentLease> {
        let (found, is_refused) = self.compare_with_held(held).await?;
        match found {
            StoredLease::Held if is_refused => {
                Ok(CurrentLease::OwnRefused(held.accepted().clone()))
            }
            StoredLease::Held => Ok(CurrentLease::Own(held.accepted().clone())),
            StoredLease::OwnUpdate(own) if is_refused => Ok(CurrentLease::OwnRefused(own)),
            // A release keeps the snapshot of the lease before it, which was complete.
            StoredLease::OwnUpdate(own) | StoredLease::OwnRelease(own) => {
                Ok(CurrentLease::Own(own))
            }
            StoredLease::Other(other) => {
                assert_eq!(other.lease().workspace, held.lease().workspace);
                newer_lease(held.lease(), other).map(CurrentLease::Taken)
            }
        }
    }

    /// Read the stored lease and compare it with `held`. Also returns whether other hosts refuse
    /// it for the time at which it was stored.
    ///
    /// Only this host has had the keys noted in `held`, so a lease that one of them signed is
    /// recognised by the key and not judged by its storage time: an update that reached the store
    /// too late for other readers is still the one the next flush must replace.
    async fn compare_with_held(&self, held: &HeldLease) -> Result<(StoredLease, bool)> {
        let workspace = &held.lease().workspace;
        let key = s3_keys::workspace_lease(self.authority.keys, workspace);
        // Read the mark first, as `fetch` does.
        let known = self.marks.mark(workspace)?;
        let newest = newest_mark(known, held.accepted().mark());
        let stored = self.store.get_record(&key).await?;
        let judged = stored.as_ref().map(|it| self.authority.lease(&key, it));
        if let Some(stored) = &stored {
            let is_refused = matches!(judged, Some(Err(SpaceError::RecordTimeRejected { .. })));
            if stored.etag == held.accepted().etag() {
                return Ok((StoredLease::Held, is_refused));
            }
            if let Some(own) = self.own_lease(&key, stored, held, &newest) {
                return Ok((own, is_refused));
            }
        }
        let accepted = self
            .authority
            .check_mark(workspace, judged.transpose()?, Some(newest))?;
        let other = accepted.ok_or_else(|| SpaceError::NotFound { key })?;
        // A lease of the same epoch is a conflict, which must not raise this host's mark.
        if other.lease().epoch > held.lease().epoch {
            self.marks.save(workspace, other.mark())?;
        }
        Ok((StoredLease::Other(other), false))
    }

    /// Recognise a lease that this host stored without learning that it had succeeded.
    ///
    /// It must follow `newest`, or else it was put back after this host had accepted a newer one.
    fn own_lease(
        &self,
        key: &str,
        stored: &StoredRecord,
        held: &HeldLease,
        newest: &LeaseMark,
    ) -> Option<StoredLease> {
        let lease: WorkspaceLease =
            open_record(self.authority.keys, key, LEASE_AAD, &stored.bytes).ok()?;
        let own = held.recognise(&lease)?;
        if !LeaseMark::of(&lease).passes(newest) {
            return None;
        }
        let signed_at = StoreTime::of_own_record(lease.updated_at).record_time(key);
        let authority = &self.authority;
        let (id, root) = (&authority.space_id, authority.root_public_key);
        verify_workspace_lease(&lease, id, root, authority.revocations(), &signed_at).ok()?;
        let lease = AcceptedLease::written(lease, stored.etag.clone());
        Some(match own {
            OwnLease::Update => StoredLease::OwnUpdate(lease),
            OwnLease::Release => StoredLease::OwnRelease(lease),
        })
    }

    /// Save the mark of a lease this host has just stored.
    ///
    /// Creating, attaching and releasing do this themselves. After a flush the caller does it
    /// once [`WorkspaceLeaseManager::confirm`] has succeeded, so that the mark never names a
    /// snapshot that might not last.
    pub fn save_mark(&self, written: &AcceptedLease) {
        let workspace = &written.lease().workspace;
        if let Err(err) = self.marks.save(workspace, written.mark()) {
            // The lease is stored, so failing now would misreport it. The next read saves it.
            tracing::warn!(error = %err, workspace = %workspace, "lease mark not saved");
        }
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
        let time = StoreTime::sample(self.store, self.authority.access).await?;
        let written = self.publish_at(time, draft, replaced, condition).await?;
        self.save_mark(&written);
        Ok(written)
    }

    /// Sign and store a lease dated by `time`, which was sampled just before.
    async fn publish_at(
        &self,
        time: StoreTime,
        draft: LeaseDraft<'_>,
        replaced: Option<&WorkspaceLease>,
        condition: PutCondition,
    ) -> Result<AcceptedLease> {
        let key = s3_keys::workspace_lease(self.authority.keys, draft.workspace);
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
            self.authority.revocations(),
            &time.record_time(&key),
        )?;
        assert!(replaced.is_none_or(|old| lease.updated_at > old.updated_at));
        let body = seal_record(self.authority.keys, LEASE_AAD, &lease)?;
        let etag = put_record(self.store, &key, body, condition).await?;
        Ok(AcceptedLease::written(lease, etag))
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

    /// Take a workspace again whose stored lease, `own`, this host has stored itself: to release
    /// it, or under a key that is gone. The snapshot stays the same.
    ///
    /// The caller has noted the next epoch with the key of `signer`. `holder` is this host's
    /// endpoint now, which may have changed as well. Fails if anyone has replaced `own` in the
    /// meantime.
    ///
    /// The mark is not saved, because `own` may name a snapshot that was never confirmed. The
    /// caller saves it if the snapshot was.
    pub async fn reattach(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        own: &AcceptedLease,
        holder: IrohEndpointId,
    ) -> Result<AcceptedLease> {
        let current = own.lease();
        let draft = LeaseDraft {
            signer,
            grant,
            workspace: &current.workspace,
            holder: Some(holder),
            epoch: next_epoch(current.epoch)?,
            mode: current.mode,
            vcs: current.vcs,
            root_snapshot: current.root_snapshot,
        };
        let condition = PutCondition::IfMatch(own.etag().to_owned());
        let time = StoreTime::sample(self.store, self.authority.access).await?;
        let next = self
            .publish_at(time, draft, Some(current), condition)
            .await?;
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
    /// Fails with `FlushIncomplete` and writes nothing if the attempt has taken longer than
    /// `FLUSH_COMMIT_SECONDS_MAX` since `start`.
    ///
    /// If S3 returns `PreconditionFailed` (`HTTP 412`), reads the stored lease. One that this
    /// host wrote itself is reported and does not fence. Any other lease with a higher epoch is
    /// returned as [`FlushOutcome::Taken`]. If the stored lease is missing, refused, or does not
    /// pass this host's mark, no newer lease has won: the flush fails and writes nothing.
    pub async fn flush(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        held: &HeldLease,
        dirty_snapshot: Blake3Digest,
        start: &FlushStart,
    ) -> Result<FlushOutcome> {
        let current = held.lease();
        assert_eq!(start.workspace, current.workspace);
        let workspace = &current.workspace;
        let holder = current.holder.ok_or_else(|| SpaceError::Validation {
            reason: format!("workspace '{workspace}' has no lease holder to flush for"),
        })?;
        let draft = LeaseDraft {
            signer,
            grant,
            workspace,
            holder: Some(holder),
            epoch: current.epoch,
            mode: self.flush_mode.unwrap_or(current.mode),
            vcs: current.vcs,
            root_snapshot: dirty_snapshot,
        };
        let condition = PutCondition::IfMatch(held.accepted().etag().to_owned());
        let time = StoreTime::sample(self.store, self.authority.access).await?;
        start.check(time)?;
        let written = self.publish_at(time, draft, Some(current), condition);
        match written.await {
            Ok(lease) => {
                assert_eq!(lease.lease().epoch, current.epoch);
                return Ok(FlushOutcome::Flushed {
                    lease: Box::new(lease),
                });
            }
            Err(SpaceError::PreconditionFailed { .. }) => {}
            Err(e) => return Err(e),
        }
        let winning = match self.compare_with_held(held).await?.0 {
            StoredLease::OwnUpdate(own) => return Ok(own_update(own, dirty_snapshot)),
            StoredLease::OwnRelease(own) => {
                return Ok(FlushOutcome::OwnRelease {
                    lease: Box::new(own),
                });
            }
            StoredLease::Held => {
                return Err(SpaceError::PreconditionFailed {
                    key: s3_keys::workspace_lease(self.authority.keys, workspace),
                });
            }
            StoredLease::Other(other) => newer_lease(current, other)?,
        };
        Ok(FlushOutcome::Taken {
            winning_lease: Box::new(winning),
        })
    }

    /// Store a signed [`QuarantineRecord`] that preserves `orphaned_snapshot`, which this host
    /// has uploaded since `start`, and return the record. The caller confirms it like a commit.
    pub async fn publish_quarantine(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        fenced: &WorkspaceLease,
        winning: &AcceptedLease,
        orphaned_snapshot: Blake3Digest,
        start: &FlushStart,
    ) -> Result<QuarantineRecord> {
        let workspace = &fenced.workspace;
        let holder = fenced.holder.ok_or_else(|| SpaceError::Validation {
            reason: format!("workspace '{workspace}' has no lease holder to quarantine for"),
        })?;
        let key = s3_keys::quarantine(self.authority.keys, workspace, fenced.epoch, &holder);
        let time = StoreTime::sample(self.store, self.authority.access).await?;
        start.check(time)?;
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
            self.authority.revocations(),
            &time.record_time(&key),
        )?;
        let body = seal_record(self.authority.keys, QUARANTINE_AAD, &quarantine)?;
        put_record(self.store, &key, body, PutCondition::Unconditional).await?;
        assert!(quarantine.winning_epoch > quarantine.fenced_epoch);
        Ok(quarantine)
    }

    /// Check that a record dated `record_time`, just stored to name the snapshot of the attempt
    /// that began at `start`, will keep that snapshot: the store received it in time, and every
    /// object in `uploaded` still exists.
    ///
    /// A failure, whatever its cause, means that the attempt has to be repeated.
    pub async fn confirm(
        &self,
        start: &FlushStart,
        record_time: u64,
        uploaded: &[String],
    ) -> Result<()> {
        assert_ne!(uploaded, [""; 0], "a flush uploads at least its `.snap`");
        let now = StoreTime::sample(self.store, self.authority.access).await?;
        start.check(now)?;
        let key = s3_keys::workspace_lease(self.authority.keys, &start.workspace);
        now.record_time(&key).check_record(record_time)?;
        for object in uploaded {
            let first_byte = self.store.get_range(object, 0, 0).await?;
            if first_byte.is_none_or(|bytes| bytes.is_empty()) {
                return Err(start.incomplete(format!("'{object}' is gone from the store")));
            }
        }
        Ok(())
    }
}

/// Outcome of finding an earlier update by this daemon in place of the held lease.
fn own_update(own: AcceptedLease, dirty_snapshot: Blake3Digest) -> FlushOutcome {
    let lease = Box::new(own);
    if lease.lease().root_snapshot == dirty_snapshot {
        FlushOutcome::Flushed { lease }
    } else {
        FlushOutcome::OwnUpdate { lease }
    }
}

/// `other`, if its epoch is newer than that of `held`. A lease of someone else that is not is a
/// conflict, which nobody has won.
fn newer_lease(held: &WorkspaceLease, other: AcceptedLease) -> Result<AcceptedLease> {
    let (local, remote) = (held.epoch, other.lease().epoch);
    if remote > local {
        return Ok(other);
    }
    Err(SpaceError::Conflict {
        reason: format!(
            "412 Precondition Failed without epoch advance (local={local}, remote={remote})"
        ),
    })
}

fn newest_mark(saved: Option<LeaseMark>, held: LeaseMark) -> LeaseMark {
    saved
        .filter(|saved| saved.is_newer_than(&held))
        .unwrap_or(held)
}

fn next_epoch(current: u64) -> Result<u64> {
    current
        .checked_add(1)
        .ok_or_else(|| SpaceError::Validation {
            reason: "workspace lease epoch overflow".into(),
        })
}

/// Validity of the record that releases `refs/git_lock.sealed`, in seconds. A lock must expire
/// after it was acquired, so this is the shortest.
const GIT_LOCK_RELEASED_TTL_SECONDS: u64 = 1;

/// Manager for short-lived `refs/git_lock.sealed` locks with stale TTL recovery (`15 s`).
pub struct GitRefLockManager<'a> {
    authority: RecordAuthority<'a>,
    store: &'a dyn ObjectStore,
}

/// `refs/git_lock.sealed` as its holder stored it last.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldGitLock {
    lock: GitRefLock,
    etag: String,
}

impl HeldGitLock {
    /// Borrow the lock record.
    #[must_use]
    pub const fn lock(&self) -> &GitRefLock {
        &self.lock
    }

    /// `ETag` that the next renewal or the release must match.
    #[must_use]
    pub fn etag(&self) -> &str {
        &self.etag
    }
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
    ) -> Result<HeldGitLock> {
        let sign = |time: StoreTime, not_before: Option<u64>| {
            let grant = grant.clone();
            let ttl = GIT_LOCK_TTL_SECONDS;
            self.sign(signer, grant, holder, workspace, time, not_before, ttl)
        };
        let key = s3_keys::git_lock();
        let (lock, body) = sign(
            StoreTime::sample(self.store, self.authority.access).await?,
            None,
        )?;
        match put_record(self.store, key, body, PutCondition::IfNoneMatchStar).await {
            Ok(etag) => return Ok(HeldGitLock { lock, etag }),
            Err(SpaceError::AlreadyExists { .. } | SpaceError::PreconditionFailed { .. }) => {}
            Err(e) => return Err(e),
        }
        let old = self.replaceable_lock().await?;
        let (lock, body) = sign(
            StoreTime::sample(self.store, self.authority.access).await?,
            old.acquired_at,
        )?;
        let etag = put_record(self.store, key, body, PutCondition::IfMatch(old.etag)).await?;
        assert_eq!(lock.expires_at - lock.acquired_at, GIT_LOCK_TTL_SECONDS);
        Ok(HeldGitLock { lock, etag })
    }

    /// Hold the lock for another `GIT_LOCK_TTL_SECONDS`. Fails if it has been taken over.
    pub async fn renew(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        held: &HeldGitLock,
    ) -> Result<HeldGitLock> {
        let time = StoreTime::sample(self.store, self.authority.access).await?;
        self.replace_held(signer, grant, held, time, GIT_LOCK_TTL_SECONDS)
            .await
    }

    /// End the lock by storing a record that expires after one second. Fails, and leaves the
    /// successor's lock alone, if it has been taken over.
    ///
    /// A newer access record does not prevent this. The operation that finds one starts again
    /// at once, and would otherwise wait for its own lock.
    pub async fn release(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        held: &HeldGitLock,
    ) -> Result<()> {
        let time = StoreTime::sample_only(self.store, self.authority.access.etag()).await?;
        let released = self
            .replace_held(signer, grant, held, time, GIT_LOCK_RELEASED_TTL_SECONDS)
            .await?;
        assert_eq!(released.lock.expires_at, released.lock.acquired_at + 1);
        Ok(())
    }

    async fn replace_held(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        held: &HeldGitLock,
        time: StoreTime,
        ttl_seconds: u64,
    ) -> Result<HeldGitLock> {
        let old = &held.lock;
        let (holder, not_before) = (old.holder, Some(old.acquired_at));
        let (lock, body) = self.sign(
            signer,
            grant,
            holder,
            &old.workspace,
            time,
            not_before,
            ttl_seconds,
        )?;
        let condition = PutCondition::IfMatch(held.etag.clone());
        match put_record(self.store, s3_keys::git_lock(), body, condition).await {
            Ok(etag) => Ok(HeldGitLock { lock, etag }),
            Err(SpaceError::PreconditionFailed { .. }) => Err(SpaceError::Conflict {
                reason: "refs/git_lock.sealed was lost to another holder".into(),
            }),
            Err(e) => Err(e),
        }
    }

    #[allow(clippy::too_many_arguments)] // One argument per field of the new lock.
    fn sign(
        &self,
        signer: &HybridSigningKeyPair,
        grant: Option<SpaceGrant>,
        holder: IrohEndpointId,
        workspace: &WorkspaceName,
        time: StoreTime,
        not_before: Option<u64>,
        ttl_seconds: u64,
    ) -> Result<(GitRefLock, Vec<u8>)> {
        let key = s3_keys::git_lock();
        let acquired_at = time.date_record(key, grant.as_ref(), not_before)?;
        let lock = sign_git_ref_lock(
            signer,
            self.authority.space_id,
            holder,
            workspace.clone(),
            acquired_at,
            acquired_at.saturating_add(ttl_seconds),
            grant,
        )?;
        verify_git_ref_lock(
            &lock,
            &self.authority.space_id,
            self.authority.root_public_key,
            self.authority.revocations(),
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
        let now = StoreTime::sample(self.store, self.authority.access)
            .await?
            .unix();
        let age = now.saturating_sub(stored_at_unix);
        let lock = lock.map(crate::authority::Accepted::into_record);
        let ended = lock.as_ref().is_some_and(|lock| now >= lock.expires_at);
        if age < GIT_LOCK_TTL_SECONDS && !ended {
            let by_age = GIT_LOCK_TTL_SECONDS - age;
            // A lock that was just released ends sooner.
            let ends_in = lock.as_ref().map_or(by_age, |lock| {
                let remaining = lock.expires_at.saturating_sub(now);
                remaining.min(by_age)
            });
            assert!(ends_in > 0);
            let holder = lock.map_or_else(|| "an unverified holder".into(), |l| l.holder.to_hex());
            return Err(SpaceError::Conflict {
                reason: format!(
                    "refs/git_lock.sealed held by {holder} for {age} s; it can be replaced in \
                     {ends_in} s"
                ),
            });
        }
        Ok(ReplaceableLock {
            etag,
            acquired_at: lock.map(|lock| lock.acquired_at),
        })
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
