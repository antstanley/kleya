//! What programs have written before the end of a grant, while the kernel still has it.
//! [`FakeMounts`](super::mounts::FakeMounts) stands in for the kernel.

use super::{
    daemon_options, nfs_client::RpcClient, refusal, unmounted_clean, wait_until, Node, Timed,
};
use space_core::{
    limits::IPC_VERSION_V1,
    model::{SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse, WorkspaceName},
    ports::ObjectStore,
    SpaceError,
};
use space_daemon::{
    ipc::ipc_request,
    limits::EARLY_WRITE_BACK_LEAD_SECONDS,
    run::{start, RunningDaemon},
};
use space_nfs::{limits::OS_UNMOUNT_TIMEOUT_SECONDS, proto::NfsStat3};
use std::{sync::Arc, time::Duration};
use tokio::time::{sleep, timeout, Instant};
use tokio_util::sync::CancellationToken;

const PATIENCE: Duration = Duration::from_secs(20);

/// A Space on `node` with the file `edit.txt` that the kernel has sent, and `late.txt` that it
/// has not. After its grant it is written back for at most `limit`.
async fn with_late_file(seed: u8, node: &Node, limit: Duration) -> (Timed, RunningDaemon) {
    let mut t = Timed::plain(seed);
    t.mountpoint = Some(node.tmp.path().join("mnt"));
    let state_dir = node.state_dir();
    let (store, clock) = (Arc::clone(&t.store) as _, Arc::clone(&t.host) as _);
    let dirs = (node.kleyad.run_dir.as_path(), state_dir.as_path());
    let mut options = daemon_options("alpha", dirs, store, clock, Arc::clone(&node.mounts) as _);
    options.last_write_back_timeout = limit;
    let daemon = start(options, CancellationToken::new()).unwrap();
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    t.write(&daemon, "edit.txt", b"1").await;
    node.mounts.leave_dirty("agent-1", "late.txt", b"2");
    node.mounts.take_log();
    (t, daemon)
}

/// Let the clocks pass the end of the grant, which the daemon notices by itself.
fn end_grant(t: &mut Timed) {
    let end = t.grant.1;
    t.host.set(end);
    t.server.set(end);
    t.grant = (end, end + 10 * 86_400);
}

/// Whether the Space reports itself as mounted, and what it says is lost.
async fn status(daemon: &RunningDaemon) -> (bool, Option<String>) {
    let request = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    let answer = ipc_request(daemon.control_socket(), &request).await;
    match answer.unwrap() {
        SpaceIpcResponse::Status {
            mounted,
            lost_writes,
            ..
        } => (mounted, lost_writes),
        other => panic!("expected a status, got {other:?}"),
    }
}

async fn unmount(daemon: &RunningDaemon, force: bool) -> SpaceIpcResponse {
    let request = SpaceIpcRequest::Unmount {
        ipc_version: IPC_VERSION_V1,
        force,
        offline: false,
        discard: false,
    };
    ipc_request(daemon.control_socket(), &request)
        .await
        .unwrap()
}

async fn until_unmounted(daemon: &RunningDaemon) {
    wait_until(PATIENCE, || async { !status(daemon).await.0 }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_back_that_outlasts_the_grant_for_long_loses_nothing() {
    let node = Node::new().await;
    let limit = Duration::from_secs(60);
    let (mut t, daemon) = with_late_file(0xE0, &node, limit).await;
    let (mut client, root) = node.mounts.client().await;
    let slow = node.mounts.writing_back.lock().await;
    let begun = Instant::now();
    end_grant(&mut t);
    wait_until(PATIENCE, || async {
        !daemon.daemon().has_live_subkeys().await
    })
    .await;

    // Everything that gives access to the bucket or to others is gone, and nothing is shown.
    assert!(!daemon.daemon().content().has_active_creds());
    let edits = client.lookup(&root, "ws").await.1.unwrap();
    let edits = client.lookup(&edits, "agent-1").await.1.unwrap();
    let file = client.lookup(&edits, "edit.txt").await.1.unwrap();
    let (refused, shown) = client.read_file(&file, 0, 16).await;
    assert_eq!((refused, shown), (NfsStat3::Acces as u32, Vec::new()));

    // Requests are answered meanwhile, and nothing cuts the write-back short.
    assert_eq!(status(&daemon).await, (true, None));
    let SpaceIpcResponse::Error {
        code,
        reason: early,
    } = t.attach_space(&daemon).await
    else {
        panic!("attached although the store is in use");
    };
    assert_eq!(code, SpaceIpcErrorCode::Io);
    assert!(early.contains("still being stored"), "{early}");
    refusal(unmount(&daemon, false).await);
    let long = Duration::from_secs(OS_UNMOUNT_TIMEOUT_SECONDS + 1);
    sleep(long.saturating_sub(begun.elapsed())).await;
    assert!(!node.mounts.take_log().contains(&"force"));
    drop(slow);

    until_unmounted(&daemon).await;
    assert!(!node.mounts.take_log().contains(&"force"));
    assert_eq!(status(&daemon).await, (false, None));
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert!(t.has_file(&daemon, "edit.txt").await);
    assert!(t.has_file(&daemon, "late.txt").await);
    assert_eq!(unmount(&daemon, false).await, unmounted_clean());
    daemon.wait().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_back_without_an_end_is_cut_off_and_the_user_is_told() {
    let node = Node::new().await;
    let limit = Duration::from_secs(1);
    let (mut t, daemon) = with_late_file(0xE1, &node, limit).await;
    let never = node.mounts.writing_back.lock().await;
    end_grant(&mut t);
    until_unmounted(&daemon).await;
    assert_eq!(node.mounts.take_log().last(), Some(&"force"));
    let lost = status(&daemon).await.1.expect("something is lost");
    let mountpoint = t.mountpoint.as_ref().unwrap().display().to_string();
    assert!(lost.contains(&mountpoint), "{lost}");
    assert!(lost.contains("took too long"), "{lost}");
    node.mounts.forget_dirty();
    drop(never);

    // Whoever mounts the Space again hears of it, too.
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(status(&daemon).await, (true, Some(lost)));
    assert!(t.has_file(&daemon, "edit.txt").await);
    assert!(!t.has_file(&daemon, "late.txt").await);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// Edits that need content that is not on this host are refused once the grant has ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_refused_after_the_grant_is_reported_and_the_rest_is_kept() {
    let node = Node::new().await;
    let limit = Duration::from_secs(60);
    let (mut t, daemon) = with_late_file(0xE2, &node, limit).await;
    node.mounts.refuse_pages(true);
    end_grant(&mut t);
    until_unmounted(&daemon).await;
    assert!(!node.mounts.take_log().contains(&"force"));
    let lost = status(&daemon).await.1.expect("something is lost");
    assert!(lost.contains("refused some of it"), "{lost}");
    node.mounts.refuse_pages(false);
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert!(t.has_file(&daemon, "late.txt").await);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// Whoever saw the grant live a moment ago has written nothing back, and must not go on as if it
/// had.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn callers_that_meet_the_end_of_a_grant_do_not_cut_the_write_back_short() {
    const CALLERS: usize = 32;
    for seed in 0..20 {
        let node = Node::new().await;
        let limit = Duration::from_secs(60);
        let (mut t, daemon) = with_late_file(seed, &node, limit).await;
        let slow = node.mounts.writing_back.lock().await;
        let mut callers = tokio::task::JoinSet::new();
        for _ in 0..CALLERS {
            let daemon = Arc::clone(daemon.daemon());
            callers.spawn(async move {
                while daemon.has_live_subkeys().await {
                    daemon.evict_ended_grant_if_needed().await;
                }
            });
        }
        sleep(Duration::from_millis(20)).await;
        end_grant(&mut t);
        wait_until(PATIENCE, || async {
            !daemon.daemon().has_live_subkeys().await
        })
        .await;
        sleep(Duration::from_millis(50)).await;
        assert!(!node.mounts.take_log().contains(&"force"), "round {seed}");
        drop(slow);
        until_unmounted(&daemon).await;
        while callers.join_next().await.is_some() {}
        assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
        assert!(t.has_file(&daemon, "late.txt").await);
        daemon.shutdown().await.unwrap();
        node.kleyad.stop().await;
    }
}

/// Linux tells of a refusal once only, and whoever hears of it may not be there at the end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_is_reported_although_the_one_who_heard_of_it_gave_up() {
    for (seed, is_early) in [(0xF0, false), (0xF1, true)] {
        let node = Node::new().await;
        let limit = Duration::from_secs(60);
        let (mut t, daemon) = with_late_file(seed, &node, limit).await;
        node.mounts.refuse_pages(true);
        if is_early {
            t.host.set(t.grant.1 - 1);
            daemon.daemon().write_back_before_expiry().await;
            node.mounts.refuse_pages(false);
            assert_eq!(status(&daemon).await.1, None);
            end_grant(&mut t);
        } else {
            let slow = node.mounts.unmounting.lock().await;
            end_grant(&mut t);
            // The first to notice the end, which waits for a while.
            assert_eq!(status(&daemon).await.1, None);
            node.mounts.refuse_pages(false);
            drop(slow);
        }
        until_unmounted(&daemon).await;
        let lost = status(&daemon).await.1.expect("something is lost");
        assert!(lost.contains("refused some of it"), "{lost}");
        daemon.shutdown().await.unwrap();
        node.kleyad.stop().await;
    }
}

/// Only what was written later can be lost then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_is_lost_if_only_the_unmount_fails() {
    let node = Node::new().await;
    let limit = Duration::from_secs(1);
    let (mut t, daemon) = with_late_file(0xF2, &node, limit).await;
    let never = node.mounts.unmounting.lock().await;
    end_grant(&mut t);
    wait_until(PATIENCE, || async {
        node.mounts.take_log().contains(&"force")
    })
    .await;
    drop(never);
    until_unmounted(&daemon).await;
    // `sync` of macOS does not wait, so only the unmount could have told.
    let lost = status(&daemon).await.1;
    assert_eq!(lost.is_some(), cfg!(target_os = "macos"), "{lost:?}");
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert!(t.has_file(&daemon, "late.txt").await);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_does_not_wait_for_the_last_writes() {
    let node = Node::new().await;
    let limit = Duration::from_secs(60);
    let (mut t, daemon) = with_late_file(0xF3, &node, limit).await;
    let slow = node.mounts.writing_back.lock().await;
    end_grant(&mut t);
    let workspace = WorkspaceName::new("agent-1").unwrap();
    let flushed = timeout(PATIENCE, daemon.daemon().flush_workspace(&workspace)).await;
    let refused = flushed.expect("it waits").unwrap_err();
    assert!(
        matches!(refused, SpaceError::GrantExpired { .. }),
        "{refused}"
    );
    drop(slow);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_that_is_stopped_after_the_grant_first_stores_what_was_written() {
    let node = Node::new().await;
    let limit = Duration::from_secs(60);
    let (mut t, daemon) = with_late_file(0xE3, &node, limit).await;
    let slow = node.mounts.writing_back.lock().await;
    end_grant(&mut t);
    wait_until(PATIENCE, || async {
        !daemon.daemon().has_live_subkeys().await
    })
    .await;
    let stopping = tokio::spawn(daemon.shutdown());
    sleep(Duration::from_secs(1)).await;
    assert!(!stopping.is_finished());
    drop(slow);
    timeout(PATIENCE, stopping).await.unwrap().unwrap().unwrap();
    assert!(!node.mounts.take_log().contains(&"force"));

    let daemon = t.start(&node).await;
    assert!(t.has_file(&daemon, "late.txt").await);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forced_unmount_does_not_wait_for_a_slow_write_back() {
    let node = Node::new().await;
    let limit = Duration::from_secs(60);
    let (mut t, daemon) = with_late_file(0xE4, &node, limit).await;
    let _never = node.mounts.writing_back.lock().await;
    end_grant(&mut t);
    let SpaceIpcResponse::Unmounted {
        store_retained,
        lost_writes,
        ..
    } = unmount(&daemon, true).await
    else {
        panic!("not unmounted");
    };
    assert!(store_retained);
    let lost = lost_writes.expect("something is lost");
    assert!(lost.contains("was unmounted before"), "{lost}");
    assert_eq!(node.mounts.take_log().last(), Some(&"force"));
    let _ = timeout(PATIENCE, daemon.wait()).await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_kernel_is_asked_to_write_back_shortly_before_the_grant_ends() {
    let lead = EARLY_WRITE_BACK_LEAD_SECONDS;
    for (seed, before_end, expected) in [
        (0xE5, lead + 1, false),
        (0xE6, lead, true),
        (0xE7, 1, true),
        (0xE8, 0, false),
    ] {
        let node = Node::new().await;
        let limit = Duration::from_secs(60);
        let (t, daemon) = with_late_file(seed, &node, limit).await;
        // The daemon's own tasks see no other time than this one.
        t.host.set(t.grant.1 - before_end);
        if before_end > 0 {
            daemon.daemon().write_back_before_expiry().await;
            assert_eq!(t.has_file(&daemon, "late.txt").await, expected);
            assert!(node.mounts.mounted().is_some());
        } else {
            // What happens then is the end of the grant and nothing else.
            daemon.daemon().evict_ended_grant_if_needed().await;
            daemon.daemon().write_back_before_expiry().await;
            assert_eq!(node.mounts.take_log(), ["write back", "unmount"]);
        }
        daemon.shutdown().await.unwrap();
        node.kleyad.stop().await;
    }
}

/// Write a file in `shared/`, whose content is stored in the background.
async fn write_shared(client: &mut RpcClient, root: &[u8], name: &str, bytes: &[u8]) {
    let shared = client.lookup(root, "shared").await.1.unwrap();
    let (created, file) = client.create_unchecked(&shared, name).await;
    assert_eq!(created, 0, "{name}");
    assert_eq!(client.write_file(&file.unwrap(), 0, bytes).await.0, 0);
}

/// Nothing is published without a grant. A name that only the bucket can give is refused then, and
/// what is written to files is kept for the next grant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_files_that_are_written_after_the_grant_are_published_with_the_next() {
    let (node, other) = (Node::new().await, Node::new().await);
    let limit = Duration::from_secs(60);
    let (mut t, daemon) = with_late_file(0xF4, &node, limit).await;
    let (mut client, root) = node.mounts.client().await;
    write_shared(&mut client, &root, "file", b"before").await;
    Box::pin(daemon.daemon().publish_shared()).await.unwrap();
    let roots = t.store.list("roots/").await.unwrap();
    assert_ne!(roots.len(), 0);

    let slow = node.mounts.writing_back.lock().await;
    end_grant(&mut t);
    wait_until(PATIENCE, || async {
        !daemon.daemon().has_live_subkeys().await
    })
    .await;
    write_shared(&mut client, &root, "file", b"after!").await;
    write_shared(&mut client, &root, "late", b"late").await;
    let shared = client.lookup(&root, "shared").await.1.unwrap();
    let exclusive = client.create_exclusive(&shared, "lock", [7; 8]).await.0;
    let made = client.mkdir(&shared, "dir").await.0;
    let renamed = client.rename(&shared, "file", &shared, "moved").await.0;
    let removed = client.remove(&shared, "file").await;
    let refused = NfsStat3::Io as u32;
    assert_eq!((exclusive, made), (refused, refused));
    assert_eq!((renamed, removed), (refused, refused));
    Box::pin(daemon.daemon().publish_shared())
        .await
        .unwrap_err();
    assert_eq!(t.store.list("roots/").await.unwrap(), roots);
    drop(slow);
    until_unmounted(&daemon).await;

    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    Box::pin(daemon.daemon().publish_shared()).await.unwrap();
    t.mountpoint = None;
    let reader = t.start(&other).await;
    Box::pin(reader.daemon().publish_shared()).await.unwrap();
    let vfs = reader.daemon().vfs().await.unwrap();
    for (path, expected) in [
        ("shared/file", Some("after!")),
        ("shared/late", Some("late")),
        ("shared/lock", None),
        ("shared/dir", None),
        ("shared/moved", None),
    ] {
        let found = match vfs.lookup_rel_path(path).unwrap() {
            Some(file) => Some(vfs.read(file, 0, 64).await.unwrap().data),
            None => None,
        };
        assert_eq!(found.as_deref(), expected.map(str::as_bytes), "{path}");
    }
    drop(vfs);
    for (daemon, node) in [(daemon, node), (reader, other)] {
        daemon.shutdown().await.unwrap();
        node.kleyad.stop().await;
    }
}
