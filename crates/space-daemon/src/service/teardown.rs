//! The end of an attachment: unmount, daemon stop, termination signal, and the end of the
//! grant, as "Teardown and grant expiry" in `05-loopback-nfs-and-recovery.md` specifies.

use super::state::{AttachedSpace, DaemonState, GrantEnd, SpaceState, SuspendedSpace};
use super::SpaceDaemon;
use space_core::{
    crypto::s3_keys,
    model::{Blake3Digest, SpaceIpcResponse, WorkspaceName},
    Result, SpaceError,
};
use space_nfs::{
    limits::{NFS_REVOKE_DRAIN_SECONDS, OS_UNMOUNT_TIMEOUT_SECONDS},
    NfsServerHandle,
};
use std::{io, path::Path, time::Duration};
use tokio::time::{timeout, Instant};
use tracing::{info, warn};

const UNMOUNT_LIMIT: Duration = Duration::from_secs(OS_UNMOUNT_TIMEOUT_SECONDS);
const REVOKE_DRAIN: Duration = Duration::from_secs(NFS_REVOKE_DRAIN_SECONDS);

/// How a teardown that was asked for differs from the plain one.
#[derive(Debug, Clone, Copy)]
struct Teardown {
    /// Go on after a step has failed.
    force: bool,
    /// Store nothing and release nothing.
    offline: bool,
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
        let now = self.options.clock.now_unix();
        let mut state = self.state.lock().await;
        let mut ended = None;
        if let SpaceState::Attached(attached) = &mut state.space {
            self.follow(attached).await;
            ended = attached.grant_end(now);
        }
        if let Some(ended) = ended {
            self.drop_keys(&mut state, ended);
            let _ = self.mesh.set_auth(None).await;
            warn!(
                space = %self.options.space,
                reason = %ended.refusal(now),
                "the SpaceGrant has ended; zeroized subkeys, credentials, and commit-signing keys"
            );
        }
        if let SpaceState::Suspended(suspended) = &mut state.space {
            if !suspended.local.store.is_locked() {
                self.finish_suspension(suspended).await;
            }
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
        self.forget_shared_keys();
        self.replace_encapsulation_key();
        // The fields that are not named hold keys, or what was read with them, and are dropped.
        let AttachedSpace {
            config,
            nfs,
            local,
            mountpoint,
            mut leases,
            ..
        } = *attached;
        for lease in leases.values_mut() {
            lease.commit_signer = None;
        }
        state.space = SpaceState::Suspended(Box::new(SuspendedSpace {
            config,
            ended,
            mountpoint,
            local,
            leases,
            nfs,
            still_mounted: false,
        }));
    }

    /// Drop the store access, credentials and content that other parts of the daemon hold.
    fn forget_shared_keys(&self) {
        self.access.set_source(None);
        self.hydrator.set_s3(None);
        self.packlet_index.clear();
        self.content.clear();
    }

    /// Unmount a suspended Space and lock its local store.
    async fn finish_suspension(&self, suspended: &mut SuspendedSpace) {
        if let (Some(server), Some(mountpoint)) = (suspended.nfs.take(), &suspended.mountpoint) {
            match self.write_back_and_unmount(mountpoint).await {
                Ok(()) => server.shutdown().await,
                Err(err) => {
                    warn!(error = %err, "forcing the unmount of a Space whose grant has ended");
                    server.revoke().await;
                    suspended.still_mounted = self.force_unmount(mountpoint).await.is_err();
                    // It goes on answering, so that open files fail and do not hang.
                    suspended.nfs = Some(server);
                }
            }
        }
        suspended.local.store.lock();
        info!(
            space = %suspended.config.space_name,
            workspaces = suspended.leases.len(),
            "suspended the Space; attach it again to continue with its local edits"
        );
    }

    pub(super) async fn handle_unmount(
        &self,
        force: bool,
        offline: bool,
    ) -> Result<SpaceIpcResponse> {
        let mut state = self.state.lock().await;
        self.tear_down(&mut state, Teardown { force, offline })
            .await?;
        Ok(SpaceIpcResponse::Ok)
    }

    /// Tear down what is left when the daemon ends, like a forced unmount.
    pub async fn shutdown_cleanup(&self) -> Result<()> {
        let mut state = self.state.lock().await;
        let teardown = Teardown {
            force: true,
            offline: false,
        };
        self.tear_down(&mut state, teardown).await
    }

    async fn tear_down(&self, state: &mut DaemonState, teardown: Teardown) -> Result<()> {
        match &mut state.space {
            SpaceState::Detached => {}
            SpaceState::Attached(attached) => self.close_attached(attached, teardown).await?,
            SpaceState::Suspended(suspended) => self.discard(suspended, teardown).await?,
        }
        self.forget_shared_keys();
        self.mesh.unregister().await;
        state.space = SpaceState::Detached;
        state.ended = true;
        Ok(())
    }

    /// The five steps for a Space with a live grant.
    async fn close_attached(&self, attached: &mut AttachedSpace, teardown: Teardown) -> Result<()> {
        let revoked = self.stop_serving(attached, teardown.force).await?;
        assert!(attached.nfs.is_none());
        if !teardown.offline {
            if let Err(err) = self.store_and_release(attached, teardown.force).await {
                if !teardown.force {
                    return Err(err);
                }
                warn!(error = %err, "the forced teardown goes on without storing every edit");
            }
        }
        match attached.local.store.journal_keys() {
            Ok(waiting) if waiting.is_empty() => {}
            Ok(waiting) => warn!(
                waiting = waiting.len(),
                "unmounting drops commit attestations that were never stored"
            ),
            Err(err) => warn!(error = %err, "journal of commit attestations not readable"),
        }
        attached.local.store.lock();
        if let Some(RevokedServer { server, since }) = revoked {
            tokio::time::sleep_until(since + REVOKE_DRAIN).await;
            server.shutdown().await;
        }
        remove_local_data(&attached.local.dir);
        Ok(())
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
        let Err(err) = self.write_back_and_unmount(mountpoint).await else {
            server.shutdown().await;
            return Ok(None);
        };
        if !force {
            attached.nfs = Some(server);
            return Err(err);
        }
        warn!(error = %err, "forcing the unmount");
        server.revoke().await;
        let since = Instant::now();
        let _ = self.force_unmount(mountpoint).await;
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
        os_mounts.unmount(mountpoint, false, left).await
    }

    /// Have the kernel send what programs have written to `mountpoint`.
    pub(super) async fn write_back(&self, mountpoint: &Path) -> Result<()> {
        let written = timeout(UNMOUNT_LIMIT, self.options.os_mounts.write_back(mountpoint)).await;
        written.map_err(|_| {
            SpaceError::Io(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the mount was not written back within {OS_UNMOUNT_TIMEOUT_SECONDS} s"),
            ))
        })?
    }

    /// Force the unmount, and log if even that fails.
    pub(super) async fn force_unmount(&self, mountpoint: &Path) -> Result<()> {
        let os_mounts = &self.options.os_mounts;
        let forced = os_mounts.unmount(mountpoint, true, UNMOUNT_LIMIT).await;
        if let Err(err) = &forced {
            let mountpoint = mountpoint.display();
            warn!(%mountpoint, error = %err, "the mountpoint could not be force-unmounted");
        }
        forced
    }

    /// Steps 3 and 4: flush every leased workspace, then release what is confirmed.
    ///
    /// Returns the first error. Without `force`, an error in step 3 leaves out step 4.
    async fn store_and_release(&self, attached: &mut AttachedSpace, force: bool) -> Result<()> {
        let mut first_error = self.upload_attestations(attached).await.err();
        let workspaces: Vec<WorkspaceName> = attached.leases.keys().cloned().collect();
        let mut confirmed: Vec<(WorkspaceName, Blake3Digest)> = Vec::new();
        for workspace in workspaces {
            match self.flush_workspace_locked(attached, &workspace).await {
                Ok(snapshot) => confirmed.push((workspace, snapshot)),
                Err(err) => {
                    warn!(%workspace, error = %err, "workspace not flushed");
                    first_error.get_or_insert(err);
                }
            }
        }
        if let Some(err) = first_error.take_if(|_| !force) {
            return Err(err);
        }
        for (workspace, snapshot) in confirmed {
            let released = self.release_flushed(attached, &workspace, snapshot).await;
            if let Err(err) = released {
                warn!(%workspace, error = %err, "workspace not released");
                first_error.get_or_insert(err);
            }
        }
        let peer_key =
            s3_keys::peer_presence(&attached.subkeys.domain_keys, &attached.host_endpoint);
        if let Err(err) = attached.store.delete(&peer_key).await {
            first_error.get_or_insert(err);
        }
        first_error.map_or(Ok(()), Err)
    }

    /// End a suspended Space. Edits that were never flushed are lost, which has to be asked for.
    async fn discard(&self, suspended: &mut SuspendedSpace, teardown: Teardown) -> Result<()> {
        let accepted = teardown.force || teardown.offline;
        if !accepted && !suspended.leases.is_empty() {
            return Err(suspended.refusal(self.options.clock.now_unix()));
        }
        for workspace in suspended.leases.keys() {
            warn!(%workspace, "discarding edits that were not flushed before the grant ended");
        }
        if let Some(mountpoint) = suspended.mountpoint.as_ref() {
            if suspended.still_mounted {
                let _ = self.force_unmount(mountpoint).await;
            }
        }
        if let Some(server) = suspended.nfs.take() {
            server.shutdown().await;
        }
        suspended.local.store.lock();
        remove_local_data(&suspended.local.dir);
        Ok(())
    }
}

pub(super) fn remove_local_data(dir: &Path) {
    if let Err(err) = std::fs::remove_dir_all(dir) {
        warn!(dir = %dir.display(), error = %err, "encrypted local data not removed");
    }
}

fn unmount_timed_out() -> SpaceError {
    SpaceError::Io(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("the mountpoint was not unmounted within {OS_UNMOUNT_TIMEOUT_SECONDS} s"),
    ))
}
