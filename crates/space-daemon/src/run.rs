//! Lifecycle orchestration for a running `kleya-spaced` instance.

use crate::{
    ipc::{bind_control_listener, ensure_control_socket_path, spawn_ipc_server},
    limits::GRANT_EXPIRY_POLL_INTERVAL,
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

    /// Wait until shutdown is requested (e.g. `Unmount` IPC or OS signal) and clean up.
    pub async fn wait(self) -> Result<()> {
        self.shutdown.cancelled().await;
        self.finish().await
    }

    /// Trigger shutdown immediately, drain tasks, tear down the Space, and zeroize keys.
    pub async fn shutdown(self) -> Result<()> {
        self.shutdown.cancel();
        self.finish().await
    }

    async fn finish(self) -> Result<()> {
        let _ = self.ipc_task.await;
        let _ = self.registration_task.await;
        let _ = self.expiry_task.await;
        let _ = self.access_task.await;
        let res = self.daemon.shutdown_cleanup().await;
        drop(self.instance_lock);
        res
    }
}

/// Default base directory for local Space state, one subdirectory per Space.
///
/// The daemon and the one-shot worker share it: the worker reads the lease marks there.
#[must_use]
pub fn default_state_dir(system_node: bool) -> PathBuf {
    if system_node {
        return PathBuf::from("/var/lib/kleya/spaces");
    }
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        if !xdg.is_empty() {
            return PathBuf::from(xdg).join("kleya").join("spaces");
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() {
            return PathBuf::from(home)
                .join(".config")
                .join("kleya")
                .join("spaces");
        }
    }
    PathBuf::from("/tmp/kleya-spaces")
}

fn acquire_space_lock(space_state_dir: &Path, space: &str) -> Result<Flock<File>> {
    ensure_private_dir(space_state_dir)
        .map_err(|e| SpaceError::Io(std::io::Error::other(e.to_string())))?;
    let lock_path = space_state_dir.join("lock");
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
        reason: format!("kleya-spaced is already running for space '{space}' ({errno})"),
    })
}

/// Remove stale ephemeral `run-*` directories left behind by crashed runs (never following symlinks).
pub fn cleanup_stale_run_dirs(space_state_dir: &Path) {
    let Ok(entries) = fs::read_dir(space_state_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name_matches = entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with("run-"));
        if !name_matches {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if ft.is_symlink() {
            let _ = fs::remove_file(&path);
        } else if ft.is_dir() {
            let _ = fs::remove_dir_all(&path);
        }
    }
}

fn spawn_grant_expiry_watcher(
    daemon: Arc<SpaceDaemon>,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return,
                () = tokio::time::sleep(GRANT_EXPIRY_POLL_INTERVAL) => {
                    daemon.evict_ended_grant_if_needed().await;
                }
            }
        }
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

/// Acquire the per-Space exclusive `0600` lock, clean stale `run-*` directories, bind the
/// control socket, start `kleyad` registration and the IPC server, and return a [`RunningDaemon`].
pub fn start(options: DaemonOptions, shutdown: CancellationToken) -> Result<RunningDaemon> {
    let space_state_dir = options.state_dir.join(options.space.as_str());
    let instance_lock = acquire_space_lock(&space_state_dir, options.space.as_str())?;
    cleanup_stale_run_dirs(&space_state_dir);

    let control_socket = ensure_control_socket_path(&options.run_dir, options.space.as_str())?;
    let listener = bind_control_listener(control_socket.clone())?;
    let daemon = SpaceDaemon::new(options, control_socket.clone())?;
    let registration_task = daemon.mesh().spawn_registration(shutdown.clone());
    let ipc_task = spawn_ipc_server(listener, Arc::clone(&daemon), shutdown.clone());
    let expiry_task = spawn_grant_expiry_watcher(Arc::clone(&daemon), shutdown.clone());
    let access_task = spawn_access_poll(Arc::clone(&daemon), shutdown.clone());
    Ok(RunningDaemon {
        daemon,
        control_socket,
        shutdown,
        registration_task,
        ipc_task,
        expiry_task,
        access_task,
        instance_lock,
    })
}

/// Run `kleya-spaced` until `shutdown` is cancelled, then drain and zeroize state.
pub async fn run(options: DaemonOptions, shutdown: CancellationToken) -> Result<()> {
    let running = start(options, shutdown)?;
    running.wait().await
}
