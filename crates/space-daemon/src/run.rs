//! Lifecycle orchestration for a running `kleya-spaced` instance.

use crate::{
    ipc::{bind_control_listener, ensure_control_socket_path, spawn_ipc_server},
    service::{DaemonOptions, SpaceDaemon},
};
use space_core::Result;
use std::{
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

    /// Trigger shutdown immediately, drain tasks, unmount/close `NFSv3`, and zeroize keys.
    pub async fn shutdown(self) -> Result<()> {
        self.shutdown.cancel();
        self.finish().await
    }

    async fn finish(self) -> Result<()> {
        let _ = self.ipc_task.await;
        let _ = self.registration_task.await;
        self.daemon.shutdown_cleanup().await
    }
}

/// Remove stale ephemeral `run-*` directories left behind by crashed runs.
pub fn cleanup_stale_run_dirs(space_state_dir: &Path) {
    let Ok(entries) = std::fs::read_dir(space_state_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("run-"))
        {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Bind the control socket, start `kleyad` registration and the IPC server, and return
/// a [`RunningDaemon`] handle.
pub fn start(options: DaemonOptions, shutdown: CancellationToken) -> Result<RunningDaemon> {
    let space_state_dir = options.state_dir.join(options.space.as_str());
    cleanup_stale_run_dirs(&space_state_dir);

    let control_socket = ensure_control_socket_path(&options.run_dir, options.space.as_str())?;
    let listener = bind_control_listener(control_socket.clone())?;
    let daemon = SpaceDaemon::new(options, control_socket.clone(), shutdown.clone())?;
    let registration_task = daemon.mesh().spawn_registration(shutdown.clone());
    let ipc_task = spawn_ipc_server(listener, Arc::clone(&daemon), shutdown.clone());
    Ok(RunningDaemon {
        daemon,
        control_socket,
        shutdown,
        registration_task,
        ipc_task,
    })
}

/// Run `kleya-spaced` until `shutdown` is cancelled, then drain and zeroize state.
pub async fn run(options: DaemonOptions, shutdown: CancellationToken) -> Result<()> {
    let running = start(options, shutdown)?;
    running.wait().await
}
