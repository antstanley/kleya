//! Teardowns of a Space that the operating system's own client has mounted.
//!
//! `space-nfs/tests/support/kernel.rs` says what they need.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use super::{
    nfs_client::kernel::{blocking, can_mount, MountGuard, ESTALE, STEP_LIMIT},
    Node, Timed,
};
use space_core::{
    limits::IPC_VERSION_V1,
    model::{SpaceIpcRequest, SpaceIpcResponse},
};
use space_daemon::{ipc::ipc_request, os_mount::SystemMounts, run::RunningDaemon};
use std::{
    fs::{self, File},
    io::Write,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

/// Errors of a request that waits for its answer while Linux forces the unmount: `EIO`, or
/// `ERESTARTSYS`, which newer kernels let through to the program.
const CUT_OFF: [i32; 2] = [5, 512];

/// Write a file and keep it open, without asking the kernel to send its pages.
async fn write_and_hold(path: PathBuf, content: &'static [u8]) -> File {
    blocking(move || {
        let mut options = File::options();
        let mut file = options
            .create(true)
            .truncate(true)
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        file.write_all(content).unwrap();
        file
    })
    .await
}

async fn mounted(seed: u8, node: &mut Node) -> (Timed, RunningDaemon, MountGuard, PathBuf) {
    node.system_mounts = Some(Arc::new(SystemMounts));
    let mut t = Timed::plain(seed);
    let mountpoint = node.tmp.path().join("mnt");
    t.mountpoint = Some(mountpoint.clone());
    let guard = MountGuard::new(&mountpoint);
    let daemon = t.start(node).await;
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    (t, daemon, guard, mountpoint.join("ws/agent-1"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stopped_daemon_stores_what_open_files_have_in_the_kernels_cache() {
    if !can_mount() {
        return;
    }
    let mut node = Node::new().await;
    let (t, daemon, guard, workspace) = mounted(0xC0, &mut node).await;
    let file = write_and_hold(workspace.join("open.txt"), b"not synced").await;
    let used = write_and_hold(workspace.join("used.txt"), b"1").await;
    // The kernel asks the server once more when a file is closed, so a program has to notice
    // the teardown while the server still answers.
    let program = tokio::spawn(blocking(move || {
        let failure = use_until_it_fails(used);
        drop(file);
        failure
    }));
    let stopped = tokio::time::timeout(STEP_LIMIT, daemon.shutdown()).await;
    stopped.unwrap().unwrap();
    // A program that uses the mount during the teardown fails, and does not hang.
    let failure = program.await.unwrap();
    let failure = failure.expect("an error of the operating system");
    // On macOS a forced unmount can end the file before the server's answer does.
    let expected = failure == ESTALE || CUT_OFF.contains(&failure) || cfg!(target_os = "macos");
    assert!(expected, "the open file failed with error {failure}");
    drop(guard);

    let daemon = t.start(&node).await;
    let guard = MountGuard::new(&node.tmp.path().join("mnt"));
    assert_eq!(t.attach_ws(&daemon, true).await, SpaceIpcResponse::Ok);
    let kept = blocking(move || fs::read(workspace.join("open.txt"))).await;
    assert_eq!(kept.unwrap(), b"not synced");
    tokio::time::timeout(STEP_LIMIT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
    drop(guard);
    node.kleyad.stop().await;
}

/// Write and sync again and again, and return the error that ends it.
fn use_until_it_fails(mut file: File) -> Option<i32> {
    loop {
        if let Err(err) = file.write_all(b"1").and_then(|()| file.sync_all()) {
            return err.raw_os_error();
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_busy_mount_is_noticed_through_a_symbolic_link() {
    if !can_mount() {
        return;
    }
    let mut node = Node::new().await;
    node.system_mounts = Some(Arc::new(SystemMounts));
    let mut t = Timed::plain(0xC2);
    let (real, link) = (node.tmp.path().join("real"), node.tmp.path().join("link"));
    fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    t.mountpoint = Some(link.clone());
    let guard = MountGuard::new(&real);
    let daemon = t.start(&node).await;
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    let file = write_and_hold(link.join("ws/agent-1/open.txt"), b"not synced").await;
    // Whatever the link leads to by now, the mount is where it was made.
    fs::remove_file(&link).unwrap();
    let request = SpaceIpcRequest::Unmount {
        ipc_version: IPC_VERSION_V1,
        force: false,
        offline: false,
    };
    let busy = ipc_request(daemon.control_socket(), &request).await;
    let busy = format!("{:?}", busy.unwrap());
    assert!(busy.contains("the mountpoint is busy"), "{busy}");
    blocking(move || drop(file)).await;
    let done = ipc_request(daemon.control_socket(), &request).await;
    assert_eq!(done.unwrap(), SpaceIpcResponse::Ok);
    tokio::time::timeout(STEP_LIMIT, daemon.wait())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fs::read_dir(&real).unwrap().count(), 0, "still mounted");
    drop(guard);
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_expired_grant_ends_open_files_and_the_next_grant_brings_their_data_back() {
    if !can_mount() {
        return;
    }
    let mut node = Node::new().await;
    let (mut t, daemon, guard, workspace) = mounted(0xC1, &mut node).await;
    let mut file = write_and_hold(workspace.join("open.txt"), b"not synced").await;
    let end = t.grant.1;
    t.host.set(end);
    t.server.set(end);
    let expiry = daemon.daemon().evict_expired_grant_if_needed();
    tokio::time::timeout(STEP_LIMIT, expiry).await.unwrap();
    t.grant = (end, end + 86_400);
    let late = blocking(move || {
        let written = file.write_all(b", too late");
        written.and_then(|()| file.sync_all()).unwrap_err()
    })
    .await;
    let stale = late.raw_os_error() == Some(ESTALE);
    assert!(stale || cfg!(target_os = "macos"), "{late}");
    let hidden = workspace.join("open.txt");
    assert!(blocking(move || fs::read(hidden)).await.is_err());

    let resumed = tokio::time::timeout(STEP_LIMIT, t.attach_space(&daemon)).await;
    assert_eq!(resumed.unwrap(), SpaceIpcResponse::Ok);
    let kept = blocking(move || fs::read(workspace.join("open.txt"))).await;
    assert_eq!(kept.unwrap(), b"not synced");
    tokio::time::timeout(STEP_LIMIT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
    drop(guard);
    node.kleyad.stop().await;
}
