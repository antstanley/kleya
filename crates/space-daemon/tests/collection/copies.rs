//! A Space as a local copy in real daemons. Programs work on real files, on a real disk.

use super::*;
use crate::disk_support::{disk_dir, git_in, DiskDir, Mapped};
use space_core::{
    limits::COPY_PASS_GAP_MIN_SECONDS,
    local_copy::CopyProblemReason,
    model::{LocalCopyState, LocalCopyStatus},
};
use std::{fs, os::unix::fs::PermissionsExt, path::PathBuf};

mod attaching;
mod beside_store;
mod ending;
mod failing;
mod resuming;
mod taken;

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Edits of programs, by their path in the workspace.
const EDITS: [(&str, &[u8]); 2] = [("a.txt", b"one"), ("b.txt", b"two")];

/// A host that has the Space as a local copy.
struct Copied {
    host: Host,
    /// Deleted after the daemon has ended.
    dir: DiskDir,
    /// Where it asks for the copy, if not at the usual place.
    at: Option<PathBuf>,
}

fn name(workspace: &str) -> WorkspaceName {
    WorkspaceName::new(workspace).unwrap()
}

/// Assert that `response` is an error with code `code` and return its message.
fn error_of(response: SpaceIpcResponse, wanted: SpaceIpcErrorCode) -> String {
    match response {
        SpaceIpcResponse::Error { code, reason } if code == wanted => reason,
        other => panic!("expected {wanted:?}, got {other:?}"),
    }
}

/// Assert that the Space has ended, and return whether its store is still there.
fn is_retained(ended: &SpaceIpcResponse) -> bool {
    match ended {
        SpaceIpcResponse::Unmounted { store_retained, .. } => *store_retained,
        other => panic!("not unmounted: {other:?}"),
    }
}

impl Copied {
    /// A daemon with nothing attached, whose grants are for `workspaces`.
    async fn idle(lab: &Arc<Lab>, workspaces: &[&str]) -> Self {
        let mut host = lab.idle_host().await;
        host.limited_to = workspaces.iter().map(|ws| name(ws)).collect();
        host.spawn();
        let dir = disk_dir();
        Self {
            host,
            dir,
            at: None,
        }
    }

    /// A daemon with the workspace of the lab in its copy.
    async fn ready(lab: &Arc<Lab>) -> Self {
        let copied = Self::idle(lab, &["agent-1", "agent-2"]).await;
        assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
        copied.copy_in().await;
        copied
    }

    fn path(&self) -> PathBuf {
        let usual = || self.dir.path().join("work");
        self.at.clone().unwrap_or_else(usual)
    }

    /// The request that `kleya space mount --copy --ws` makes.
    async fn request(&self, workspace: &str) -> SpaceIpcRequest {
        let ipc_version = IPC_VERSION_V1;
        let enroll = self.host.ipc(SpaceIpcRequest::EnrollInfo { ipc_version });
        let enroll = enroll.await;
        let now = self.host.lab.clock.now_unix();
        let named = self.host.limited_to.clone();
        let (auth, role) = (&self.host.lab.auth, GrantRole::Writer);
        let until = now + 400 * DAY;
        let mut attach = build_custom_attach_request(auth, &enroll, role, named, now, until);
        let SpaceIpcRequest::AttachGrant {
            mountpoint,
            headless,
            copy,
            workspace: wanted,
            lease_mode,
            ..
        } = &mut attach
        else {
            panic!("not a grant");
        };
        *mountpoint = Some(self.path().display().to_string());
        (*headless, *copy) = (false, true);
        *wanted = Some(name(workspace));
        *lease_mode = Some(LeaseMode::Strict);
        attach
    }

    async fn mount(&self, workspace: &str) -> SpaceIpcResponse {
        self.host.ipc(self.request(workspace).await).await
    }

    async fn tend(&self) -> Duration {
        self.host.daemon().daemon().tend_local_copy().await
    }

    /// Have the daemon copy in the repository, which comes before the first workspace.
    async fn copy_repository(&self) {
        let waiting = self.copy().await.copying;
        assert_eq!(self.tend().await, Duration::ZERO);
        let status = self.copy().await;
        assert_eq!(status.state, LocalCopyState::Copying);
        assert_eq!((status.copying, status.last_error), (waiting, None));
        assert!(status.files > 0 && status.files == status.files_total);
    }

    /// Have the daemon do what it does by itself until all workspaces are there.
    async fn copy_in(&self) {
        while !self.copy().await.copying.is_empty() {
            self.tend().await;
        }
        assert_eq!(self.copy().await.state, LocalCopyState::Ready);
    }

    async fn copy_if_any(&self) -> Option<LocalCopyStatus> {
        let ipc_version = IPC_VERSION_V1;
        match self.host.ipc(SpaceIpcRequest::Status { ipc_version }).await {
            SpaceIpcResponse::Status { copy, .. } => copy.map(|copy| *copy),
            other => panic!("expected a status, got {other:?}"),
        }
    }

    /// The same, also if nothing is attached.
    async fn copy_if_any_left(&self) -> Option<LocalCopyStatus> {
        let ipc_version = IPC_VERSION_V1;
        match self.host.ipc(SpaceIpcRequest::Status { ipc_version }).await {
            SpaceIpcResponse::Status { copy, .. } => copy.map(|copy| *copy),
            SpaceIpcResponse::Error { .. } => None,
            other => panic!("expected a status, got {other:?}"),
        }
    }

    async fn copy(&self) -> LocalCopyStatus {
        self.copy_if_any().await.expect("there is a copy")
    }

    fn file(&self, path: &str) -> PathBuf {
        self.path().join("ws").join(path)
    }

    fn write(&self, path: &str, bytes: &[u8]) {
        fs::write(self.file(path), bytes).unwrap();
    }

    fn write_edits(&self) {
        for (path, bytes) in EDITS {
            self.write(&format!("agent-1/{path}"), bytes);
        }
    }

    /// Run Git in a directory of the copy.
    fn git(&self, dir: &str, args: &[&str]) -> String {
        let done = git_in(&self.path().join(dir), args);
        let said = String::from_utf8_lossy(&done.stderr).into_owned();
        assert!(done.status.success(), "{args:?}: {said}");
        String::from_utf8(done.stdout).unwrap().trim().to_owned()
    }

    /// Make the first workspace a worktree of the repository, on a branch without a commit.
    fn add_worktree(&self) {
        let to = ["-b", "agent-1", "../ws/agent-1"];
        self.git(
            "repo",
            &[&["worktree", "add", "--orphan"], &to[..]].concat(),
        );
    }

    async fn exec_env(&self) -> SpaceIpcResponse {
        let request = SpaceIpcRequest::ExecEnv {
            ipc_version: IPC_VERSION_V1,
            workspace: name("agent-1"),
            sign_program: "/usr/bin/kleya".into(),
            host_files: false,
        };
        self.host.ipc(request).await
    }

    async fn flush(&self, workspace: &str) -> SpaceIpcResponse {
        let request = SpaceIpcRequest::WsFlush {
            ipc_version: IPC_VERSION_V1,
            workspace: name(workspace),
        };
        self.host.ipc(request).await
    }

    async fn release(&self, workspace: &str) -> SpaceIpcResponse {
        let request = SpaceIpcRequest::WsRelease {
            ipc_version: IPC_VERSION_V1,
            workspace: name(workspace),
        };
        self.host.ipc(request).await
    }

    async fn end(&self, force: bool, offline: bool, discard: bool) -> SpaceIpcResponse {
        let request = SpaceIpcRequest::Unmount {
            ipc_version: IPC_VERSION_V1,
            force,
            offline,
            discard,
        };
        self.host.ipc(request).await
    }

    /// Start another daemon on the state of one that has ended after an unmount.
    async fn begin_anew(&mut self) {
        self.host.daemon.take().unwrap().shutdown().await.unwrap();
        self.host.spawn();
    }

    /// End the daemon without its having touched the copy or the bucket, as if it was killed.
    async fn kill(&mut self) {
        let (path, away) = (self.path(), self.dir.path().join("away"));
        set_mode(&path, 0o700);
        fs::rename(&path, &away).unwrap();
        self.host.crash().await;
        fs::rename(&away, &path).unwrap();
        set_mode(&path, 0o500);
    }

    /// Have the grant end, which leaves no file on the disk that the store has.
    async fn outlive_the_grant(&self) {
        self.host.lab.clock.advance(500 * DAY);
        let daemon = self.host.daemon().daemon();
        daemon.evict_ended_grant_if_needed().await;
        assert!(!daemon.has_live_subkeys().await);
    }

    fn read(&self, path: &str) -> Vec<u8> {
        fs::read(self.file(path)).unwrap()
    }

    /// A file that has stayed after the end of its tree.
    fn kept(&self, path: &str) -> Vec<u8> {
        fs::read(self.path().join(".kleya/ended").join(path)).unwrap()
    }

    /// End the daemon and start another one on the same state, without a grant.
    async fn restart(&mut self) {
        self.host.crash().await;
        self.host.spawn();
    }

    async fn stop(self) {
        self.host.stop().await;
    }
}

/// Files of the lease that this lab has stored, without those of Git.
async fn committed(lab: &Lab) -> Files {
    lab.committed_files().await.unwrap()
}

/// The paths that the status names, without the way to them.
fn named(status: &LocalCopyStatus) -> Vec<&str> {
    let problems = status.problems.iter();
    let kept = problems.filter(|it| it.reason == CopyProblemReason::Kept);
    kept.map(|it| it.path.as_str()).collect()
}
