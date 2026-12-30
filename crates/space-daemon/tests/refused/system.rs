//! Each reason for which a write is refused, through the NFS client of the system.
//!
//! The programs here write without a sync and end, so nothing has told them.

use super::{shown, unmount, End};
use crate::{
    nfs_client::{
        kernel::{blocking, can_mount, MountGuard, STEP_LIMIT},
        volume::{fill, Volume},
    },
    Node, Timed,
};
use space_core::{
    limits::{FILE_BYTES_MAX, LEASE_HEARTBEAT_SECONDS},
    model::{RefusedWriteReason, SpaceIpcResponse},
    ports::ObjectStore as _,
};
use space_daemon::{
    os_mount::{OsMounts as _, SystemMounts},
    run::RunningDaemon,
};
use std::{
    fs::{self, File},
    os::unix::fs::FileExt as _,
    path::{Path, PathBuf},
    sync::Arc,
};

/// A host on which the system itself mounts the Space.
struct Host {
    t: Timed,
    node: Node,
    daemon: RunningDaemon,
    guard: MountGuard,
    workspace: PathBuf,
}

impl Host {
    async fn start(t: Timed, state: Option<&Path>) -> Self {
        let mut node = Node::new().await;
        if let Some(state) = state {
            std::os::unix::fs::symlink(state, node.state_dir()).unwrap();
        }
        node.system_mounts = Some(Arc::new(SystemMounts));
        let mountpoint = node.tmp.path().join("mnt");
        let mut t = t;
        t.mountpoint = Some(mountpoint.clone());
        let guard = MountGuard::new(&mountpoint);
        let daemon = t.start(&node).await;
        assert_eq!(t.attach_ws(&daemon, true).await, SpaceIpcResponse::Ok);
        let workspace = mountpoint.join("ws/agent-1");
        Self {
            t,
            node,
            daemon,
            guard,
            workspace,
        }
    }

    /// Let a program open `name`, write `content` at `offset` and end. Returns why it could not.
    async fn write(&self, name: &str, offset: u64, content: Vec<u8>) -> Option<std::io::Error> {
        let path = self.workspace.join(name);
        blocking(move || {
            let mut options = File::options();
            let options = options.create(true).truncate(false).write(true);
            let file = options.open(path).unwrap();
            file.write_all_at(&content, offset).err()
        })
        .await
    }

    /// Have the system send everything, as a flush does.
    async fn write_back(&self) {
        let mountpoint = self.t.mountpoint.as_ref().unwrap();
        SystemMounts.write_back(mountpoint).await.unwrap();
    }

    async fn end(self, how: End) -> Timed {
        let ended = unmount(&self.daemon, how).await;
        assert!(matches!(ended, SpaceIpcResponse::Unmounted { .. }));
        let waited = tokio::time::timeout(STEP_LIMIT, self.daemon.wait()).await;
        waited.unwrap().unwrap();
        drop(self.guard);
        self.node.kleyad.stop().await;
        self.t
    }
}

fn one(name: &str, reason: RefusedWriteReason) -> Vec<(String, RefusedWriteReason)> {
    vec![(format!("ws/agent-1/{name}"), reason)]
}

/// Another host takes the workspace over while a program has a file open.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_of_a_workspace_that_was_taken_over_is_read_only() {
    if !can_mount() {
        return;
    }
    let host = Host::start(Timed::plain(0x99), None).await;
    let path = host.workspace.join("open.txt");
    let file = blocking(move || {
        let file = File::create(path).unwrap();
        file.write_all_at(b"in time", 0).unwrap();
        file.sync_all().unwrap();
        file
    })
    .await;
    let other = Node::new().await;
    let winner = host.t.start(&other).await;
    let taken = host.t.attach_ws(&winner, true).await;
    assert_eq!(taken, SpaceIpcResponse::Ok);
    host.t.host.advance(LEASE_HEARTBEAT_SECONDS);
    assert_eq!(host.daemon.daemon().heartbeat().await, 1);
    // The memory of the system takes it.
    blocking(move || file.write_all_at(b"too late", 0).unwrap()).await;
    host.write_back().await;
    let list = super::listed(&host.daemon).await;
    assert_eq!(list.count(), 1, "{list:?}");
    assert_eq!(list.writes[0].reason, RefusedWriteReason::ReadOnly);
    assert!(list.writes[0].path.ends_with("/open.txt"), "{list:?}");
    host.end(End::Offline).await;
    winner.shutdown().await.unwrap();
    other.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_for_which_the_disk_has_no_room_is_named() {
    if !can_mount() {
        return;
    }
    let volume = Volume::mounted().await;
    let host = Host::start(Timed::plain(0x9A), Some(&volume.path())).await;
    assert!(host.write("small.txt", 0, b"fits".to_vec()).await.is_none());
    host.write_back().await;
    host.write("target.log", 0, Vec::new()).await;
    fill(&volume.path().join("other"));
    host.write("target.log", 0, vec![7; 4 << 20]).await;
    host.write_back().await;
    let found = shown(&host.daemon).await;
    assert_eq!(found, one("target.log", RefusedWriteReason::NoSpace));
    fs::remove_file(volume.path().join("other")).unwrap();
    host.end(End::Offline).await;
}

/// The system knows how large a file can be, and refuses the first byte beyond that by itself.
/// Then the program is told, and nothing was refused later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_ends_at_the_largest_size() {
    if !can_mount() {
        return;
    }
    let host = Host::start(Timed::plain(0x9B), None).await;
    for (name, end) in [("less", FILE_BYTES_MAX - 1), ("most", FILE_BYTES_MAX)] {
        let error = host.write(name, end - 1, vec![1]).await;
        assert!(error.is_none(), "{error:?}");
    }
    let error = host.write("more", FILE_BYTES_MAX, vec![1]).await.unwrap();
    assert_eq!(error.kind(), std::io::ErrorKind::FileTooLarge, "{error}");
    host.write_back().await;
    assert_eq!(shown(&host.daemon).await, []);
    host.end(End::Offline).await;
}

/// A program changes a part of a file whose other content is lost in the bucket.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_whose_content_cannot_be_read_has_failed() {
    if !can_mount() {
        return;
    }
    let host = Host::start(Timed::plain(0x9C), None).await;
    let mut content = vec![0; 300_000];
    blake3::Hasher::new().finalize_xof().fill(&mut content);
    assert!(host.write("large.bin", 0, content).await.is_none());
    let t = host.end(End::Plain).await;
    for packlet in t.store.list("packlets/").await.unwrap() {
        t.store.delete(&packlet.key).await.unwrap();
    }
    let host = Host::start(t, None).await;
    host.write("large.bin", 100, vec![1; 10]).await;
    host.write_back().await;
    let found = shown(&host.daemon).await;
    assert_eq!(found, one("large.bin", RefusedWriteReason::Failed));
    host.end(End::Offline).await;
}

/// What programs do to a file afterwards, as the system tells the server of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_program_that_repairs_a_file_ends_its_entry() {
    if !can_mount() {
        return;
    }
    let volume = Volume::mounted().await;
    let host = Host::start(Timed::plain(0x9D), Some(&volume.path())).await;
    let names = ["deleted", "copied", "replaced", "renamed"];
    host.write("source", 0, b"new".to_vec()).await;
    host.write_back().await;
    for name in names {
        host.write(name, 0, Vec::new()).await;
    }
    fill(&volume.path().join("other"));
    for name in names {
        host.write(name, 0, vec![7; 2 << 20]).await;
    }
    host.write_back().await;
    assert_eq!(shown(&host.daemon).await.len(), names.len());
    fs::remove_file(volume.path().join("other")).unwrap();
    let workspace = host.workspace.clone();
    // Linux passes the error of the refused write once to the next program that writes the file.
    let script = "cd \"$1\" && rm deleted && { cp source copied || cp source copied; } && \
                  cp source tmp && mv tmp replaced && mv renamed moved";
    let done =
        crate::nfs_client::kernel::run("sh", &["-c", script, "sh", workspace.to_str().unwrap()])
            .await;
    assert!(done.status.success(), "{done:?}");
    host.write_back().await;
    let found = shown(&host.daemon).await;
    assert_eq!(found, one("moved", RefusedWriteReason::NoSpace));
    host.end(End::Offline).await;
}

/// The whole story, with a program that ends without having asked whether its data is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_flush_after_a_program_has_ended_names_its_file_once() {
    if !can_mount() {
        return;
    }
    let volume = Volume::mounted().await;
    let host = Host::start(Timed::plain(0x9E), Some(&volume.path())).await;
    host.write("target.log", 0, Vec::new()).await;
    fill(&volume.path().join("other"));
    host.write("target.log", 0, vec![7; 4 << 20]).await;
    let reason = super::complaint(super::flush(&host.daemon, "agent-1").await);
    assert!(
        reason.contains("'target.log' (no room on the disk)"),
        "{reason}"
    );
    let again = super::flush(&host.daemon, "agent-1").await;
    assert_eq!(again, SpaceIpcResponse::Ok);
    let found = shown(&host.daemon).await;
    assert_eq!(found, one("target.log", RefusedWriteReason::NoSpace));
    fs::remove_file(volume.path().join("other")).unwrap();
    host.end(End::Offline).await;
}

/// This is why one refusal can explain the answers to several commands.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn linux_tells_everybody_who_asked_before_the_first_answer() {
    if !can_mount() {
        return;
    }
    let volume = Volume::mounted().await;
    let host = Host::start(Timed::plain(0x9F), Some(&volume.path())).await;
    host.write("target.log", 0, Vec::new()).await;
    fill(&volume.path().join("other"));
    host.write("target.log", 0, vec![7; 4 << 20]).await;
    let mountpoint = host.t.mountpoint.clone().unwrap();
    let answers = blocking(move || {
        let ask = |root: &File| nix::unistd::syncfs(root).is_err();
        let (first, second) = (
            File::open(&mountpoint).unwrap(),
            File::open(&mountpoint).unwrap(),
        );
        let told = [ask(&first), ask(&second)];
        (told, ask(&File::open(&mountpoint).unwrap()))
    })
    .await;
    assert_eq!(answers, ([true, true], false));
    fs::remove_file(volume.path().join("other")).unwrap();
    host.end(End::Offline).await;
}
