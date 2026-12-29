//! Teardowns of a Space that the operating system's own client has mounted.
//!
//! `space-nfs/tests/support/kernel.rs` says what they need.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use super::{
    nfs_client::kernel::{blocking, can_mount, MountGuard, ESTALE, STEP_LIMIT},
    Node, Timed,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    crypto::s3_keys,
    limits::IPC_VERSION_V1,
    merkle::decode_snapshot,
    model::{InodePayload, SpaceIpcRequest, SpaceIpcResponse},
    ports::ObjectStore,
};
#[cfg(target_os = "linux")]
use space_daemon::os_mount::{OsMounts as _, WrittenBack};
use space_daemon::{ipc::ipc_request, os_mount::SystemMounts, run::RunningDaemon};
use std::{
    fs::{self, File},
    io::Write,
    path::PathBuf,
    sync::{
        mpsc::{self, RecvTimeoutError},
        Arc,
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// Time between two looks at a path.
const LOOK_INTERVAL: Duration = Duration::from_millis(1);

/// Longest time that the kernel may go on by what it knew of a workspace before it was attached
/// again: `acdirmax` is 3 seconds, and a busy machine needs some more.
const KNOWN_BEFORE_LIMIT: Duration = Duration::from_secs(20);

/// Errors of a request during or after a forced unmount on Linux: `EIO`, or `ERESTARTSYS`, which
/// newer kernels let through to a program that was waiting for the answer.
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

/// Content of a small file at the top of the workspace, as the stored lease has it.
async fn stored_content(t: &Timed, name: &str) -> Option<Vec<u8>> {
    let (_, lease) = t.stored_lease().await;
    let key = s3_keys::snapshot(&lease.root_snapshot);
    let sealed = t.store.get(&key).await.unwrap()?;
    let top = decode_snapshot(&t.auth.keys, &sealed.bytes).unwrap();
    let key = s3_keys::snapshot(&top.header.files_part.unwrap());
    let sealed = t.store.get(&key).await.unwrap()?;
    let bundle = decode_snapshot(&t.auth.keys, &sealed.bytes).unwrap();
    let files = &bundle.directories[&bundle.header.root_tree];
    let file = files.iter().find(|entry| entry.name == name)?;
    let InodePayload::Inline { data_b64 } = &file.payload else {
        panic!("{name} is not a small file: {file:?}");
    };
    Some(B64.decode(data_b64).unwrap())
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
    let created = t.has_file(&daemon, "open.txt").await;
    assert!(created, "the server never heard of the file");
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
    // The four checks tell a file that was not stored from one that is not shown.
    let stored = stored_content(&t, "open.txt").await;
    assert_eq!(stored.as_deref(), Some(b"not synced".as_slice()), "stored");

    let daemon = t.start(&node).await;
    let guard = MountGuard::new(&node.tmp.path().join("mnt"));
    assert_eq!(t.attach_ws(&daemon, true).await, SpaceIpcResponse::Ok);
    let loaded = t.has_file(&daemon, "open.txt").await;
    assert!(loaded, "the new daemon serves a tree without the file");
    let kept = blocking(move || fs::read(workspace.join("open.txt"))).await;
    let kept = kept.expect("the server has the file, but the kernel does not find it");
    assert_eq!(kept, b"not synced");
    tokio::time::timeout(STEP_LIMIT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
    drop(guard);
    node.kleyad.stop().await;
}

/// Linux reports what the server has refused, although it has sent everything.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_write_back_tells_what_was_refused_from_what_was_not_sent() {
    if !can_mount() {
        return;
    }
    let mut node = Node::new().await;
    let (t, daemon, guard, workspace) = mounted(0xC3, &mut node).await;
    let mountpoint = node.tmp.path().join("mnt");
    let file = write_and_hold(workspace.join("open.txt"), b"in time").await;
    let written = SystemMounts.write_back(&mountpoint).await.unwrap();
    assert_eq!(written, WrittenBack::Stored);
    let vfs = daemon.daemon().vfs().await.unwrap();
    vfs.fence_workspace(&t.ws);
    drop(vfs);
    let file = blocking(move || {
        (&file).write_all(b", too late").unwrap();
        file
    })
    .await;
    let written = SystemMounts.write_back(&mountpoint).await.unwrap();
    assert_eq!(written, WrittenBack::PartlyRefused);
    // It does not send that again.
    let written = SystemMounts.write_back(&mountpoint).await.unwrap();
    assert_eq!(written, WrittenBack::Stored);
    blocking(move || drop(file)).await;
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
        discard: false,
    };
    let busy = ipc_request(daemon.control_socket(), &request).await;
    let busy = format!("{:?}", busy.unwrap());
    assert!(busy.contains("the mountpoint is busy"), "{busy}");
    blocking(move || drop(file)).await;
    let done = ipc_request(daemon.control_socket(), &request).await;
    assert_eq!(done.unwrap(), super::unmounted_clean());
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
    let expiry = daemon.daemon().evict_ended_grant_if_needed();
    tokio::time::timeout(STEP_LIMIT, expiry).await.unwrap();
    t.grant = (end, end + 86_400);
    let late = blocking(move || {
        let written = file.write_all(b", too late");
        written.and_then(|()| file.sync_all()).unwrap_err()
    })
    .await;
    let error = late
        .raw_os_error()
        .expect("an error of the operating system");
    let expected = error == ESTALE || CUT_OFF.contains(&error) || cfg!(target_os = "macos");
    assert!(expected, "{late}");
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

/// Look at a path again and again until `stop` is dropped, like an editor or an indexer that
/// waits for a file.
fn keep_looking(path: PathBuf) -> (mpsc::Sender<()>, JoinHandle<usize>) {
    let (stop, stopped) = mpsc::channel::<()>();
    let looking = std::thread::spawn(move || {
        let mut misses = 0;
        while stopped.recv_timeout(LOOK_INTERVAL) == Err(RecvTimeoutError::Timeout) {
            misses += usize::from(fs::metadata(&path).is_err());
        }
        misses
    });
    (stop, looking)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_that_was_looked_up_too_early_is_found_once_the_attach_has_ended() {
    if !can_mount() {
        return;
    }
    let mut node = Node::new().await;
    let (t, daemon, guard, workspace) = mounted(0xC3, &mut node).await;
    t.write(&daemon, "open.txt", b"stored").await;
    daemon.shutdown().await.unwrap();
    drop(guard);

    let daemon = t.start(&node).await;
    let guard = MountGuard::new(&node.tmp.path().join("mnt"));
    let file = workspace.join("open.txt");
    let early = file.clone();
    let missing = blocking(move || fs::metadata(early).unwrap_err()).await;
    assert_eq!(missing.kind(), std::io::ErrorKind::NotFound);
    let (stop, looking) = keep_looking(file.clone());
    assert_eq!(t.attach_ws(&daemon, true).await, SpaceIpcResponse::Ok);
    // No time passes here in which the kernel could forget by itself.
    let found = blocking(move || fs::read(file)).await;
    drop(stop);
    let misses = blocking(move || looking.join().unwrap()).await;
    let found = found.expect("the kernel still takes the file for missing");
    assert_eq!(found, b"stored");
    eprintln!("the file was missing {misses} times before");
    daemon.shutdown().await.unwrap();
    drop(guard);
    node.kleyad.stop().await;
}

/// Repeat `step` for as long as the kernel may go on by what it knew before.
async fn repeat_until_it_works<T: Send + 'static>(
    mut step: impl FnMut() -> std::io::Result<T> + Send + 'static,
) -> T {
    blocking(move || {
        let started = Instant::now();
        loop {
            match step() {
                Ok(done) => return done,
                Err(err) => assert!(started.elapsed() < KNOWN_BEFORE_LIMIT, "{err}"),
            }
            std::thread::sleep(LOOK_INTERVAL);
        }
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workspace_attached_again_is_whole_and_cuts_off_files_that_were_open() {
    if !can_mount() {
        return;
    }
    let mut node = Node::new().await;
    let (t, daemon, guard, workspace) = mounted(0xC7, &mut node).await;
    let mut file = write_and_hold(workspace.join("open.txt"), b"stored").await;
    let release = SpaceIpcRequest::WsRelease {
        ipc_version: IPC_VERSION_V1,
        workspace: t.ws.clone(),
    };
    let released = ipc_request(daemon.control_socket(), &release).await;
    assert_eq!(released.unwrap(), SpaceIpcResponse::Ok);
    let early = workspace.join("early.txt");
    let refused = blocking(move || fs::write(early, b"x")).await;
    assert!(refused.is_err());

    assert_eq!(t.attach_ws(&daemon, true).await, SpaceIpcResponse::Ok);
    let path = workspace.join("open.txt");
    let kept = repeat_until_it_works(move || fs::read(&path)).await;
    assert_eq!(kept, b"stored");
    let lost = blocking(move || file.write_all(b"lost").and_then(|()| file.sync_all())).await;
    let failure = lost.unwrap_err().raw_os_error();
    assert!(failure == Some(ESTALE) || cfg!(target_os = "macos"));
    let new = workspace.join("new.txt");
    repeat_until_it_works(move || fs::write(&new, b"new")).await;
    assert!(t.has_file(&daemon, "new.txt").await);
    tokio::time::timeout(STEP_LIMIT, daemon.shutdown())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored_content(&t, "new.txt").await.unwrap(), b"new");
    drop(guard);
    node.kleyad.stop().await;
}
