//! What becomes of a write that the server refuses: `Status` and the answer to `Unmount` name the
//! file. [`FakeMounts`](super::mounts::FakeMounts) stands in for the kernel here, and `system`
//! asks the real one.

#[cfg(target_os = "linux")]
mod system;

use super::{retained::fail_the_disk, Node, Timed};
use kleya_core::CapabilityName;
use kleya_net::router::forward_capability_control;
use space_core::{
    limits::{
        FILE_BYTES_MAX, IPC_VERSION_V1, LEASE_HEARTBEAT_SECONDS, REFUSED_WRITES_BYTES_MAX,
        REFUSED_WRITES_MAX,
    },
    model::{
        LeaseMode, RefusedWriteReason, RefusedWrites, SpaceIpcErrorCode, SpaceIpcRequest,
        SpaceIpcResponse, WorkspaceName,
    },
};
use space_daemon::{ipc::ipc_request, run::RunningDaemon};
use std::path::Path;

/// A Space that is mounted on `node`, with `agent-1` attached.
async fn mounted(seed: u8, node: &Node) -> (Timed, RunningDaemon) {
    let mut t = Timed::plain(seed);
    t.mountpoint = Some(node.tmp.path().join("mnt"));
    let daemon = t.start(node).await;
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    assert!(node.mounts.mounted().is_some());
    (t, daemon)
}

async fn send(daemon: &RunningDaemon, request: &SpaceIpcRequest) -> SpaceIpcResponse {
    ipc_request(daemon.control_socket(), request).await.unwrap()
}

/// What the answer to `Status` or `Unmount` says of refused writes.
fn refused_in(answer: SpaceIpcResponse) -> RefusedWrites {
    match answer {
        SpaceIpcResponse::Status {
            refused_writes: writes,
            refused_writes_left_out: left_out,
            ..
        }
        | SpaceIpcResponse::Unmounted {
            refused_writes: writes,
            refused_writes_left_out: left_out,
            ..
        } => RefusedWrites { writes, left_out },
        other => panic!("expected a status or the end of the Space, got {other:?}"),
    }
}

async fn listed(daemon: &RunningDaemon) -> RefusedWrites {
    let request = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    refused_in(send(daemon, &request).await)
}

/// The answer to an unmount that has stored everything, although `list` lacks something.
fn refused_and_clean(list: RefusedWrites) -> SpaceIpcResponse {
    let mut answer = super::unmounted_clean();
    if let SpaceIpcResponse::Unmounted {
        refused_writes,
        refused_writes_left_out,
        ..
    } = &mut answer
    {
        (*refused_writes, *refused_writes_left_out) = (list.writes, list.left_out);
    }
    answer
}

/// Paths and reasons of the files in the answer to `Status`.
async fn shown(daemon: &RunningDaemon) -> Vec<(String, RefusedWriteReason)> {
    let list = listed(daemon).await;
    assert_eq!(list.left_out, 0);
    let writes = list.writes.into_iter();
    writes.map(|write| (write.path, write.reason)).collect()
}

/// Ways to end a Space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Plain,
    Force,
    Offline,
    Discard,
}

async fn unmount(daemon: &RunningDaemon, end: End) -> SpaceIpcResponse {
    let request = SpaceIpcRequest::Unmount {
        ipc_version: IPC_VERSION_V1,
        force: end == End::Force,
        offline: end == End::Offline,
        discard: end == End::Discard,
    };
    send(daemon, &request).await
}

/// Let a program write more to `path` than a file can have. The kernel has not sent it yet.
async fn write_too_much(t: &Timed, node: &Node, daemon: &RunningDaemon, name: &str) {
    t.write(daemon, name, b"kept").await;
    let path = format!("ws/{}/{name}", t.ws);
    node.mounts.write_open(&path, FILE_BYTES_MAX, b"1").await;
}

/// `count` files that lack a write, in one directory with a name of `dir_bytes`.
async fn refuse_many(t: &Timed, daemon: &RunningDaemon, dir_bytes: usize, count: usize) {
    let vfs = daemon.daemon().vfs().await.unwrap();
    let mut dir = vfs
        .lookup_rel_path(&format!("ws/{}", t.ws))
        .unwrap()
        .unwrap();
    let attributes = space_nfs::proto::SAttr3::default;
    let mut left = dir_bytes;
    while left > 0 {
        let name = "d".repeat(left.min(200));
        left -= name.len();
        dir = vfs.mkdir(dir, &name, attributes()).unwrap().ino;
    }
    for number in 0..count {
        let how = space_nfs::proto::CreateHow3::Unchecked(attributes());
        let file = vfs.create(dir, &format!("{number:02}"), how).await.unwrap();
        vfs.write(file.ino, FILE_BYTES_MAX, b"1").await.unwrap_err();
    }
}

/// An earlier `kleya` cannot read the fields, so they are absent while there is nothing to say.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_answer_has_the_fields_only_if_something_was_refused() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0x90, &node).await;
    let status = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    let fields = |answer: &SpaceIpcResponse| {
        let answer = serde_json::to_value(answer).unwrap();
        answer.to_string().contains("refused_writes")
    };
    assert!(!fields(&send(&daemon, &status).await));
    refuse_many(&t, &daemon, 0, 1).await;
    assert!(fields(&send(&daemon, &status).await));
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// Refused writes neither keep a Space from ending in one of these ways nor are forgotten in it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_space_that_ends_whatever_was_refused_names_the_files() {
    for (seed, end) in [
        (0x91, End::Force),
        (0x92, End::Offline),
        (0x93, End::Discard),
    ] {
        let node = Node::new().await;
        let (t, daemon) = mounted(seed, &node).await;
        write_too_much(&t, &node, &daemon, "a.log").await;
        node.mounts.take_log();
        let list = refused_in(unmount(&daemon, end).await);
        assert!(!node.mounts.take_log().contains(&"force"), "{end:?}");
        assert_eq!((list.writes.len(), list.left_out), (1, 0), "{end:?}");
        let write = &list.writes[0];
        assert_eq!(write.path, "ws/agent-1/a.log", "{end:?}");
        assert_eq!(write.workspace.as_ref(), Some(&t.ws));
        assert_eq!(write.reason, RefusedWriteReason::TooLarge);
        daemon.wait().await.unwrap();
        node.kleyad.stop().await;
    }
}

/// The answer fits into a frame, also on its way through `kleyad`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_status_with_many_long_paths_still_arrives() {
    for (seed, dir_bytes, count) in [
        (0x94, 0, REFUSED_WRITES_MAX - 1),
        (0x95, 0, REFUSED_WRITES_MAX),
        (0x96, 0, REFUSED_WRITES_MAX + 1),
        (0x97, 1_000, REFUSED_WRITES_MAX),
    ] {
        let node = Node::new().await;
        let (t, daemon) = mounted(seed, &node).await;
        refuse_many(&t, &daemon, dir_bytes, count).await;
        let capability = CapabilityName::new("spaces").unwrap();
        let registered = node.kleyad.router.find_capability(&capability, "alpha");
        let socket = registered.unwrap().control_socket;
        let request = SpaceIpcRequest::Status {
            ipc_version: IPC_VERSION_V1,
        };
        let request = serde_json::to_vec(&request).unwrap();
        let answer = forward_capability_control(Path::new(&socket), &request);
        let answer: SpaceIpcResponse = serde_json::from_slice(&answer.await.unwrap()).unwrap();
        let list = refused_in(answer);
        assert_eq!(list.count(), count as u64);
        assert_eq!(list, listed(&daemon).await);
        let bytes: usize = list.writes.iter().map(|write| write.path.len()).sum();
        assert!(bytes <= REFUSED_WRITES_BYTES_MAX);
        let expected = match dir_bytes {
            0 => count.min(REFUSED_WRITES_MAX),
            _ => REFUSED_WRITES_BYTES_MAX / list.writes[0].path.len(),
        };
        // The quotation marks count too.
        assert!(
            expected - list.writes.len() <= 1,
            "{} files",
            list.writes.len()
        );
        daemon.shutdown().await.unwrap();
        node.kleyad.stop().await;
    }
}

/// Whoever asks after the end of a grant still sees which files it was.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_files_are_named_after_the_grant_until_the_space_is_attached_again() {
    let node = Node::new().await;
    let (mut t, daemon) = mounted(0x98, &node).await;
    write_too_much(&t, &node, &daemon, "a.log").await;
    let end = t.grant.1;
    t.host.set(end);
    t.server.set(end);
    daemon.daemon().evict_ended_grant_if_needed().await;
    let expected = [("ws/agent-1/a.log".to_owned(), RefusedWriteReason::TooLarge)];
    assert_eq!(shown(&daemon).await, expected);
    t.grant = (end, end + 10 * 86_400);
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(shown(&daemon).await, []);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

fn named(workspace: &str) -> WorkspaceName {
    WorkspaceName::new(workspace).unwrap()
}

async fn flush(daemon: &RunningDaemon, workspace: &str) -> SpaceIpcResponse {
    let request = SpaceIpcRequest::WsFlush {
        ipc_version: IPC_VERSION_V1,
        workspace: named(workspace),
    };
    send(daemon, &request).await
}

async fn release(daemon: &RunningDaemon, workspace: &str) -> SpaceIpcResponse {
    let request = SpaceIpcRequest::WsRelease {
        ipc_version: IPC_VERSION_V1,
        workspace: named(workspace),
    };
    send(daemon, &request).await
}

async fn attach(daemon: &RunningDaemon, workspace: &str, takeover: bool) {
    let request = SpaceIpcRequest::WsAttach {
        ipc_version: IPC_VERSION_V1,
        workspace: named(workspace),
        mode: Some(LeaseMode::Optimistic),
        takeover,
    };
    assert_eq!(send(daemon, &request).await, SpaceIpcResponse::Ok);
}

/// The message of a command that has failed with `Io`, which `kleya` ends with 74 for.
#[track_caller]
fn complaint(answer: SpaceIpcResponse) -> String {
    match answer {
        SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Io,
            reason,
        } => reason,
        other => panic!("expected an I/O error, got {other:?}"),
    }
}

/// The command that was asked by the operator who has found this: it names the file, and the next
/// one succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_stores_the_rest_and_names_the_file_once() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xA0, &node).await;
    write_too_much(&t, &node, &daemon, "a.log").await;
    let reason = complaint(flush(&daemon, "agent-1").await);
    let expected = "1 file of workspace 'agent-1' lacks something that programs have written: \
                    'a.log' (larger than a file can be). Everything else is stored.";
    assert!(reason.contains(expected), "{reason}");
    let lease = t.stored_lease().await.1;
    assert_eq!(flush(&daemon, "agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(t.stored_lease().await.1.epoch, lease.epoch, "it was stored");
    assert_eq!(shown(&daemon).await.len(), 1, "it still lacks something");

    // A further refusal is said again.
    let path = "ws/agent-1/a.log";
    node.mounts.write_open(path, FILE_BYTES_MAX, b"1").await;
    complaint(flush(&daemon, "agent-1").await);
    assert_eq!(listed(&daemon).await.writes[0].count, 2);
    let expected = refused_and_clean(listed(&daemon).await);
    assert_eq!(unmount(&daemon, End::Plain).await, expected);
    daemon.wait().await.unwrap();
    node.kleyad.stop().await;
}

/// The system says once that something was refused, to whoever asks first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_workspace_does_not_fail_for_the_file_and_does_not_hide_it() {
    let (node, other) = (Node::new().await, Node::new().await);
    let (t, daemon) = mounted(0xA1, &node).await;
    attach(&daemon, "agent-2", false).await;
    write_too_much(&t, &node, &daemon, "a.log").await;
    assert_eq!(flush(&daemon, "agent-2").await, SpaceIpcResponse::Ok);
    assert_eq!(shown(&daemon).await.len(), 1);
    complaint(flush(&daemon, "agent-1").await);

    // What the daemon writes back by itself reports nothing.
    let path = "ws/agent-1/a.log";
    node.mounts.write_open(path, FILE_BYTES_MAX, b"1").await;
    let winner = t.start(&other).await;
    attach(&winner, "agent-2", true).await;
    node.mounts.take_log();
    t.host.advance(LEASE_HEARTBEAT_SECONDS);
    daemon.daemon().heartbeat().await;
    assert_eq!(node.mounts.take_log(), ["write back"]);
    complaint(flush(&daemon, "agent-1").await);
    assert_eq!(flush(&daemon, "agent-1").await, SpaceIpcResponse::Ok);
    winner.shutdown().await.unwrap();
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
    other.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_and_an_unmount_fail_before_they_change_anything() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xA2, &node).await;
    attach(&daemon, "agent-2", false).await;
    write_too_much(&t, &node, &daemon, "a.log").await;
    let reason = complaint(release(&daemon, "agent-1").await);
    assert!(
        reason.contains("'a.log'") && reason.contains("Nothing was released"),
        "{reason}"
    );
    assert!(t.stored_lease().await.1.holder.is_some());
    t.write(&daemon, "after.txt", b"still writable").await;

    // The whole Space also ends with the files of every workspace.
    let path = "ws/agent-1/a.log";
    node.mounts.write_open(path, FILE_BYTES_MAX, b"1").await;
    assert_eq!(release(&daemon, "agent-2").await, SpaceIpcResponse::Ok);
    node.mounts.take_log();
    let reason = complaint(unmount(&daemon, End::Plain).await);
    assert!(reason.contains("'ws/agent-1/a.log'"), "{reason}");
    assert!(reason.contains("Nothing was unmounted"), "{reason}");
    assert_eq!(node.mounts.take_log(), ["write back"]);
    assert!(node.mounts.mounted().is_some());
    assert_eq!(release(&daemon, "agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(refused_in(unmount(&daemon, End::Plain).await).count(), 1);
    daemon.wait().await.unwrap();
    node.kleyad.stop().await;
}

/// Nothing is missing in a file that nobody can read any more.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deleted_file_makes_no_command_fail() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xA3, &node).await;
    let vfs = daemon.daemon().vfs().await.unwrap();
    let workspace = vfs.lookup_rel_path("ws/agent-1").unwrap().unwrap();
    write_too_much(&t, &node, &daemon, "gone").await;
    vfs.remove(workspace, "gone").await.unwrap();
    assert_eq!(flush(&daemon, "agent-1").await, SpaceIpcResponse::Ok);
    assert!(node.mounts.take_answers()[0] != 0, "it was refused");

    for name in ["gone", "there"] {
        write_too_much(&t, &node, &daemon, name).await;
    }
    vfs.remove(workspace, "gone").await.unwrap();
    let reason = complaint(flush(&daemon, "agent-1").await);
    assert!(
        reason.starts_with("io error: 1 file of workspace"),
        "{reason}"
    );
    assert!(reason.contains("'there'"), "{reason}");
    drop(vfs);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// It is not about one file, so the reason is named and no file.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sync_that_failed_is_the_reason_and_no_file_is_listed() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xA4, &node).await;
    t.write(&daemon, "a.log", b"1").await;
    fail_the_disk(&t, &daemon, &node.tmp.path().join("lost")).await;
    node.mounts.write_open("ws/agent-1/a.log", 0, b"2").await;
    for answer in [
        flush(&daemon, "agent-1").await,
        release(&daemon, "agent-1").await,
        unmount(&daemon, End::Plain).await,
    ] {
        let reason = complaint(answer);
        assert!(reason.contains("could not be synced"), "{reason}");
    }
    assert_eq!(node.mounts.take_answers().len(), 1);
    assert_eq!(shown(&daemon).await, []);
    assert_eq!(refused_in(unmount(&daemon, End::Offline).await).count(), 0);
    daemon.wait().await.unwrap();
    node.kleyad.stop().await;
}

/// What a command has said already is not lost anew at the end of the grant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_end_of_a_grant_names_the_files_that_nobody_has_named() {
    for (seed, is_reported) in [(0xA5, false), (0xA6, true)] {
        let node = Node::new().await;
        let (t, daemon) = mounted(seed, &node).await;
        write_too_much(&t, &node, &daemon, "a.log").await;
        if is_reported {
            complaint(flush(&daemon, "agent-1").await);
        }
        t.host.set(t.grant.1);
        t.server.set(t.grant.1);
        daemon.daemon().evict_ended_grant_if_needed().await;
        let status = SpaceIpcRequest::Status {
            ipc_version: IPC_VERSION_V1,
        };
        let SpaceIpcResponse::Status { lost_writes, .. } = send(&daemon, &status).await else {
            panic!("expected a status");
        };
        assert_eq!(lost_writes.is_none(), is_reported, "{lost_writes:?}");
        if let Some(lost) = lost_writes {
            let named = "refused some of it: 'ws/agent-1/a.log' (larger than a file can be)";
            assert!(lost.contains(named), "{lost}");
        }
        daemon.shutdown().await.unwrap();
        node.kleyad.stop().await;
    }
}

/// Standard error of a daemon, as the journal gets it.
#[derive(Clone, Default)]
struct Journal(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Journal {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A program chooses the names of its files. They must not make up lines of the log.
#[tokio::test]
async fn the_log_names_the_file_in_one_line() {
    let journal = Journal::default();
    let writer = journal.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let dir = super::nfs_client::private_dir();
    let hydrator = std::sync::Arc::new(space_nfs::OfflineChunkHydrator);
    let vfs = super::nfs_client::space(dir.path(), "alpha", hydrator);
    vfs.activate_workspace_lease(&named("agent-1")).unwrap();
    let workspace = vfs.lookup_rel_path("ws/agent-1").unwrap().unwrap();
    let how = space_nfs::proto::CreateHow3::Unchecked(space_nfs::proto::SAttr3::default());
    let name = "a\nWARN made up\u{1b}[2J";
    let file = vfs.create(workspace, name, how).await.unwrap().ino;
    let _logged = tracing::subscriber::set_default(subscriber);
    for _ in 0..3 {
        vfs.write(file, FILE_BYTES_MAX, b"1").await.unwrap_err();
    }
    let log = String::from_utf8(journal.0.lock().unwrap().clone()).unwrap();
    assert_eq!(log.lines().count(), 1, "{log}");
    assert!(!log.contains('\u{1b}'), "{log:?}");
    for part in [
        "WARN",
        "ws/agent-1/a\\nWARN made up",
        "workspace=\"agent-1\"",
        "reason=larger than a file can be",
        "count=1",
    ] {
        assert!(log.contains(part), "no {part}: {log}");
    }
}

/// Linux tells of a refusal everybody who has begun to ask before the first one was told.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_commands_at_once_both_know_what_was_refused() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xA7, &node).await;
    attach(&daemon, "agent-2", false).await;
    write_too_much(&t, &node, &daemon, "a.log").await;
    node.mounts.tell_the_next(2);
    let (first, second) = tokio::join!(flush(&daemon, "agent-2"), flush(&daemon, "agent-2"));
    assert_eq!(
        (first, second),
        (SpaceIpcResponse::Ok, SpaceIpcResponse::Ok)
    );
    complaint(flush(&daemon, "agent-1").await);
    // Without another refusal, the server cannot explain a third one.
    node.mounts.tell_the_next(1);
    let reason = complaint(flush(&daemon, "agent-2").await);
    assert!(reason.contains("has not seen"), "{reason}");
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// The end of a grant has a line of its own, which names the files too.
#[tokio::test]
async fn the_log_at_the_end_of_a_grant_names_the_file_in_one_line() {
    let journal = Journal::default();
    let writer = journal.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _logged = tracing::subscriber::set_default(subscriber);
    let node = Node::new().await;
    let (t, daemon) = mounted(0xA8, &node).await;
    write_too_much(&t, &node, &daemon, "a\nWARN made up").await;
    t.host.set(t.grant.1);
    t.server.set(t.grant.1);
    daemon.daemon().evict_ended_grant_if_needed().await;
    let log = String::from_utf8(journal.0.lock().unwrap().clone()).unwrap();
    assert!(log.contains("a\\nWARN made up' (larger"), "{log}");
    assert!(
        !log.lines().any(|line| line.starts_with("WARN made up")),
        "{log}"
    );
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}
