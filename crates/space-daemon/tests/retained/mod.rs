//! What is left on a host after its daemon has ended, and what becomes of it.

mod moves;
mod places;
#[cfg(target_os = "linux")]
mod volume;

use super::{refusal, unmounted_clean, Node, Timed};
use nix::{
    sys::signal::{kill, Signal},
    unistd::Pid,
};
use space_core::{
    limits::IPC_VERSION_V1,
    model::{
        DurabilityStatus, LocalStoreRecord, SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse,
        UnpublishedArea, WorkspaceFlushState,
    },
    ports::{ObjectStore, PutCondition},
};
use space_daemon::{ipc::ipc_request, run::RunningDaemon};
use space_nfs::proto::{CreateHow3, SAttr3};
use std::{
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

const PATIENCE: Duration = Duration::from_secs(20);

async fn send(daemon: &RunningDaemon, request: &SpaceIpcRequest) -> SpaceIpcResponse {
    ipc_request(daemon.control_socket(), request).await.unwrap()
}

/// Options of an unmount, in the order of the command line.
#[derive(Debug, Clone, Copy, Default)]
struct How {
    force: bool,
    offline: bool,
    discard: bool,
}

const PLAIN: How = How {
    force: false,
    offline: false,
    discard: false,
};
const FORCE: How = How {
    force: true,
    ..PLAIN
};
const OFFLINE: How = How {
    offline: true,
    ..PLAIN
};
const DISCARD: How = How {
    discard: true,
    ..PLAIN
};

fn unmount(how: How) -> SpaceIpcRequest {
    SpaceIpcRequest::Unmount {
        ipc_version: IPC_VERSION_V1,
        force: how.force,
        offline: how.offline,
        discard: how.discard,
    }
}

const STATUS: SpaceIpcRequest = SpaceIpcRequest::Status {
    ipc_version: IPC_VERSION_V1,
};

/// A Space that is mounted on `node`, with `agent-1` attached.
async fn mounted(seed: u8, node: &Node) -> (Timed, RunningDaemon) {
    let mut t = Timed::plain(seed);
    t.mountpoint = Some(node.tmp.path().join("mnt"));
    let daemon = t.start(node).await;
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    (t, daemon)
}

async fn write_in(daemon: &RunningDaemon, dir: &str, name: &str, bytes: &[u8]) {
    let vfs = daemon.daemon().vfs().await.unwrap();
    let dir = vfs.lookup_rel_path(dir).unwrap().unwrap();
    let how = CreateHow3::Unchecked(SAttr3::default());
    let file = vfs.create(dir, name, how).await.unwrap();
    vfs.write(file.ino, 0, bytes).await.unwrap();
}

async fn read(daemon: &RunningDaemon, path: &str) -> Option<Vec<u8>> {
    let vfs = daemon.daemon().vfs().await.unwrap();
    let ino = vfs.lookup_rel_path(path).unwrap()?;
    Some(vfs.read(ino, 0, 1 << 16).await.unwrap().data)
}

/// What an unmount says it has kept: `None` if the store is gone.
fn kept(answer: SpaceIpcResponse) -> Option<DurabilityStatus> {
    let SpaceIpcResponse::Unmounted {
        store_retained,
        durability,
        ..
    } = answer
    else {
        panic!("expected the end of an unmount, got {answer:?}");
    };
    store_retained.then(|| durability.expect("the daemon had a key"))
}

/// The unflushed workspaces, with their unflushed files.
fn unflushed(status: &DurabilityStatus) -> Vec<(String, WorkspaceFlushState, u64)> {
    let named = |ws: &space_core::model::WorkspaceDurability| {
        (ws.workspace.to_string(), ws.state, ws.unflushed_files)
    };
    status.unflushed().map(named).collect()
}

async fn put_lease(t: &Timed, bytes: Vec<u8>) {
    let (key, any) = (t.lease_key(), PutCondition::Unconditional);
    t.store.inner.put(&key, bytes, any).await.unwrap();
}

/// Whether `store.json` says that every edit is stored. `None` if there is no store.
fn flushed(node: &Node) -> Option<bool> {
    let record = LocalStoreRecord::read(&node.store_dir()).unwrap();
    record.map(|record| record.flushed)
}

/// Assert what a daemon without a key says about the store it has found.
async fn assert_only_the_store_is_reported(t: &Timed, node: &Node, daemon: &RunningDaemon) {
    let expected = SpaceIpcResponse::Status {
        space_name: t.auth.config.space_name.clone(),
        space_id: t.auth.config.space_id,
        mounted: false,
        mountpoint: None,
        leased_workspaces: Vec::new(),
        online_peers: 0,
        store_retained: true,
        durability: None,
        hydration: None,
        host_files: Vec::new(),
        grant: None,
        stuck_mount: None,
        lost_writes: None,
        refused_writes: Vec::new(),
        refused_writes_left_out: 0,
        copy: None,
        store_dir: Some(node.place().display().to_string()),
        quarantines: None,
        manifest_missing: false,
    };
    assert_eq!(send(daemon, &STATUS).await, expected);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn local_commits_survive_a_clean_unmount_and_the_next_mount() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xD0, &node).await;
    t.write(&daemon, "edit.txt", b"1").await;
    write_in(&daemon, "repo/.git/refs/heads", "main", b"0123456789\n").await;
    write_in(&daemon, "shared", "notes", b"here only").await;
    let left = kept(send(&daemon, &unmount(PLAIN)).await).unwrap();
    assert!(unflushed(&left).is_empty(), "{left:?}");
    // What Git cannot read stays on this host, and nothing else.
    assert_eq!(left.unpublished_areas, [UnpublishedArea::Repo]);
    let store = daemon.wait().await.unwrap();
    assert_eq!(store.as_deref(), Some(node.store_dir().as_path()));
    assert_eq!(flushed(&node), Some(true));

    // Nobody can lose an edit by ending this one, so it may end, and keeps the store.
    let daemon = t.spawn(&node);
    assert_only_the_store_is_reported(&t, &node, &daemon).await;
    let ended = SpaceIpcResponse::Unmounted {
        store_retained: true,
        durability: None,
        stuck_mount: None,
        lost_writes: None,
        refused_writes: Vec::new(),
        refused_writes_left_out: 0,
        host_files_left: None,
    };
    assert_eq!(send(&daemon, &unmount(PLAIN)).await, ended);
    assert!(daemon.wait().await.unwrap().is_some());

    let daemon = t.start(&node).await;
    assert_eq!(
        read(&daemon, "repo/.git/refs/heads/main").await.unwrap(),
        b"0123456789\n"
    );
    assert_eq!(read(&daemon, "shared/notes").await.unwrap(), b"here only");
    // The lease was released, so the workspace is attached like a new one.
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_unmount_without_discard_loses_an_edit() {
    for (seed, how, stop) in [
        (0xD1, OFFLINE, false),
        (0xD2, FORCE, false),
        (0xD3, FORCE, true),
    ] {
        let node = Node::new().await;
        let (t, daemon) = mounted(seed, &node).await;
        let lease = t.stored_lease().await;
        t.write(&daemon, "edit.txt", b"1").await;
        // A flush that is tried fails.
        t.store.inner.set_offline(true);
        if stop {
            assert!(daemon.shutdown().await.unwrap().is_some());
        } else {
            let left = kept(send(&daemon, &unmount(how)).await).unwrap();
            let edits = unflushed(&left);
            assert_eq!(edits.len(), 1, "{how:?}: {left:?}");
            assert_eq!((edits[0].0.as_str(), edits[0].2), ("agent-1", 1));
            assert!(daemon.wait().await.unwrap().is_some());
        }
        assert_eq!(flushed(&node), Some(false));
        t.store.inner.set_offline(false);

        let daemon = t.spawn(&node);
        assert_only_the_store_is_reported(&t, &node, &daemon).await;
        let refused = refusal(send(&daemon, &unmount(PLAIN)).await);
        assert!(refused.contains("grant expired"), "{refused}");
        assert_eq!(t.stored_lease().await, lease);
        // It goes on from there.
        assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
        assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
        daemon.daemon().flush_workspace(&t.ws).await.unwrap();
        assert_eq!(t.stored_lease().await.1.epoch, lease.1.epoch + 1);
        assert_eq!(send(&daemon, &unmount(PLAIN)).await, unmounted_clean());
        assert_eq!(daemon.wait().await.unwrap(), None);
        assert_eq!(flushed(&node), None);
        node.kleyad.stop().await;
    }
}

/// Lose what has been written to the disk but not synced yet, so that the next sync fails.
pub(super) async fn fail_the_disk(t: &Timed, daemon: &RunningDaemon, lost: &Path) {
    let store = std::sync::Arc::clone(daemon.daemon().vfs().await.unwrap().store());
    let extents = || -> Vec<_> {
        let files = std::fs::read_dir(store.upper_dir()).unwrap();
        files.map(|file| file.unwrap().path()).collect()
    };
    loop {
        store.sync().unwrap();
        let synced = extents();
        t.write(daemon, "last.txt", b"2").await;
        let written = extents();
        let unsynced = written.iter().find(|file| !synced.contains(file)).unwrap();
        std::fs::rename(unsynced, lost).unwrap();
        if store.sync().is_err() {
            return;
        }
        // The store had synced it by itself before that.
        std::fs::rename(lost, unsynced).unwrap();
    }
}

/// After that nobody knows what the disk has, so nothing is changed or uploaded any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_whose_disk_has_failed_says_so_and_goes_on_after_the_next_mount() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xE1, &node).await;
    t.write(&daemon, "edit.txt", b"1").await;
    let lease = t.stored_lease().await;
    fail_the_disk(&t, &daemon, &node.tmp.path().join("lost")).await;

    let SpaceIpcResponse::Status { durability, .. } = send(&daemon, &STATUS).await else {
        panic!("expected a status");
    };
    let workspace = &durability.unwrap().workspaces[0];
    assert_eq!(workspace.state, WorkspaceFlushState::Failing);
    let is_reason = |reason: &str| reason.contains("could not be synced");
    let reason = workspace.last_error.as_deref().unwrap();
    assert!(is_reason(reason), "{reason}");
    assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
    let refused = send(&daemon, &unmount(PLAIN)).await;
    assert!(
        matches!(&refused, SpaceIpcResponse::Error { reason, .. } if is_reason(reason)),
        "{refused:?}"
    );
    assert_eq!(t.stored_lease().await, lease);

    let left = kept(send(&daemon, &unmount(OFFLINE)).await).unwrap();
    assert_eq!(unflushed(&left)[0].1, WorkspaceFlushState::Failing);
    assert!(daemon.wait().await.unwrap().is_some());
    assert_eq!(flushed(&node), Some(false));

    let daemon = t.start(&node).await;
    assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
    assert_eq!(read(&daemon, "ws/agent-1/last.txt").await, None);
    t.write(&daemon, "last.txt", b"3").await;
    daemon.daemon().flush_workspace(&t.ws).await.unwrap();
    assert_eq!(send(&daemon, &unmount(PLAIN)).await, unmounted_clean());
    daemon.wait().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discard_tries_the_flush_and_deletes_the_store_whatever_comes_of_it() {
    let offline = How {
        offline: true,
        ..DISCARD
    };
    for (seed, how, outage, is_stored) in [
        (0xD4, DISCARD, false, true),
        (0xD5, offline, false, false),
        (0xD6, DISCARD, true, false),
    ] {
        let node = Node::new().await;
        let (t, daemon) = mounted(seed, &node).await;
        t.write(&daemon, "edit.txt", b"1").await;
        write_in(&daemon, "repo/.git/refs/heads", "main", b"here only").await;

        // A program that uses the mount still stops it.
        node.mounts.set_busy(true);
        let busy = send(&daemon, &unmount(how)).await;
        assert!(matches!(
            busy,
            SpaceIpcResponse::Error {
                code: SpaceIpcErrorCode::Io,
                ..
            }
        ));
        assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
        node.mounts.set_busy(false);

        // The attempt has stored the first edit.
        let before = t.stored_lease().await.1.root_snapshot;
        t.write(&daemon, "later.txt", b"2").await;
        t.store.inner.set_offline(outage);
        assert_eq!(kept(send(&daemon, &unmount(how)).await), None);
        assert_eq!(daemon.wait().await.unwrap(), None);
        t.store.inner.set_offline(false);
        assert!(!node.store_dir().exists());
        let after = t.stored_lease().await.1.root_snapshot;
        assert_eq!(after != before, is_stored, "{how:?}");
        node.kleyad.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn discard_needs_no_key() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xD7, &node).await;
    t.write(&daemon, "edit.txt", b"1").await;
    kept(send(&daemon, &unmount(OFFLINE)).await).unwrap();
    daemon.wait().await.unwrap();

    let daemon = t.spawn(&node);
    let ended = SpaceIpcResponse::Unmounted {
        store_retained: false,
        durability: None,
        stuck_mount: None,
        lost_writes: None,
        refused_writes: Vec::new(),
        refused_writes_left_out: 0,
        host_files_left: None,
    };
    assert_eq!(send(&daemon, &unmount(DISCARD)).await, ended);
    assert_eq!(daemon.wait().await.unwrap(), None);
    assert!(!node.store_dir().exists());
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_without_edits_that_was_taken_is_not_quarantined() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xD8, &node).await;
    t.write(&daemon, "edit.txt", b"1").await;
    daemon.daemon().flush_workspace(&t.ws).await.unwrap();
    let left = kept(send(&daemon, &unmount(OFFLINE)).await).unwrap();
    assert!(unflushed(&left).is_empty(), "{left:?}");
    daemon.wait().await.unwrap();

    let other_node = Node::new().await;
    let other = t.start(&other_node).await;
    assert_eq!(t.attach_ws(&other, true).await, SpaceIpcResponse::Ok);
    t.write(&other, "theirs.txt", b"2").await;
    other.daemon().flush_workspace(&t.ws).await.unwrap();
    let taken = t.stored_lease().await.0;

    let daemon = t.start(&node).await;
    let answer = send(&daemon, &STATUS).await;
    let SpaceIpcResponse::Status {
        leased_workspaces, ..
    } = answer
    else {
        panic!("expected a status, got {answer:?}");
    };
    assert_eq!(leased_workspaces, []);
    assert_eq!(t.stored_lease().await.0, taken);
    let quarantined = t.store.inner.list("quarantine/").await.unwrap();
    assert_eq!(quarantined, []);
    // Attached again, it has the stored tree.
    other.shutdown().await.unwrap();
    assert_eq!(t.attach_ws(&daemon, true).await, SpaceIpcResponse::Ok);
    assert!(t.has_file(&daemon, "theirs.txt").await);
    daemon.shutdown().await.unwrap();
    other_node.kleyad.stop().await;
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_stay_if_the_stored_lease_is_missing_or_older() {
    for (seed, is_missing) in [(0xD9, true), (0xDA, false)] {
        let node = Node::new().await;
        let (t, daemon) = mounted(seed, &node).await;
        let older = t.stored_lease().await.0;
        t.write(&daemon, "stored.txt", b"0").await;
        daemon.daemon().flush_workspace(&t.ws).await.unwrap();
        t.write(&daemon, "edit.txt", b"1").await;
        kept(send(&daemon, &unmount(OFFLINE)).await).unwrap();
        daemon.wait().await.unwrap();
        let latest = t.stored_lease().await.0;
        if is_missing {
            t.store.inner.delete(&t.lease_key()).await.unwrap();
        } else {
            put_lease(&t, older).await;
        }

        let daemon = t.spawn(&node);
        let _ = t.attach_space(&daemon).await;
        let refused = daemon.daemon().flush_workspace(&t.ws).await;
        assert!(refused.is_err(), "{refused:?}");
        assert_eq!(flushed(&node), Some(false));
        assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
        let quarantined = t.store.inner.list("quarantine/").await.unwrap();
        assert_eq!(quarantined, []);
        // Once the lease is back, it goes on.
        put_lease(&t, latest).await;
        assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
        assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
        daemon.daemon().flush_workspace(&t.ws).await.unwrap();
        assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
        daemon.shutdown().await.unwrap();
        node.kleyad.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_that_a_killed_daemon_has_left_is_removed_before_the_next_one() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xDB, &node).await;
    t.write(&daemon, "edit.txt", b"1").await;
    kept(send(&daemon, &unmount(OFFLINE)).await).unwrap();
    daemon.wait().await.unwrap();
    node.mounts.leave_mount();

    let daemon = t.spawn(&node);
    node.mounts.refuse_force(true);
    node.mounts.take_log();
    let failed = t.attach_space(&daemon).await;
    assert!(matches!(failed, SpaceIpcResponse::Error { .. }));
    assert_eq!(
        node.mounts.take_log(),
        ["force"],
        "nothing may be mounted over it"
    );
    node.mounts.refuse_force(false);
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(node.mounts.take_log(), ["force", "mount"]);
    assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// `kleya-spaced serve` as a process of its own.
struct Process(Child);

impl Process {
    async fn start(node: &Node) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_kleya-spaced"))
            .args(["serve", "--space", "alpha", "--run-dir"])
            .arg(&node.kleyad.run_dir)
            .arg("--state-dir")
            .arg(node.state_dir())
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let process = Self(child);
        let started = Instant::now();
        let socket = socket(node);
        while ipc_request(&socket, &STATUS).await.is_err() {
            assert!(started.elapsed() < PATIENCE, "the daemon does not answer");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        process
    }

    fn signal(&self, signal: Signal) {
        kill(Pid::from_raw(self.0.id().try_into().unwrap()), signal).unwrap();
    }

    async fn ended(&mut self) -> ExitStatus {
        let started = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(started.elapsed() < PATIENCE, "the daemon does not end");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn socket(node: &Node) -> std::path::PathBuf {
    let spaces = kleya_core::CapabilityName::new("spaces").unwrap();
    kleya_ipc::capability_socket_path(&node.kleyad.run_dir, &spaces, "alpha").unwrap()
}

/// On a Node, systemd starts a daemon again that has ended with a failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_exit_status_says_whether_a_store_is_left() {
    let node = Node::new().await;
    let mut process = Process::start(&node).await;
    process.signal(Signal::SIGTERM);
    assert_eq!(process.ended().await.code(), Some(0), "there is no store");

    let (t, daemon) = mounted(0xDC, &node).await;
    t.write(&daemon, "edit.txt", b"1").await;
    kept(send(&daemon, &unmount(OFFLINE)).await).unwrap();
    daemon.wait().await.unwrap();
    for signal in [Signal::SIGTERM, Signal::SIGKILL] {
        let mut process = Process::start(&node).await;
        process.signal(signal);
        assert!(!process.ended().await.success(), "{signal}");
        assert_eq!(flushed(&node), Some(false));
    }

    let mut process = Process::start(&node).await;
    let deleted = ipc_request(&socket(&node), &unmount(DISCARD)).await;
    assert_eq!(kept_without_key(&deleted.unwrap()), None);
    assert_eq!(process.ended().await.code(), Some(0));
    assert_eq!(flushed(&node), None);
    node.kleyad.stop().await;
}

/// What a daemon that never had a key says about the store at the end of an unmount.
fn kept_without_key(answer: &SpaceIpcResponse) -> Option<()> {
    let SpaceIpcResponse::Unmounted {
        store_retained,
        durability: None,
        ..
    } = answer
    else {
        panic!("expected the end of an unmount, got {answer:?}");
    };
    store_retained.then_some(())
}

/// `kleyad` and `kleya` look for a store without knowing more of it than where it is.
#[test]
fn everyone_looks_for_a_store_in_the_same_place() {
    let state = tempfile::tempdir().unwrap();
    let space = space_core::model::SpaceName::new("alpha").unwrap();
    let store = LocalStoreRecord::store_dir(state.path(), &space);
    std::fs::create_dir_all(&store).unwrap();
    let is_found = |dir: &Path| kleya_ipc::has_local_store(dir, space.as_str());
    assert!(!is_found(state.path()));
    let record = store.join(space_core::model::LOCAL_STORE_RECORD_FILE);
    std::fs::write(record, "{}").unwrap();
    assert!(is_found(state.path()));
}

/// The bucket has these edits, but only this store can show them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quarantine_stays_on_the_host_until_it_is_discarded() {
    let (node, other_node) = (Node::new().await, Node::new().await);
    let (t, daemon) = mounted(0xDE, &node).await;
    t.write(&daemon, "edit.txt", b"1").await;
    let epoch = t.stored_lease().await.1.epoch;
    let other = t.start(&other_node).await;
    assert_eq!(t.attach_ws(&other, true).await, SpaceIpcResponse::Ok);
    assert!(daemon.daemon().flush_workspace(&t.ws).await.is_err());

    let edit = format!("ws/.quarantine/{}@epoch-{epoch}/edit.txt", t.ws);
    let left = kept(send(&daemon, &unmount(PLAIN)).await).unwrap();
    assert!(unflushed(&left).is_empty(), "{left:?}");
    assert_eq!(left.unpublished_areas, [UnpublishedArea::Quarantine]);
    assert!(daemon.wait().await.unwrap().is_some());
    // A daemon without a key cannot see the quarantine, and must not confirm that all is stored.
    let daemon = t.spawn(&node);
    let refused = refusal(send(&daemon, &unmount(PLAIN)).await);
    assert!(refused.contains("grant expired"), "{refused}");
    assert_eq!(flushed(&node), Some(false));
    assert!(daemon.shutdown().await.unwrap().is_some());

    // Also if the workspace is taken back, and by every other way to end.
    let daemon = t.start(&node).await;
    assert_eq!(read(&daemon, &edit).await.unwrap(), b"1");
    assert_eq!(t.attach_ws(&daemon, true).await, SpaceIpcResponse::Ok);
    assert!(daemon.shutdown().await.unwrap().is_some());
    let daemon = t.start(&node).await;
    assert_eq!(read(&daemon, &edit).await.unwrap(), b"1");

    assert_eq!(kept(send(&daemon, &unmount(DISCARD)).await), None);
    assert_eq!(daemon.wait().await.unwrap(), None);
    assert!(!node.store_dir().exists());
    other.shutdown().await.unwrap();
    other_node.kleyad.stop().await;
    node.kleyad.stop().await;
}
