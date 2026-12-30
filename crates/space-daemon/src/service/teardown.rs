//! The end of an attachment: unmount, daemon stop, termination signal, and the end of the
//! grant, as "Teardown and grant expiry" in `05-loopback-nfs-and-recovery.md` specifies.

use super::durable::Durability;
use super::narrow::is_stored;
use super::state::{AttachedSpace, DaemonState, GrantEnd, SpaceState, SuspendedSpace};
use super::{SpaceDaemon, StoreDir};
use crate::{
    limits::EARLY_WRITE_BACK_LEAD_SECONDS, local_copy::keeper::LocalCopy, local_store::LocalStore,
    os_mount::WrittenBack,
};
use space_core::{
    crypto::s3_keys,
    model::{
        Blake3Digest, DurabilityStatus, RefusedWrites, SpaceIpcResponse, WorkspaceFlushState,
        WorkspaceName,
    },
    Result, SpaceError,
};
use space_nfs::{
    limits::{
        NFS_REVOKE_DRAIN_SECONDS, OS_LEFT_UNMOUNT_TIMEOUT_SECONDS, OS_UNMOUNT_TIMEOUT_SECONDS,
    },
    NfsServerHandle, OwnMount, StuckMount,
};
use std::{
    collections::BTreeSet,
    io,
    path::Path,
    sync::{atomic::Ordering, Arc, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::time::{timeout, Instant};
use tracing::{info, warn};

const UNMOUNT_LIMIT: Duration = Duration::from_secs(OS_UNMOUNT_TIMEOUT_SECONDS);
const LEFT_UNMOUNT_LIMIT: Duration = Duration::from_secs(OS_LEFT_UNMOUNT_TIMEOUT_SECONDS);
const REVOKE_DRAIN: Duration = Duration::from_secs(NFS_REVOKE_DRAIN_SECONDS);

/// How a teardown that was asked for differs from the plain one.
#[derive(Debug, Clone, Copy)]
pub(super) struct Teardown {
    /// Go on after a step has failed.
    pub(super) force: bool,
    /// Store nothing and release nothing.
    pub(super) offline: bool,
    /// Delete the local store, whatever is in it.
    pub(super) discard: bool,
}

impl Teardown {
    /// Whether the Space ends although some of its edits are in the local store only.
    pub(super) const fn accepts_unflushed(self) -> bool {
        self.force || self.offline || self.discard
    }
}

/// How step 1 of a Space whose grant has ended went.
#[derive(Debug, Default)]
struct LastWrites {
    /// Whether nothing is mounted any more.
    is_unmounted: bool,
    /// Why some of what programs had written may not have been sent, if that is so.
    lost: Option<String>,
    /// The local copy, whose last passes come next.
    copy: Option<Arc<LocalCopy>>,
}

/// What the user has to know of a Space that has ended here.
struct Ended {
    /// What exists on this host only, if this daemon can tell.
    durability: Option<DurabilityStatus>,
    /// Files that lack a write that the server has refused.
    refused: RefusedWrites,
}

/// Server of a mount that had to be forced.
struct RevokedServer {
    server: NfsServerHandle,
    since: Instant,
}

impl SpaceDaemon {
    /// Take over the access record that was read last, and suspend the Space if its grant has
    /// expired or been revoked.
    ///
    /// The keys are gone at once. The mount follows, and edits stay in the encrypted local store.
    pub async fn evict_ended_grant_if_needed(&self) {
        // Also if no program asks for them any more.
        let now = self.options.clock.now_unix();
        self.content.wipe_expired_creds(now);
        self.end_grant(None).await;
    }

    /// The same for a caller that waits only for so long until the mount is gone. Another call
    /// goes on with it.
    pub(super) async fn end_grant(&self, patience: Option<Duration>) {
        self.drop_ended_grant().await;
        let writing_back = async {
            let alone = self.suspending.lock().await;
            let mut last = self.take_last_writes().await?;
            if let Some(copy) = &last.copy {
                self.contributions.in_use.close().await;
                last.lost = self.end_with_grant(copy).await;
            }
            Some((alone, last))
        };
        let written_back = match patience {
            None => writing_back.await,
            Some(patience) => timeout(patience, writing_back).await.ok().flatten(),
        };
        let Some((_alone, last)) = written_back else {
            return;
        };
        let mut state = self.state.lock().await;
        if let SpaceState::Suspended(suspended) = &mut state.space {
            if suspended.is_ending() {
                self.finish_suspension(suspended, last).await;
            }
        }
    }

    /// Zeroize the keys of a grant that has ended. The rest is left to others.
    pub(super) async fn drop_ended_grant(&self) {
        let now = self.options.clock.now_unix();
        let mut state = self.state.lock().await;
        let mut ended = None;
        if let SpaceState::Attached(attached) = &mut state.space {
            self.follow(attached).await;
            ended = attached.grant_end(now);
        }
        if let Some(ended) = ended {
            self.drop_keys(&mut state, ended);
            self.flushes.stop().await;
            let _ = self.mesh.set_auth(None).await;
            warn!(
                space = %self.options.space,
                reason = %ended.refusal(now),
                "the SpaceGrant has ended; zeroized subkeys, credentials, and commit-signing keys"
            );
        }
    }

    /// Step 1 of a Space whose grant has ended. The state is not locked, so that requests are
    /// answered meanwhile. May be cancelled and begun again, always with the same end.
    ///
    /// `None` if there is nothing to finish. The grant can end just after this has looked, and
    /// whoever finds that out then has to begin with this step.
    async fn take_last_writes(&self) -> Option<LastWrites> {
        let (mountpoint, until) = match &self.state.lock().await.space {
            SpaceState::Suspended(suspended) if suspended.is_ending() => {
                if let Some(copy) = suspended.copy.clone() {
                    return Some(LastWrites {
                        copy: Some(copy),
                        ..LastWrites::default()
                    });
                }
                let mountpoint = suspended.mountpoint.clone();
                let Some(mountpoint) = mountpoint.filter(|_| suspended.nfs.is_some()) else {
                    return Some(LastWrites::default());
                };
                (mountpoint, suspended.writes_until)
            }
            _ => return None,
        };
        self.contributions.in_use.close().await;
        let in_time = || until.saturating_duration_since(Instant::now());
        let too_late = || Some("it took too long".to_owned());
        let mut last = LastWrites::default();
        // macOS says so once it has begun to send. Its unmount then waits for the rest.
        let mut is_sent = cfg!(target_os = "linux");
        match timeout(in_time(), self.write_back_and_note(&mountpoint)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => (is_sent, last.lost) = (false, Some(error.to_string())),
            Err(_) => (is_sent, last.lost) = (false, too_late()),
        }
        let left = in_time();
        if left.is_zero() {
            last.lost = last.lost.or_else(|| too_late().filter(|_| !is_sent));
            return Some(last);
        }
        match self.options.os_mounts.unmount(&mountpoint, left).await {
            Ok(()) => last.is_unmounted = true,
            // All that was written before has been sent.
            Err(SpaceError::Io(err)) if err.kind() == io::ErrorKind::ResourceBusy => {}
            Err(error) if is_sent => warn!(%error, "the Space whose grant has ended stays mounted"),
            Err(error) => last.lost = last.lost.or_else(|| Some(error.to_string())),
        }
        Some(last)
    }

    /// Write back shortly before or after the end of a grant, and remember if the server has
    /// refused something. Linux says so only once, so this goes on if the caller gives up.
    async fn write_back_and_note(&self, mountpoint: &Path) -> Result<()> {
        let os_mounts = Arc::clone(&self.options.os_mounts);
        let has_refused_writes = Arc::clone(&self.has_refused_writes);
        let mountpoint = mountpoint.to_path_buf();
        let writing_back = tokio::spawn(async move {
            if os_mounts.write_back(&mountpoint).await? == WrittenBack::PartlyRefused {
                warn!("some of what programs have written to the Space was refused");
                has_refused_writes.store(true, Ordering::SeqCst);
            }
            Ok(())
        });
        let written = writing_back.await;
        written.map_err(|err| SpaceError::Io(io::Error::other(err)))?
    }

    /// Have the kernel send what programs have written if the grant ends soon, so that less is
    /// left to do then.
    pub async fn write_back_before_expiry(&self) {
        let now = self.options.clock.now_unix();
        let ends_later = |end: u64| now.saturating_add(EARLY_WRITE_BACK_LEAD_SECONDS) < end;
        let mountpoint = match &self.state.lock().await.space {
            SpaceState::Attached(space) if ends_later(space.grant.expires_at) => {
                // Refused under a grant that was replaced in time.
                self.has_refused_writes.store(false, Ordering::SeqCst);
                None
            }
            SpaceState::Attached(space) if space.nfs.is_some() => {
                let mountpoint = space.mountpoint.clone();
                mountpoint.filter(|_| now < space.grant.expires_at)
            }
            _ => None,
        };
        let Some(mountpoint) = mountpoint else { return };
        let limit = Duration::from_secs(EARLY_WRITE_BACK_LEAD_SECONDS);
        match timeout(limit, self.write_back_and_note(&mountpoint)).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => warn!(%error, "the mount was not written back before the grant ends"),
            Err(_) => warn!("the mount was not written back before the grant ends"),
        }
    }

    /// Turn an attached Space into a suspended one. Every key but that of the local store is
    /// zeroized here, before anything that takes time.
    fn drop_keys(&self, state: &mut DaemonState, ended: GrantEnd) {
        let attached = match std::mem::take(&mut state.space) {
            SpaceState::Attached(attached) => attached,
            other => {
                state.space = other;
                return;
            }
        };
        let settled = attached.left_out_and_stored().unwrap_or_default();
        attached.vfs.flights().close();
        let copy = attached.live_copy().cloned();
        if let Some(copy) = &copy {
            copy.suspend();
        }
        if let Some(server) = &attached.nfs {
            server.refuse_reads();
        }
        self.forget_shared_keys();
        self.replace_encapsulation_key();
        // The fields that are not named hold keys, or what was read with them, and are dropped.
        let AttachedSpace {
            config,
            nfs,
            local,
            mountpoint,
            lease_mode,
            mut leases,
            fenced,
            ignore,
            vfs,
            ..
        } = *attached;
        for lease in leases.values_mut() {
            lease.commit_signer = None;
        }
        state.space = SpaceState::Suspended(Box::new(SuspendedSpace {
            config,
            ended,
            mountpoint,
            lease_mode,
            local,
            leases,
            fenced,
            ignore,
            vfs: Some(vfs),
            durability: None,
            nfs,
            still_mounted: false,
            settled: settled.into_iter().collect(),
            copy,
            writes_until: Instant::now() + self.options.last_write_back_timeout,
            refused: RefusedWrites::default(),
        }));
    }

    /// Drop the store access, credentials and content that other parts of the daemon hold.
    fn forget_shared_keys(&self) {
        self.claims.set_source(None);
        self.names.set_source(None);
        self.access.set_source(None);
        self.peers.set_source(None);
        self.hydrator.set_s3(None);
        self.packlet_index.clear();
        self.content.clear();
    }

    /// Close the server of a suspended Space and lock its local store. Force the unmount if step 1
    /// has failed.
    async fn finish_suspension(&self, suspended: &mut SuspendedSpace, last: LastWrites) {
        if let (Some(server), Some(mountpoint)) = (suspended.nfs.take(), &suspended.mountpoint) {
            if last.is_unmounted {
                server.shutdown().await;
            } else {
                warn!("forcing the unmount of a Space whose grant has ended");
                server.revoke().await;
                let forced = self.force_unmount(mountpoint, Some(&server)).await;
                suspended.still_mounted = forced.is_err();
                // It goes on answering, so that open files fail and do not hang.
                suspended.nfs = Some(server);
            }
            let is_refused = self.has_refused_writes.swap(false, Ordering::SeqCst);
            let refused = is_refused.then(|| "the Space has refused some of it".to_owned());
            if let Some(why) = refused.or(last.lost.clone()) {
                self.note_lost_writes(mountpoint, &why);
            }
        }
        if let (Some(copy), Some(why)) = (&suspended.copy, &last.lost) {
            warn!(path = %copy.path().display(), %why, "files of the local copy stay");
        }
        if let Some(vfs) = suspended.vfs.take() {
            suspended.refused = vfs.refused_writes();
            // Programs may have written since the grant ended.
            let local = &suspended.local;
            let is_settled =
                |workspace: &WorkspaceName| is_stored(local, workspace).unwrap_or(false);
            suspended.settled.retain(is_settled);
            let (leases, fenced) = (&suspended.leases, &suspended.fenced);
            let reports = self.shared_reports();
            let held = (leases, &suspended.settled);
            let read = Durability::read(&vfs, held, fenced, &reports, |_, _| {
                WorkspaceFlushState::Suspended
            });
            suspended.durability = logged(read);
        }
        // Also if the mount could not be removed: programs cannot use it any more, and nobody may
        // ever attach the Space here again.
        self.host_files.give_up(suspended.config.space_id, None);
        if let Err(err) = suspended.local.seal() {
            warn!(error = %err, "the local store stays marked as having unflushed edits");
        }
        if self.has_copy_files() {
            suspended.local.note_unflushed();
        }
        info!(
            space = %suspended.config.space_name,
            workspaces = suspended.leases.len(),
            "suspended the Space; attach it again to continue with its local edits"
        );
    }

    /// Tell the user that something is missing. The kernel does not say what.
    fn note_lost_writes(&self, mountpoint: &Path, why: &str) {
        let lost = format!(
            "not all that programs had written to '{}' was stored when the grant ended: {why}; \
             check the files that were written last",
            mountpoint.display()
        );
        warn!("{lost}");
        *self.noted_lost_writes() = Some(lost);
    }

    pub(super) fn noted_lost_writes(&self) -> MutexGuard<'_, Option<String>> {
        let noted = self.lost_writes.lock();
        noted.unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) async fn handle_unmount(&self, teardown: Teardown) -> Result<SpaceIpcResponse> {
        let since = std::time::Instant::now();
        let ended = self.tear_down(teardown, false).await?;
        let host_files_left = self.delete_after_unmount(since).await;
        Ok(SpaceIpcResponse::Unmounted {
            store_retained: self.store_dir.has_store(),
            durability: ended.durability,
            stuck_mount: self.stuck_mount(),
            lost_writes: self.noted_lost_writes().clone(),
            refused_writes: ended.refused.writes,
            refused_writes_left_out: ended.refused.left_out,
            host_files_left,
        })
    }

    /// Tear down what is left when the daemon ends, like a forced unmount.
    pub async fn shutdown_cleanup(&self) -> Result<()> {
        let teardown = Teardown {
            force: true,
            offline: false,
            discard: false,
        };
        // What programs have written before the end of a grant has the time that is left for it.
        self.evict_ended_grant_if_needed().await;
        self.tear_down(teardown, true).await.map(drop)
    }

    /// End the Space on this host. Returns what the user has to know of it.
    ///
    /// While workspaces are flushed, the state is not locked. The grant may end meanwhile. If the
    /// daemon is `exiting`, it ends the Space even if files of a local copy are left.
    async fn tear_down(&self, teardown: Teardown, exiting: bool) -> Result<Ended> {
        let _alone = self.teardown.lock().await;
        let goes_on = teardown.force || teardown.discard;
        self.store_before_unmount(teardown).await?;
        let revoked = {
            let mut state = self.state.lock().await;
            let revoked = match &mut state.space {
                SpaceState::Attached(attached) => {
                    self.stop_serving(attached, teardown.force).await?
                }
                SpaceState::Suspended(_) | SpaceState::Detached => None,
            };
            state.closing = true;
            revoked
        };
        let stored = if teardown.offline {
            Ok(())
        } else {
            let stored = self.store_and_release(goes_on).await;
            self.mesh.send_last_announcements().await;
            stored
        };
        let mut left = Ok(());
        if stored.is_ok() || goes_on {
            self.flushes.stop().await;
            // The state is not locked, because this can take as long as copying in.
            left = self.end_copy(teardown).await;
        }
        let mut state = self.state.lock().await;
        let ended = match (stored, left) {
            (Err(err), _) if !goes_on => Err(err),
            (_, Err(err)) if !exiting => Err(err),
            (stored, left) => {
                for err in [stored, left].into_iter().filter_map(Result::err) {
                    warn!(error = %err, "the teardown goes on without storing every edit");
                }
                self.flushes.stop().await;
                self.end_space(&mut state, teardown, revoked).await
            }
        };
        if ended.is_err() {
            state.closing = false;
            drop(state);
            self.go_on_with_copy().await;
            self.flushes.wanted.notify_one();
        } else {
            // Whoever ends the Space deletes them.
            self.host_files.doom_known();
        }
        ended
    }

    /// Store what can only be stored, or be read, while programs still have the Space. Fails only
    /// if the teardown must not go on. Then nothing has changed for them.
    async fn store_before_unmount(&self, teardown: Teardown) -> Result<()> {
        if teardown.offline {
            self.flushes.stop().await;
        }
        let mut stored = self.store_copy_edits(teardown).await;
        if stored.is_ok() && !teardown.offline {
            stored = self.publish_before_unmount().await;
        }
        let Err(error) = stored else {
            return Ok(());
        };
        self.flushes.wanted.notify_one();
        if !(teardown.force || teardown.discard) {
            self.go_on_with_copy().await;
            return Err(error);
        }
        warn!(%error, "not everything is stored before the unmount");
        Ok(())
    }

    /// Step 5: give up the keys, and delete or keep the local store.
    async fn end_space(
        &self,
        state: &mut DaemonState,
        teardown: Teardown,
        revoked: Option<RevokedServer>,
    ) -> Result<Ended> {
        let durability = match &mut state.space {
            SpaceState::Detached => {
                self.leave_store(teardown).await?;
                None
            }
            SpaceState::Attached(attached) => {
                self.close_attached(attached, teardown, revoked).await?
            }
            SpaceState::Suspended(suspended) => self.close_suspended(suspended, teardown).await?,
        };
        // Also what was refused during the unmount.
        let refused = state.space.refused_writes();
        self.forget_shared_keys();
        self.mesh.unregister().await;
        state.space = SpaceState::Detached;
        state.ended = true;
        Ok(Ended {
            durability: durability.map(|durability| durability.status),
            refused,
        })
    }

    /// End without having had a key for the local store that an earlier run may have left.
    async fn leave_store(&self, teardown: Teardown) -> Result<()> {
        let _placing = self.placing.lock().await;
        if teardown.discard {
            return self.beside(StoreDir::discard).await.map(drop);
        }
        match self.beside(StoreDir::record).await {
            _ if teardown.accepts_unflushed() => Ok(()),
            Ok(Some(record)) if !record.flushed => {
                let now = self.options.clock.now_unix();
                Err(SpaceError::GrantExpired {
                    expires_at: now,
                    now,
                })
            }
            other => other.map(drop),
        }
    }

    /// Close the local store of a Space with a live grant.
    async fn close_attached(
        &self,
        attached: &mut AttachedSpace,
        teardown: Teardown,
        revoked: Option<RevokedServer>,
    ) -> Result<Option<Durability>> {
        assert!(attached.nfs.is_none());
        let durability = match attached.durability(&BTreeSet::new(), &self.shared_reports()) {
            Err(err) if !teardown.accepts_unflushed() => return Err(err),
            read => logged(read),
        };
        attached.vfs.flights().close();
        if let Err(err) = attached.local.seal() {
            warn!(error = %err, "the local store stays marked as having unflushed edits");
        }
        if self.has_copy_files() {
            // They may differ from what the store has.
            attached.local.note_unflushed();
        }
        if let Some(RevokedServer { server, since }) = revoked {
            tokio::time::sleep_until(since + REVOKE_DRAIN).await;
            server.shutdown().await;
        }
        self.keep_or_delete(&attached.local, durability.as_ref(), teardown);
        Ok(durability)
    }

    /// Delete the locked store if nothing in it exists on this host only, or if that was asked
    /// for. Keep it otherwise, also if what is in it could not be read.
    ///
    /// The Space has ended by then, and cannot go on if the deletion fails. The answer to the
    /// teardown then says that there is still a store.
    fn keep_or_delete(
        &self,
        local: &LocalStore,
        durability: Option<&Durability>,
        teardown: Teardown,
    ) {
        assert!(local.store().is_locked());
        // Only the store says which files of a copy that is left are stored.
        let must_retain =
            durability.is_none_or(|durability| durability.must_retain) || self.has_copy_files();
        let path = self.store_dir.path();
        let path = path.display();
        if teardown.discard || !must_retain {
            if let Err(err) = local.delete() {
                warn!(store = %path, error = %err, "the local store was not deleted");
            }
            return;
        }
        local.retain();
        warn!(store = %path, "the local store is kept; mount the Space again to go on with it");
    }

    /// Steps 1 and 2: unmount, and close the server. Without `force`, a failure changes nothing.
    async fn stop_serving(
        &self,
        attached: &mut AttachedSpace,
        force: bool,
    ) -> Result<Option<RevokedServer>> {
        let (Some(server), Some(mountpoint)) = (attached.nfs.take(), &attached.mountpoint) else {
            return Ok(None);
        };
        self.contributions.in_use.close().await;
        let Err(err) = self.write_back_and_unmount(mountpoint).await else {
            server.shutdown().await;
            attached.sync_watch();
            return Ok(None);
        };
        if !force {
            attached.nfs = Some(server);
            self.contributions.begin_mount();
            self.publications.ask();
            return Err(err);
        }
        warn!(error = %err, "forcing the unmount");
        server.revoke().await;
        let since = Instant::now();
        let _ = self.force_unmount(mountpoint, Some(&server)).await;
        attached.sync_watch();
        Ok(Some(RevokedServer { server, since }))
    }

    /// Step 1. Both parts share one limit.
    async fn write_back_and_unmount(&self, mountpoint: &Path) -> Result<()> {
        let deadline = Instant::now() + UNMOUNT_LIMIT;
        self.write_back(mountpoint).await?;
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(unmount_timed_out());
        }
        let os_mounts = &self.options.os_mounts;
        os_mounts.unmount(mountpoint, left).await
    }

    /// Have the kernel send what programs have written to `mountpoint`.
    async fn write_back(&self, mountpoint: &Path) -> Result<()> {
        match self.try_write_back(mountpoint).await? {
            WrittenBack::Stored => Ok(()),
            WrittenBack::PartlyRefused => Err(SpaceError::Io(io::Error::other(
                "the Space has refused some of what programs have written to it, which is not \
                 stored",
            ))),
        }
    }

    /// The same, for a workspace that becomes read-only whatever is refused.
    ///
    /// That may be of another workspace, and the kernel does not send it a second time. So only
    /// what may not have been sent yet is a failure.
    pub(super) async fn try_write_back(&self, mountpoint: &Path) -> Result<WrittenBack> {
        let written = timeout(UNMOUNT_LIMIT, self.options.os_mounts.write_back(mountpoint)).await;
        let written = written.map_err(|_| {
            SpaceError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the mount was not written back within {OS_UNMOUNT_TIMEOUT_SECONDS} s"),
            ))
        })??;
        if written == WrittenBack::PartlyRefused {
            warn!("some of what programs have written to the Space was refused, and is not stored");
        }
        Ok(written)
    }

    /// Have the kernel send what it has cached for the mount, if there is one.
    pub(super) async fn write_back_mounted(&self, mounted_at: Option<&Path>) -> Result<()> {
        match mounted_at {
            Some(mountpoint) => self.write_back(mountpoint).await,
            None => Ok(()),
        }
    }

    /// Remove the mount of `server` by force, or one that an earlier daemon has left if there is
    /// no server. Log if that fails, or if programs can still wait for it.
    pub(super) async fn force_unmount(
        &self,
        mountpoint: &Path,
        server: Option<&NfsServerHandle>,
    ) -> Result<()> {
        let mount = OwnMount {
            space: &self.options.space,
            mountpoint,
            token: server.map(NfsServerHandle::export_token),
        };
        let limit = if server.is_some() {
            UNMOUNT_LIMIT
        } else {
            LEFT_UNMOUNT_LIMIT
        };
        let mountpoint = mountpoint.display();
        let stuck = self.options.os_mounts.force_unmount(mount, limit).await;
        let stuck = stuck.inspect_err(
            |err| warn!(%mountpoint, error = %err, "the mountpoint could not be force-unmounted"),
        )?;
        if let Some(stuck) = stuck {
            warn!("{stuck}");
            let mut noted = self.noted_stuck_mounts();
            noted.retain(StuckMount::is_in_use);
            noted.push(stuck);
        }
        Ok(())
    }

    fn noted_stuck_mounts(&self) -> MutexGuard<'_, Vec<StuckMount>> {
        let noted = self.stuck_mounts.lock();
        noted.unwrap_or_else(PoisonError::into_inner)
    }

    /// What a mount that was removed by force can still make wait, for as long as it does. If
    /// there are several, the oldest, and the next one once that is over.
    pub(super) fn stuck_mount(&self) -> Option<String> {
        let mut noted = self.noted_stuck_mounts();
        noted.retain(StuckMount::is_in_use);
        noted.first().map(ToString::to_string)
    }

    /// Steps 3 and 4: publish shared data, flush every leased workspace, then release what is
    /// confirmed.
    ///
    /// Returns the first error. Unless the teardown `goes_on`, an error in step 3 leaves out
    /// step 4.
    async fn store_and_release(&self, goes_on: bool) -> Result<()> {
        // The note that says so may be deleted with the local store.
        tokio::join!(self.claims.settle(), self.names.settle());
        if let Err(err) = self.leave_left_out().await {
            warn!(error = %err, "workspaces that the grant does not permit are not given up");
        }
        let mut published = self.publish_all_shared().await;
        let (mut first_error, workspaces) = {
            let mut state = self.state.lock().await;
            let SpaceState::Attached(attached) = &mut state.space else {
                return Ok(());
            };
            let stored = self.upload_attestations(attached).await;
            let held: Vec<WorkspaceName> = attached.leases.keys().cloned().collect();
            (stored.err(), held)
        };
        let mut confirmed: Vec<(WorkspaceName, Blake3Digest)> = Vec::new();
        for workspace in workspaces {
            let flushed = match self.flush_workspace(&workspace).await {
                Ok(snapshot) => {
                    let contributed = self.check_contributed(&workspace, false).await;
                    contributed.map(|()| snapshot)
                }
                failed => failed,
            };
            match flushed {
                Ok(snapshot) => confirmed.push((workspace, snapshot)),
                Err(err) => {
                    warn!(%workspace, error = %err, "workspace not flushed");
                    first_error.get_or_insert(err);
                }
            }
        }
        if published.is_ok() {
            // Operations of `jj` follow the workspaces.
            published = self.publish_all_shared().await;
        }
        if let Err(err) = published {
            warn!(error = %err, "the shared data is not published");
            first_error.get_or_insert(err);
        }
        if let Some(err) = first_error.take_if(|_| !goes_on) {
            return Err(err);
        }
        for (workspace, snapshot) in confirmed {
            // A heartbeat may give the workspace up to another host at the same time.
            let _turn = self.flushes.turn(&workspace).await;
            let released = self.release_flushed(&workspace, snapshot).await;
            if let Err(err) = released {
                warn!(%workspace, error = %err, "workspace not released");
                first_error.get_or_insert(err);
            }
        }
        let attached = self.lock_attached().await?;
        let peer_key =
            s3_keys::peer_presence(&attached.subkeys.domain_keys, &attached.host_endpoint);
        if let Err(err) = attached.store.delete(&peer_key).await {
            first_error.get_or_insert(err);
        }
        first_error.map_or(Ok(()), Err)
    }

    /// End a suspended Space. Without a grant nothing of it can be stored, so its edits stay in
    /// the local store, which has to be asked for if there are any.
    async fn close_suspended(
        &self,
        suspended: &mut SuspendedSpace,
        teardown: Teardown,
    ) -> Result<Option<Durability>> {
        let record = self.store_dir.record();
        let is_flushed = matches!(record, Ok(Some(record)) if record.flushed);
        if !is_flushed && !teardown.accepts_unflushed() {
            return Err(suspended.refusal(self.options.clock.now_unix()));
        }
        if suspended.is_ending() {
            let cut_short = LastWrites {
                is_unmounted: false,
                lost: Some("the Space was unmounted before".to_owned()),
                copy: None,
            };
            self.finish_suspension(suspended, cut_short).await;
        } else if let Some(mountpoint) = suspended.mountpoint.as_ref() {
            if suspended.still_mounted {
                let server = suspended.nfs.as_ref();
                let _ = self.force_unmount(mountpoint, server).await;
            }
        }
        if let Some(server) = suspended.nfs.take() {
            server.shutdown().await;
        }
        suspended.local.store().lock();
        let durability = suspended.durability.clone();
        self.keep_or_delete(&suspended.local, durability.as_ref(), teardown);
        Ok(durability)
    }
}

/// What was read, or `None` with a warning.
fn logged(read: Result<Durability>) -> Option<Durability> {
    read.inspect_err(|err| warn!(error = %err, "what exists on this host only is not known"))
        .ok()
}

fn unmount_timed_out() -> SpaceError {
    SpaceError::Io(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("the mountpoint was not unmounted within {OS_UNMOUNT_TIMEOUT_SECONDS} s"),
    ))
}
