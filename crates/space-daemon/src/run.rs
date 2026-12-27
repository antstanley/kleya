//! Lifecycle orchestration for a running `kleya-spaced` instance.

use crate::{
    ipc::{bind_control_listener, ensure_control_socket_path, spawn_ipc_server},
    limits::{EARLY_WRITE_BACK_PAUSE, GRANT_EXPIRY_POLL_INTERVAL},
    local_store::LOCK_FILE,
    service::{DaemonOptions, SpaceDaemon},
};
use kleya_ipc::ensure_private_dir;
use nix::fcntl::{Flock, FlockArg};
use space_core::{Result, SpaceError};
use std::{
    fs::{self, File, OpenOptions},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Handle to a running in-process `kleya-spaced` (used by `main` and integration tests).
pub struct RunningDaemon {
    daemon: Arc<SpaceDaemon>,
    control_socket: PathBuf,
    shutdown: CancellationToken,
    registration_task: JoinHandle<()>,
    ipc_task: JoinHandle<()>,
    expiry_task: JoinHandle<()>,
    access_task: JoinHandle<()>,
    heartbeat_task: JoinHandle<()>,
    flush_task: Option<JoinHandle<()>>,
    copy_task: Option<JoinHandle<()>>,
    follow_task: Option<JoinHandle<()>>,
    share_task: Option<JoinHandle<()>>,
    announced_task: JoinHandle<()>,
    announcing_task: JoinHandle<()>,
    reclaim_task: JoinHandle<()>,
    claims_task: JoinHandle<()>,
    instance_lock: Flock<File>,
}

impl RunningDaemon {
    /// Borrow the underlying [`SpaceDaemon`] service.
    #[must_use]
    pub const fn daemon(&self) -> &Arc<SpaceDaemon> {
        &self.daemon
    }

    /// Path to the bound `0600` control socket (`<run>/caps/spaces/<space>.sock`).
    #[must_use]
    pub fn control_socket(&self) -> &Path {
        &self.control_socket
    }

    /// Cancellation token that terminates the daemon when cancelled.
    #[must_use]
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// Wait until shutdown is requested (e.g. `Unmount` IPC or OS signal) and clean up. Returns
    /// the local store that is left.
    pub async fn wait(self) -> Result<Option<PathBuf>> {
        self.shutdown.cancelled().await;
        self.finish().await
    }

    /// Trigger shutdown immediately, drain tasks, tear down the Space, and zeroize keys. Returns
    /// the local store that is left.
    pub async fn shutdown(self) -> Result<Option<PathBuf>> {
        self.shutdown.cancel();
        self.finish().await
    }

    async fn finish(self) -> Result<Option<PathBuf>> {
        let _ = self.ipc_task.await;
        let _ = self.registration_task.await;
        let _ = self.expiry_task.await;
        let _ = self.access_task.await;
        if let Some(flush_task) = self.flush_task {
            let _ = flush_task.await;
        }
        if let Some(copy_task) = self.copy_task {
            let _ = copy_task.await;
        }
        if let Some(follow_task) = self.follow_task {
            let _ = follow_task.await;
        }
        if let Some(share_task) = self.share_task {
            let _ = share_task.await;
        }
        let _ = self.announced_task.await;
        let _ = self.reclaim_task.await;
        let _ = self.claims_task.await;
        self.daemon.stop_heartbeats();
        let _ = self.heartbeat_task.await;
        if !self.daemon.end_move().await {
            // As in a crash, the next start deletes the unfinished copy. The process ends now, and
            // until then nobody else may use the store.
            self.announcing_task.abort();
            let retained = self.daemon.retained_store();
            std::mem::forget(self.instance_lock);
            return Ok(retained);
        }
        let res = self.daemon.shutdown_cleanup().await;
        // Until then, what the teardown stores is announced as well.
        self.announcing_task.abort();
        let retained = self.daemon.retained_store();
        // The next daemon starts as soon as the instance lock is free, and needs both.
        self.daemon.release_place();
        self.daemon.release_host_files().await;
        drop(self.instance_lock);
        self.daemon.delete_last_host_files().await;
        res.map(|()| retained)
    }
}

fn acquire_space_lock(space_state_dir: &Path, space: &str) -> Result<Flock<File>> {
    ensure_private_dir(space_state_dir)
        .map_err(|e| SpaceError::Io(std::io::Error::other(e.to_string())))?;
    lock_in(space_state_dir).map_err(|err| match err {
        SpaceError::Conflict { reason } => SpaceError::Conflict {
            reason: format!("kleya-spaced is already running for space '{space}' ({reason})"),
        },
        other => other,
    })
}

/// Take the lock file in `dir`, or fail with `Conflict` if another process has it.
pub(crate) fn lock_in(dir: &Path) -> Result<Flock<File>> {
    let lock_path = dir.join(LOCK_FILE);
    if let Ok(meta) = fs::symlink_metadata(&lock_path) {
        if meta.is_symlink() || !meta.is_file() {
            return Err(SpaceError::Validation {
                reason: format!(
                    "refusing symlink or non-regular lock file at '{}'",
                    lock_path.display()
                ),
            });
        }
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)?;
    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600))?;
    Flock::lock(file, FlockArg::LockExclusiveNonblock).map_err(|(_, errno)| SpaceError::Conflict {
        reason: errno.to_string(),
    })
}

fn spawn_grant_expiry_watcher(
    daemon: Arc<SpaceDaemon>,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let evicting = async {
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    () = tokio::time::sleep(GRANT_EXPIRY_POLL_INTERVAL) => {
                        daemon.evict_ended_grant_if_needed().await;
                    }
                }
            }
        };
        // Beside the other, because a slow write-back must not delay the end of the grant.
        let writing_back = async {
            loop {
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    () = tokio::time::sleep(EARLY_WRITE_BACK_PAUSE) => {}
                }
                tokio::select! {
                    () = shutdown.cancelled() => return,
                    () = daemon.write_back_before_expiry() => {}
                }
            }
        };
        tokio::join!(evicting, writing_back);
    })
}

/// Read the access record every `ACCESS_POLL_SECONDS`, and when a peer names another key
/// generation. The watcher above and every request act on what this finds.
fn spawn_access_poll(daemon: Arc<SpaceDaemon>, shutdown: CancellationToken) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            let at_once = tokio::select! {
                () = shutdown.cancelled() => return,
                () = daemon.access_read_suggested() => true,
                () = tokio::time::sleep(GRANT_EXPIRY_POLL_INTERVAL) => false,
            };
            tokio::select! {
                () = shutdown.cancelled() => return,
                _ = daemon.poll_access(at_once) => {}
            }
            if at_once {
                // Peers cannot make this host read more often than this.
                tokio::time::sleep(GRANT_EXPIRY_POLL_INTERVAL).await;
            }
        }
    })
}

/// Acquire the per-Space exclusive `0600` lock, bind the control socket, start `kleyad`
/// registration and the IPC server, and return a [`RunningDaemon`].
///
/// A local store that an earlier run has left is reported and waits for a grant. It is never
/// changed here.
pub fn start(options: DaemonOptions, shutdown: CancellationToken) -> Result<RunningDaemon> {
    let space_state_dir = options.state_dir.join(options.space.as_str());
    let instance_lock = acquire_space_lock(&space_state_dir, options.space.as_str())?;

    let control_socket = ensure_control_socket_path(&options.run_dir, options.space.as_str())?;
    let listener = bind_control_listener(control_socket.clone())?;
    let on_request = options.heartbeats_on_request;
    let flushes_in_background = options.flushes_in_background;
    let follows_contributions = options.follows_contributions;
    let daemon = SpaceDaemon::new(options, control_socket.clone())?;
    daemon.remove_scratch();
    daemon.tidy_place();
    daemon.delete_earlier_host_files();
    let registration_task = daemon.mesh().spawn_registration(shutdown.clone());
    let ipc_task = spawn_ipc_server(listener, Arc::clone(&daemon), shutdown.clone());
    let expiry_task = spawn_grant_expiry_watcher(Arc::clone(&daemon), shutdown.clone());
    let access_task = spawn_access_poll(Arc::clone(&daemon), shutdown.clone());
    let (heartbeat_task, claims_task) = if on_request {
        (tokio::spawn(async {}), tokio::spawn(async {}))
    } else {
        (
            tokio::spawn(Arc::clone(&daemon).run_heartbeats()),
            tokio::spawn(Arc::clone(&daemon).follow_claims(shutdown.clone())),
        )
    };
    let flushing = flushes_in_background.then(|| Arc::clone(&daemon));
    let flushing = flushing.map(|daemon| daemon.flush_in_background(shutdown.clone()));
    let flush_task = flushing.map(tokio::spawn);
    let copying = flushes_in_background.then(|| Arc::clone(&daemon));
    let copying = copying.map(|daemon| daemon.follow_local_copy(shutdown.clone()));
    let copy_task = copying.map(tokio::spawn);
    let following = follows_contributions.then(|| Arc::clone(&daemon));
    let following = following.map(|daemon| daemon.follow_contributions(shutdown.clone()));
    let follow_task = following.map(tokio::spawn);
    let sharing = follows_contributions.then(|| Arc::clone(&daemon));
    let sharing = sharing.map(|daemon| daemon.follow_shared(shutdown.clone()));
    let share_task = sharing.map(tokio::spawn);
    let announced = Arc::clone(&daemon).follow_announcements(shutdown.clone());
    let announced_task = tokio::spawn(announced);
    let mesh = Arc::clone(daemon.mesh());
    let announcing_task = tokio::spawn(async move { mesh.send_announcements().await });
    let reclaiming = Arc::clone(&daemon).reclaim_in_background(shutdown.clone());
    let reclaim_task = tokio::spawn(reclaiming);
    Ok(RunningDaemon {
        daemon,
        control_socket,
        shutdown,
        registration_task,
        ipc_task,
        expiry_task,
        access_task,
        heartbeat_task,
        flush_task,
        copy_task,
        follow_task,
        share_task,
        announced_task,
        announcing_task,
        reclaim_task,
        claims_task,
        instance_lock,
    })
}

/// Run `kleya-spaced` until `shutdown` is cancelled, then drain and zeroize state. Returns the
/// local store that is left.
pub async fn run(options: DaemonOptions, shutdown: CancellationToken) -> Result<Option<PathBuf>> {
    let running = start(options, shutdown)?;
    running.wait().await
}
