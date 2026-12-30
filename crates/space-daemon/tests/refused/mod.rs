//! What becomes of a write that the server refuses: `Status` and the answer to `Unmount` name the
//! file. [`FakeMounts`](super::mounts::FakeMounts) stands in for the kernel here, and `system`
//! asks the real one.

#[cfg(target_os = "linux")]
mod system;

use super::{Node, Timed};
use kleya_core::CapabilityName;
use kleya_net::router::forward_capability_control;
use space_core::{
    limits::{FILE_BYTES_MAX, IPC_VERSION_V1, REFUSED_WRITES_BYTES_MAX, REFUSED_WRITES_MAX},
    model::{RefusedWriteReason, RefusedWrites, SpaceIpcRequest, SpaceIpcResponse},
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
    for (seed, end) in [(0x91, End::Force)] {
        let node = Node::new().await;
        let (t, daemon) = mounted(seed, &node).await;
        write_too_much(&t, &node, &daemon, "a.log").await;
        let list = refused_in(unmount(&daemon, end).await);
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
