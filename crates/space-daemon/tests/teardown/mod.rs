//! Unmount, daemon stop, forced unmount and grant expiry, and attaching again after them.
//! [`FakeMounts`](super::mounts::FakeMounts) stands in for the kernel.

use super::{
    build_custom_attach_request, hydration_rules::hydration_status, nfs_client::RpcClient,
    open_record, published_clean, refusal, unmounted_clean, wait_until, without_times, Node, Timed,
    LEASE_AAD,
};
use kleya_ipc::{read_frame, write_frame};
use space_core::{
    crypto::{s3_keys, seal_credentials},
    limits::{IPC_VERSION_V1, LEASE_HEARTBEAT_SECONDS, LEASE_STRICT_GRACE_SECONDS},
    model::{
        DurabilityStatus, GrantRole, LeaseMode, MountSupport, SpaceIpcErrorCode, SpaceIpcRequest,
        SpaceIpcResponse, WorkspaceDurability, WorkspaceFlushState, WorkspaceLease,
        WorkspaceLeaseState, WorkspaceName,
    },
    ports::{Clock as _, ObjectStore, PutCondition},
};
use space_daemon::{ipc::ipc_request, limits::IPC_CONNECTIONS_MAX, run::RunningDaemon};
use space_nfs::proto::{nfs_proc, CreateHow3, NfsStat3, SAttr3, NFS_PROGRAM};
use std::{
    io::{Read as _, Write as _},
    sync::atomic::Ordering,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt},
    net::UnixStream,
    time::{timeout, Instant},
};

const PATIENCE: Duration = Duration::from_secs(20);

/// A Space that is mounted on `node`, with `agent-1` attached.
async fn mounted(seed: u8, node: &Node) -> (Timed, RunningDaemon) {
    let mut t = Timed::plain(seed);
    t.mountpoint = Some(node.tmp.path().join("mnt"));
    let daemon = t.start(node).await;
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    assert!(node.mounts.mounted().is_some());
    node.mounts.take_log();
    (t, daemon)
}

async fn send(daemon: &RunningDaemon, request: &SpaceIpcRequest) -> SpaceIpcResponse {
    ipc_request(daemon.control_socket(), request).await.unwrap()
}

async fn unmount(daemon: &RunningDaemon, force: bool, offline: bool) -> SpaceIpcResponse {
    let request = SpaceIpcRequest::Unmount {
        ipc_version: IPC_VERSION_V1,
        force,
        offline,
        discard: false,
    };
    send(daemon, &request).await
}

/// Whether the Space reports itself as mounted, and its leased workspaces.
async fn status(daemon: &RunningDaemon) -> (bool, Vec<String>) {
    let request = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    let answer = send(daemon, &request).await;
    let SpaceIpcResponse::Status {
        mounted,
        mountpoint,
        leased_workspaces,
        ..
    } = answer
    else {
        panic!("expected a status, got {answer:?}");
    };
    assert!(mountpoint.is_some());
    let names = leased_workspaces.iter().map(ToString::to_string).collect();
    (mounted, names)
}

fn io_failure(response: SpaceIpcResponse) -> String {
    match response {
        SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Io,
            reason,
        } => reason,
        other => panic!("expected an I/O failure, got {other:?}"),
    }
}

/// Files out of `names` that a new host finds in the stored snapshot of `agent-1`.
async fn stored_files(t: &Timed, names: &[&str]) -> Vec<String> {
    let node = Node::new().await;
    let daemon = t.start(&node).await;
    assert_eq!(t.attach_ws(&daemon, true).await, SpaceIpcResponse::Ok);
    let mut found = Vec::new();
    for name in names {
        if t.has_file(&daemon, name).await {
            found.push((*name).to_owned());
        }
    }
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
    found
}

/// Files in the snapshot that the lease of `agent-1` names.
async fn stored_names(t: &Timed) -> Vec<String> {
    let snapshot = t.stored_lease().await.1.root_snapshot;
    let read = super::collection::files_of(t.store.as_ref(), &t.auth.keys, &snapshot);
    read.await.unwrap().into_keys().collect()
}

/// Let the grant of `daemon` expire, and give `t` one that is valid from then on.
async fn expire_grant(t: &mut Timed, daemon: &RunningDaemon) {
    let end = t.grant.1;
    t.host.set(end);
    t.server.set(end);
    daemon.daemon().evict_ended_grant_if_needed().await;
    t.grant = (end, end + 10 * 86_400);
}

/// Attach again, with `workspace` named in the request.
async fn attach_with(t: &Timed, daemon: &RunningDaemon, name: Option<&str>) -> SpaceIpcResponse {
    let mut request = t.attach_request(&t.enroll(daemon).await);
    if let SpaceIpcRequest::AttachGrant {
        workspace,
        headless,
        ..
    } = &mut request
    {
        // Without a mountpoint, it is mounted where it was.
        *headless = false;
        *workspace = name.map(|name| WorkspaceName::new(name).unwrap());
    }
    send(daemon, &request).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn data_in_the_kernels_cache_is_stored_by_every_teardown() {
    for (seed, how, busy) in [
        (0xB0, "unmount", false),
        (0xB1, "force", true),
        (0xB2, "stop", false),
        (0xB3, "stop", true),
    ] {
        let node = Node::new().await;
        let (t, daemon) = mounted(seed, &node).await;
        t.write(&daemon, "edited.txt", b"1").await;
        node.mounts.leave_dirty("agent-1", "late.txt", b"2");
        node.mounts.set_busy(busy);
        if how == "stop" {
            daemon.shutdown().await.unwrap();
        } else {
            let answer = unmount(&daemon, how == "force", false).await;
            assert_eq!(answer, unmounted_clean());
            daemon.wait().await.unwrap();
        }
        let steps = ["write back", "unmount", "force"];
        assert_eq!(node.mounts.take_log(), steps[..2 + usize::from(busy)]);
        assert_eq!(t.stored_lease().await.1.holder, None);
        assert_eq!(t.store.list("peers/").await.unwrap(), Vec::new());
        let runs = std::fs::read_dir(node.state_dir().join("alpha")).unwrap();
        let runs = runs.flatten().filter(|entry| entry.path().is_dir());
        assert_eq!(runs.count(), 0, "local data is left");

        node.mounts.set_busy(false);
        let files = ["edited.txt", "late.txt"];
        assert_eq!(stored_files(&t, &files).await, files, "{how}");
        node.kleyad.stop().await;
    }
}

/// A program that has closed its file may rely on it, although the kernel sends pages later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_flush_and_a_release_store_what_the_kernel_has_not_sent_yet() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xBF, &node).await;
    let (ipc_version, workspace) = (IPC_VERSION_V1, t.ws.clone());
    let flush = SpaceIpcRequest::WsFlush {
        ipc_version,
        workspace: workspace.clone(),
    };
    node.mounts.leave_dirty("agent-1", "first.txt", b"1");
    assert_eq!(send(&daemon, &flush).await, SpaceIpcResponse::Ok);
    assert_eq!(node.mounts.take_log(), ["write back"]);
    assert_eq!(stored_names(&t).await, ["first.txt"]);

    node.mounts.leave_dirty("agent-1", "second.txt", b"2");
    let release = SpaceIpcRequest::WsRelease {
        ipc_version,
        workspace,
    };
    assert_eq!(send(&daemon, &release).await, SpaceIpcResponse::Ok);
    assert_eq!(node.mounts.take_log(), ["write back"]);
    assert_eq!(stored_names(&t).await, ["first.txt", "second.txt"]);
    assert_eq!(status(&daemon).await, (true, Vec::new()));

    // There is nothing to flush any more.
    let refused = send(&daemon, &flush).await;
    let SpaceIpcResponse::Error { reason, .. } = refused else {
        panic!("a workspace that is not held was flushed: {refused:?}");
    };
    assert!(reason.contains("agent-1"), "{reason}");
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_mountpoint_stops_an_unmount_with_nothing_changed() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xB4, &node).await;
    let (mut client, root) = node.mounts.client().await;
    let before = t.stored_lease().await.0;
    node.mounts.set_busy(true);
    for offline in [false, true] {
        let reason = io_failure(unmount(&daemon, false, offline).await);
        assert!(reason.ends_with("the mountpoint is busy"), "{reason}");
        assert_eq!(status(&daemon).await, (true, vec!["agent-1".into()]));
        assert_eq!(t.stored_lease().await.0, before);
        assert_eq!(client.fsstat(&root).await, 0);
        t.write(&daemon, "after.txt", b"still writable").await;
    }
    assert_eq!(t.store.list("peers/").await.unwrap().len(), 1);

    node.mounts.set_busy(false);
    assert_eq!(unmount(&daemon, false, false).await, unmounted_clean());
    daemon.wait().await.unwrap();
    assert_eq!(stored_files(&t, &["after.txt"]).await, ["after.txt"]);
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_flush_leaves_the_space_attached_and_the_unmount_can_be_repeated() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xB5, &node).await;
    let token = node.mounts.mounted().unwrap().token;
    let (mut client, _) = node.mounts.client().await;
    node.mounts.leave_dirty("agent-1", "edit.txt", b"1");
    let fail_to_store = || async {
        t.store.inner.set_offline(true);
        let reason = io_failure(unmount(&daemon, false, false).await);
        t.store.inner.set_offline(false);
        assert!(reason.contains("no longer mounted"), "{reason}");
        assert_eq!(status(&daemon).await, (false, vec!["agent-1".into()]));
        assert_eq!(daemon.daemon().nfs_address().await, None);
        assert!(node.mounts.mounted().is_none());
    };
    fail_to_store().await;
    let closed = client.exchange(NFS_PROGRAM, nfs_proc::NULL, &[]).await;
    assert_eq!(closed, None);

    // The mount command fails, and nothing is lost.
    node.mounts.refuse_mount(true);
    io_failure(t.attach_space(&daemon).await);
    assert_eq!(status(&daemon).await, (false, vec!["agent-1".into()]));
    node.mounts.refuse_mount(false);
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(status(&daemon).await, (true, vec!["agent-1".into()]));
    assert!(t.has_file(&daemon, "edit.txt").await);
    assert_ne!(node.mounts.mounted().unwrap().token, token);

    fail_to_store().await;
    node.mounts.take_log();
    assert_eq!(unmount(&daemon, false, false).await, unmounted_clean());
    assert!(
        node.mounts.take_log().is_empty(),
        "it was unmounted already"
    );
    daemon.wait().await.unwrap();
    assert_eq!(stored_files(&t, &["edit.txt"]).await, ["edit.txt"]);
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forced_unmount_answers_stale_until_open_files_have_failed() {
    let node = Node::new().await;
    let (_t, daemon) = mounted(0xB6, &node).await;
    let (mut client, root) = node.mounts.client().await;
    node.mounts.set_busy(true);
    let started = Instant::now();
    let socket = daemon.control_socket().to_path_buf();
    let forced = tokio::spawn(async move {
        let request = SpaceIpcRequest::Unmount {
            ipc_version: IPC_VERSION_V1,
            force: true,
            offline: false,
            discard: false,
        };
        ipc_request(&socket, &request).await.unwrap()
    });
    let mut last_stale = None;
    let mut handle = space_nfs::xdr::XdrWriter::new();
    handle.write_opaque(&root);
    let handle = handle.into_bytes();
    let watch = async {
        while let Some(reply) = client
            .exchange(NFS_PROGRAM, nfs_proc::GETATTR, &handle)
            .await
        {
            if reply.ends_with(&(NfsStat3::Stale as u32).to_be_bytes()) {
                last_stale = Some(started.elapsed());
            } else {
                assert_eq!(last_stale, None, "the server served again");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    timeout(PATIENCE, watch).await.unwrap();
    assert!(last_stale.unwrap() >= Duration::from_millis(1_900));
    assert!(started.elapsed() >= Duration::from_secs(2));
    assert_eq!(forced.await.unwrap(), unmounted_clean());
    daemon.wait().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn credentials_that_ended_are_wiped_although_nobody_asks_and_the_grant_goes_on() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xB9, &node).await;
    let now = t.host.now_unix();
    let packet = serde_json::json!({
        "generation": 1, "expires": now + 60, "values": { "NPM_TOKEN": "example" },
    });
    let packet = serde_json::to_vec(&packet).unwrap();
    let (keys, id) = (&t.auth.keys, t.auth.config.space_id);
    let sealed = seal_credentials(keys, &t.auth.root, id, 1, now + 60, &packet).unwrap();
    let install = SpaceIpcRequest::InstallCreds {
        ipc_version: IPC_VERSION_V1,
        sealed,
        persist_s3: false,
    };
    assert_eq!(send(&daemon, &install).await, SpaceIpcResponse::Ok);
    assert!(daemon.daemon().content().has_active_creds());

    t.host.set(now + 60);
    t.server.set(now + 60);
    // The timer of the daemon does it. This test calls nothing that would.
    let wiped = || async { !daemon.daemon().content().has_active_creds() };
    wait_until(PATIENCE, wiped).await;
    assert!(daemon.daemon().has_live_subkeys().await);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_grant_unmounts_the_space_and_keeps_only_encrypted_edits() {
    let node = Node::new().await;
    let (mut t, daemon) = mounted(0xB7, &node).await;
    let (mut client, _) = node.mounts.client().await;
    t.write(&daemon, "edit.txt", b"1").await;
    node.mounts.leave_dirty("agent-1", "late.txt", b"2");
    let store = daemon.daemon().local_store().await.unwrap();
    let before = t.enroll(&daemon).await;
    expire_grant(&mut t, &daemon).await;

    assert_eq!(node.mounts.take_log(), ["write back", "unmount"]);
    let closed = client.exchange(NFS_PROGRAM, nfs_proc::NULL, &[]).await;
    assert_eq!(closed, None);
    assert!(store.is_locked() && store.get_inode(1).is_err());
    assert!(!daemon.daemon().has_live_subkeys().await);
    assert!(!daemon.daemon().content().has_active_creds());
    assert!(daemon.daemon().vfs().await.is_none());
    assert_eq!(daemon.daemon().nfs_address().await, None);
    assert_eq!(status(&daemon).await, (false, vec!["agent-1".into()]));
    assert!(refusal(t.sign(&daemon, b"payload").await).contains("expired"));

    let after = t.enroll(&daemon).await;
    let keys = |info: &SpaceIpcResponse| match info {
        SpaceIpcResponse::EnrollInfo {
            member_public_key,
            mlkem768_encaps_key_b64,
            ..
        } => (member_public_key.clone(), mlkem768_encaps_key_b64.clone()),
        other => panic!("expected EnrollInfo, got {other:?}"),
    };
    assert_eq!(keys(&before).0, keys(&after).0);
    assert_ne!(keys(&before).1, keys(&after).1);
    refusal(send(&daemon, &t.attach_request(&before)).await);
    assert!(store.is_locked(), "a refused grant unlocked the store");
    assert_eq!(t.enroll(&daemon).await, after);

    let reason = refusal(unmount(&daemon, false, false).await);
    assert!(reason.contains("grant expired"), "{reason}");
    assert!(reason.contains("--offline"), "{reason}");
    assert_eq!(status(&daemon).await, (false, vec!["agent-1".into()]));

    // The edits stay on this host only, and the stored lease still names it.
    let kept = SpaceIpcResponse::Unmounted {
        store_retained: true,
        durability: Some(DurabilityStatus {
            workspaces: vec![WorkspaceDurability {
                workspace: t.ws.clone(),
                state: WorkspaceFlushState::Suspended,
                unflushed_files: 2,
                unflushed_bytes: 2,
                last_flush_at: None,
                last_error: None,
            }],
            unpublished_areas: Vec::new(),
            ..published_clean()
        }),
        stuck_mount: None,
        lost_writes: None,
        refused_writes: Vec::new(),
        refused_writes_left_out: 0,
        host_files_left: None,
    };
    assert_eq!(unmount(&daemon, false, true).await, kept);
    assert_eq!(daemon.wait().await.unwrap(), Some(node.store_dir()));
    assert!(t.stored_lease().await.1.holder.is_some());
    let files = ["edit.txt", "late.txt"];
    assert_eq!(stored_files(&t, &files).await, Vec::<String>::new());
    node.kleyad.stop().await;
}

/// A trial takes seconds, and an answer with the keys from before it could not be used.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grant_that_ends_during_a_trial_leaves_an_answer_that_can_be_used() {
    let node = Node::new().await;
    let unknown = MountSupport::failed("no answer in time");
    node.mounts.will_support([unknown.clone(), unknown]);
    let (mut t, daemon) = mounted(0xD7, &node).await;
    let trials = node.mounts.trials();
    let trial = node.mounts.trying.lock().await;
    let request = SpaceIpcRequest::EnrollInfo {
        ipc_version: IPC_VERSION_V1,
    };
    let asked = send(&daemon, &request);
    let expired = async {
        wait_until(PATIENCE, || async { node.mounts.trials() > trials }).await;
        expire_grant(&mut t, &daemon).await;
        drop(trial);
    };
    let (enrolled, ()) = tokio::join!(asked, expired);
    let answer = send(&daemon, &t.attach_request(&enrolled)).await;
    assert_eq!(answer, SpaceIpcResponse::Ok);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_suspended_space_continues_with_its_unflushed_edits() {
    let node = Node::new().await;
    let (mut t, daemon) = mounted(0xB8, &node).await;
    let epoch = t.stored_lease().await.1.epoch;
    let mut files = Vec::new();
    for (round, workspace) in [None, Some("agent-1"), Some("agent-2")].iter().enumerate() {
        let name = format!("edit-{round}.txt");
        t.write(&daemon, &name, b"1").await;
        files.push(name);
        let late = format!("late-{round}.txt");
        node.mounts.leave_dirty("agent-1", &late, b"2");
        files.push(late);

        expire_grant(&mut t, &daemon).await;
        // Without the keys no lease can be checked.
        let ask = SpaceIpcRequest::WsLease {
            ipc_version: IPC_VERSION_V1,
            workspace: WorkspaceName::new("agent-1").unwrap(),
        };
        let state = WorkspaceLeaseState::Absent;
        let told = send(&daemon, &ask).await;
        assert_eq!(told, SpaceIpcResponse::WsLease { state });
        // A plain unmount would lose the edits, so it is refused and changes nothing.
        let reason = refusal(unmount(&daemon, false, false).await);
        assert!(reason.contains("grant expired"), "{reason}");
        assert!(!status(&daemon).await.0);
        // Without a grant there are no sources, but the cache is still here.
        let hydration = hydration_status(&daemon).await;
        assert_eq!((hydration.site, hydration.sources), (None, Vec::new()));
        assert!(hydration.cache.limit_bytes > 0);
        // The previous mountpoint is used if the request names none.
        let mountpoint = t.mountpoint.take();
        let answer = attach_with(&t, &daemon, *workspace).await;
        assert_eq!(answer, SpaceIpcResponse::Ok);
        t.mountpoint = mountpoint;
        assert!(status(&daemon).await.0);
        for name in &files {
            assert!(
                t.has_file(&daemon, name).await,
                "{name} after {workspace:?}"
            );
        }
        // The workspace is writable, whether or not the request named it.
        t.write(&daemon, "again.txt", b"3").await;
    }
    daemon.daemon().flush_workspace(&t.ws).await.unwrap();
    assert_eq!(t.stored_lease().await.1.epoch, epoch);
    let both = vec!["agent-1".into(), "agent-2".into()];
    assert_eq!(status(&daemon).await, (true, both));
    assert!(matches!(
        t.sign(&daemon, b"tree 0\n").await,
        SpaceIpcResponse::CommitSigned { .. }
    ));

    assert_eq!(unmount(&daemon, false, false).await, unmounted_clean());
    daemon.wait().await.unwrap();
    let names: Vec<&str> = files.iter().map(String::as_str).collect();
    assert_eq!(stored_files(&t, &names).await, files);
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_expired_space_with_open_files_answers_stale_until_it_is_attached_again() {
    let node = Node::new().await;
    let (mut t, daemon) = mounted(0xB9, &node).await;
    let (mut client, root) = node.mounts.client().await;
    t.write(&daemon, "edit.txt", b"1").await;
    node.mounts.set_busy(true);
    node.mounts.refuse_force(true);
    let store = daemon.daemon().local_store().await.unwrap();
    expire_grant(&mut t, &daemon).await;
    assert_eq!(node.mounts.take_log(), ["write back", "unmount", "force"]);
    assert!(store.is_locked());
    assert_eq!(client.fsstat(&root).await, NfsStat3::Stale as u32);

    // The old mount has to go first.
    io_failure(t.attach_space(&daemon).await);
    assert!(store.is_locked());
    assert_eq!(client.fsstat(&root).await, NfsStat3::Stale as u32);
    node.mounts.refuse_force(false);
    node.mounts.take_log();
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(node.mounts.take_log(), ["force", "mount"]);
    let closed = client.exchange(NFS_PROGRAM, nfs_proc::NULL, &[]).await;
    assert_eq!(closed, None);
    let (mut client, new_root) = node.mounts.client().await;
    assert_eq!(client.fsstat(&new_root).await, 0);
    assert_eq!(client.fsstat(&root).await, NfsStat3::Stale as u32);
    assert!(t.has_file(&daemon, "edit.txt").await);

    node.mounts.set_busy(false);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_that_another_host_took_is_quarantined_when_it_is_attached_again() {
    for (seed, suspended) in [(0xBA, true), (0xBB, false)] {
        let node = Node::new().await;
        let (mut t, daemon) = mounted(seed, &node).await;
        let epoch = t.stored_lease().await.1.epoch;
        t.write(&daemon, "edit.txt", b"1").await;
        if suspended {
            expire_grant(&mut t, &daemon).await;
        }
        let other_node = Node::new().await;
        let other = t.start(&other_node).await;
        assert_eq!(t.attach_ws(&other, true).await, SpaceIpcResponse::Ok);
        let taken = t.stored_lease().await.0;

        let answer = attach_with(&t, &daemon, Some("agent-1")).await;
        let SpaceIpcResponse::Error { code, reason } = answer else {
            panic!("expected a fence, got {answer:?}");
        };
        assert_eq!(code, SpaceIpcErrorCode::Fenced, "{reason}");
        assert_eq!(t.stored_lease().await.0, taken);
        assert_eq!(status(&daemon).await, (true, Vec::new()));
        let vfs = daemon.daemon().vfs().await.unwrap();
        let kept = format!("ws/.quarantine/agent-1@epoch-{epoch}/edit.txt");
        assert!(vfs.lookup_rel_path(&kept).unwrap().is_some());
        assert!(!t.has_file(&daemon, "edit.txt").await);
        drop(vfs);

        other.shutdown().await.unwrap();
        daemon.shutdown().await.unwrap();
        other_node.kleyad.stop().await;
        node.kleyad.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attaching_a_held_workspace_keeps_its_tree_and_records_the_new_mode() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xBC, &node).await;
    t.write(&daemon, "edit.txt", b"1").await;
    let (before, lease) = t.stored_lease().await;
    assert_eq!(lease.mode, LeaseMode::Optimistic);
    for takeover in [false, true] {
        let request = SpaceIpcRequest::WsAttach {
            ipc_version: IPC_VERSION_V1,
            workspace: t.ws.clone(),
            mode: Some(LeaseMode::Strict),
            takeover,
        };
        assert_eq!(send(&daemon, &request).await, SpaceIpcResponse::Ok);
        assert!(t.has_file(&daemon, "edit.txt").await);
        assert_eq!(t.stored_lease().await.0, before);
    }

    // A renewed grant that names the workspace without a mode keeps the last one.
    let token = node.mounts.mounted().unwrap().token;
    let answer = attach_with(&t, &daemon, Some("agent-1")).await;
    assert_eq!(answer, SpaceIpcResponse::Ok);
    assert_eq!(node.mounts.mounted().unwrap().token, token);
    assert!(
        node.mounts.take_log().is_empty(),
        "a renewal does not mount"
    );
    assert!(t.has_file(&daemon, "edit.txt").await);
    daemon.daemon().flush_workspace(&t.ws).await.unwrap();
    let after = t.stored_lease().await.1;
    assert_eq!((after.epoch, after.mode), (lease.epoch, LeaseMode::Strict));
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_outside_the_new_grant_is_stored_and_read_only() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xBD, &node).await;
    t.write(&daemon, "edit.txt", b"1").await;
    // The kernel would write this back only after the workspace has become read-only.
    node.mounts.leave_dirty("agent-1", "dirty.txt", b"2");
    let mut narrow = build_custom_attach_request(
        &t.auth,
        &t.enroll(&daemon).await,
        GrantRole::Writer,
        vec![WorkspaceName::new("agent-2").unwrap()],
        t.grant.0,
        t.grant.1,
    );
    if let SpaceIpcRequest::AttachGrant { headless, .. } = &mut narrow {
        *headless = false;
    }
    assert_eq!(send(&daemon, &narrow).await, SpaceIpcResponse::Ok);
    assert_eq!(status(&daemon).await, (true, vec!["agent-1".into()]));
    let ipc_version = IPC_VERSION_V1;
    let answer = send(&daemon, &SpaceIpcRequest::Status { ipc_version }).await;
    let SpaceIpcResponse::Status { durability, .. } = answer else {
        panic!("expected a status, got {answer:?}");
    };
    let [held] = &durability.unwrap().workspaces[..] else {
        panic!("one workspace is held");
    };
    assert!(!held.has_unflushed_edits(), "{held:?}");
    assert!(t.has_file(&daemon, "dirty.txt").await);
    let vfs = daemon.daemon().vfs().await.unwrap();
    let dir = vfs.lookup_rel_path("ws/agent-1").unwrap().unwrap();
    let how = CreateHow3::Unchecked(SAttr3::default());
    let created = vfs.create(dir, "more.txt", how).await;
    assert_eq!(created.unwrap_err().0, NfsStat3::RoFs);
    drop(vfs);
    refusal(t.sign(&daemon, b"tree 0\n").await);

    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    t.write(&daemon, "more.txt", b"3").await;
    let ended = without_times(unmount(&daemon, false, false).await);
    assert_eq!(ended, unmounted_clean());
    daemon.wait().await.unwrap();
    let files = ["dirty.txt", "edit.txt", "more.txt"];
    assert_eq!(stored_files(&t, &files).await, files);
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_survive_a_grant_that_expires_during_the_flush_of_an_unmount() {
    let node = Node::new().await;
    let (mut t, daemon) = mounted(0xC2, &node).await;
    t.write(&daemon, "edit.txt", b"1").await;
    let paused = t.store.gate.write().await;
    t.store.clear_puts();
    let socket = daemon.control_socket().to_path_buf();
    let unmounting = tokio::spawn(async move {
        let request = SpaceIpcRequest::Unmount {
            ipc_version: IPC_VERSION_V1,
            force: false,
            offline: false,
            discard: false,
        };
        ipc_request(&socket, &request).await.unwrap()
    });
    wait_until(PATIENCE, || async { !t.store.recorded_puts().is_empty() }).await;
    let end = t.grant.1;
    t.host.set(end);
    t.server.set(end);
    drop(paused);
    let answer = unmounting.await.unwrap();
    assert!(
        matches!(answer, SpaceIpcResponse::Error { .. }),
        "{answer:?}"
    );

    daemon.daemon().evict_ended_grant_if_needed().await;
    t.grant = (end, end + 10 * 86_400);
    refusal(unmount(&daemon, false, false).await);
    assert_eq!(status(&daemon).await, (false, vec!["agent-1".into()]));
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert!(t.has_file(&daemon, "edit.txt").await);
    assert_eq!(unmount(&daemon, false, false).await, unmounted_clean());
    daemon.wait().await.unwrap();
    assert_eq!(stored_files(&t, &["edit.txt"]).await, ["edit.txt"]);
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_daemon_ends_after_an_unmount_whose_client_has_gone() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xBE, &node).await;
    t.write(&daemon, "edit.txt", b"1").await;
    let request = SpaceIpcRequest::Unmount {
        ipc_version: IPC_VERSION_V1,
        force: false,
        offline: false,
        discard: false,
    };
    let request = serde_json::to_vec(&request).unwrap();
    let paused = t.store.gate.write().await;
    t.store.clear_puts();
    let mut client = UnixStream::connect(daemon.control_socket()).await.unwrap();
    let length = u32::try_from(request.len()).unwrap();
    client.write_all(&length.to_be_bytes()).await.unwrap();
    client.write_all(&request).await.unwrap();
    wait_until(PATIENCE, || async { !t.store.recorded_puts().is_empty() }).await;
    drop(client);
    drop(paused);
    timeout(PATIENCE, daemon.wait()).await.unwrap().unwrap();
    assert_eq!(stored_files(&t, &["edit.txt"]).await, ["edit.txt"]);
    node.kleyad.stop().await;
}

/// Whoever has the answer to an unmount may start the next daemon at once, so it must not reach
/// the old one any more. That one would only say that it is stopping.
///
/// The daemon has one thread, and another task holds it up between any two steps. So a client on
/// a thread of its own sees what is there right after the answer.
#[test]
fn nobody_reaches_a_daemon_that_has_answered_an_unmount() {
    const HELD_UP: Duration = Duration::from_millis(5);
    let mut runtime = tokio::runtime::Builder::new_current_thread();
    // Look for input after each step, although there is always a task to run.
    let runtime = runtime.enable_all().event_interval(1).build().unwrap();
    runtime.block_on(async {
        let node = Node::new().await;
        let daemon = Timed::plain(0xBC).spawn(&node);
        let socket = daemon.control_socket().to_path_buf();
        let mesh = Arc::clone(daemon.daemon().mesh());
        wait_until(PATIENCE, || async { mesh.is_registered() }).await;
        let registrations = mesh.registration_count();
        let router = Arc::clone(&node.kleyad.router);
        assert_eq!(router.list_capabilities().len(), 1);
        let holding_up = tokio::spawn(std::future::poll_fn(|context| {
            std::thread::sleep(HELD_UP);
            context.waker().wake_by_ref();
            std::task::Poll::<()>::Pending
        }));
        let client = tokio::task::spawn_blocking(move || {
            let mut client = std::os::unix::net::UnixStream::connect(&socket).unwrap();
            client.set_read_timeout(Some(PATIENCE)).unwrap();
            let request = serde_json::to_vec(&PLAIN_UNMOUNT).unwrap();
            let length = u32::try_from(request.len()).unwrap();
            client.write_all(&length.to_be_bytes()).unwrap();
            client.write_all(&request).unwrap();
            client.read_exact(&mut [0; 4]).unwrap();
            assert!(!socket.exists(), "the old daemon can still be reached");
            // `kleyad` would forward the request of another host to it.
            assert_eq!(router.list_capabilities(), [], "kleyad still lists it");
        });
        client.await.unwrap();
        holding_up.abort();
        timeout(PATIENCE, daemon.wait()).await.unwrap().unwrap();
        assert_eq!(mesh.registration_count(), registrations);
        node.kleyad.stop().await;
    });
}

/// A daemon that goes on after an unmount can be reached from other hosts as before, also under
/// the route key of its next grant.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_an_unmount_that_succeeds_ends_the_registration() {
    let node = Node::new().await;
    let (mut t, daemon) = mounted(0xBF, &node).await;
    let mesh = Arc::clone(daemon.daemon().mesh());
    let is_listed = || node.kleyad.router.list_capabilities().len() == 1;
    let registered = || wait_until(PATIENCE, || async { mesh.is_registered() && is_listed() });
    registered().await;
    let before = mesh.registration_count();
    node.mounts.set_busy(true);
    io_failure(unmount(&daemon, false, false).await);
    node.mounts.set_busy(false);
    t.store.inner.set_offline(true);
    io_failure(unmount(&daemon, false, false).await);
    t.store.inner.set_offline(false);
    assert!(mesh.is_registered() && is_listed());
    assert_eq!(mesh.registration_count(), before, "nothing has changed");

    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    t.write(&daemon, "edit.txt", b"1").await;
    expire_grant(&mut t, &daemon).await;
    registered().await;
    refusal(unmount(&daemon, false, false).await);
    registered().await;
    let suspended = mesh.registration_count();
    assert!(suspended > before, "the route key goes with the grant");
    assert_eq!(attach_with(&t, &daemon, None).await, SpaceIpcResponse::Ok);
    registered().await;
    assert!(mesh.registration_count() > suspended);

    // A forced one goes on where a plain one is refused.
    node.mounts.set_busy(true);
    let answer = unmount(&daemon, true, false).await;
    assert!(matches!(answer, SpaceIpcResponse::Unmounted { .. }));
    assert!(!mesh.is_registered() && !is_listed());
    timeout(PATIENCE, daemon.wait()).await.unwrap().unwrap();
    node.kleyad.stop().await;
}

const PLAIN_UNMOUNT: SpaceIpcRequest = SpaceIpcRequest::Unmount {
    ipc_version: IPC_VERSION_V1,
    force: false,
    offline: false,
    discard: false,
};

async fn answer_on(client: &mut UnixStream) -> SpaceIpcResponse {
    let answer = timeout(PATIENCE, read_frame(client)).await;
    answer.expect("the daemon answers").unwrap()
}

/// The server waits for a free place before it accepts. The unmount has the last one, and must
/// not wait for the others to become free.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unmount_is_answered_while_every_connection_is_in_use() {
    let t = Timed::plain(0xBC);
    let node = Node::new().await;
    let daemon = t.spawn(&node);
    let socket = daemon.control_socket().to_path_buf();
    let mut idle = Vec::new();
    for _ in 1..IPC_CONNECTIONS_MAX {
        idle.push(UnixStream::connect(&socket).await.unwrap());
    }
    let mut last = UnixStream::connect(&socket).await.unwrap();
    let mut waiting = UnixStream::connect(&socket).await.unwrap();
    write_frame(&mut last, &PLAIN_UNMOUNT).await.unwrap();
    let answer = answer_on(&mut last).await;
    assert!(matches!(answer, SpaceIpcResponse::Unmounted { .. }));
    assert!(!socket.exists());
    // Whoever was not accepted is not left waiting.
    let left = timeout(PATIENCE, waiting.read_u8()).await.unwrap();
    assert!(left.is_err(), "{left:?}");
    timeout(PATIENCE, daemon.wait()).await.unwrap().unwrap();
    assert_eq!(idle.len(), IPC_CONNECTIONS_MAX - 1);
    node.kleyad.stop().await;
}

/// The second one finds the socket gone already. A signal can end the daemon at the same time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unmounts_at_once_are_all_answered_also_during_a_shutdown() {
    for (seed, is_stopped) in [(0xBC, false), (0xBE, true)] {
        let node = Node::new().await;
        let (t, daemon) = mounted(seed, &node).await;
        t.write(&daemon, "edit.txt", b"1").await;
        let socket = daemon.control_socket().to_path_buf();
        let paused = t.store.gate.write().await;
        t.store.clear_puts();
        let mut clients = Vec::new();
        for _ in 0..2 {
            let mut client = UnixStream::connect(&socket).await.unwrap();
            write_frame(&mut client, &PLAIN_UNMOUNT).await.unwrap();
            clients.push(client);
        }
        wait_until(PATIENCE, || async { !t.store.recorded_puts().is_empty() }).await;
        assert!(socket.exists(), "nothing is unmounted yet");
        if is_stopped {
            daemon.shutdown_token().cancel();
            wait_until(PATIENCE, || async { !socket.exists() }).await;
        }
        let ended = tokio::spawn(daemon.wait());
        drop(paused);
        for client in &mut clients {
            let answer = answer_on(client).await;
            assert!(matches!(answer, SpaceIpcResponse::Unmounted { .. }));
            assert!(!socket.exists());
        }
        timeout(PATIENCE, ended).await.unwrap().unwrap().unwrap();
        assert_eq!(stored_files(&t, &["edit.txt"]).await, ["edit.txt"]);
        node.kleyad.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attach_that_waited_for_the_last_unmount_mounts_nothing() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xBD, &node).await;
    let request = t.attach_request(&t.enroll(&daemon).await);
    let unmounting = node.mounts.unmounting.lock().await;
    let attach = async {
        wait_until(PATIENCE, || async { !node.mounts.take_log().is_empty() }).await;
        let socket = daemon.control_socket().to_path_buf();
        let attach = tokio::spawn(async move { ipc_request(&socket, &request).await });
        // Let it come as far as it can while the unmount goes on.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!attach.is_finished());
        drop(unmounting);
        attach.await.unwrap()
    };
    let (unmounted, attached) = tokio::join!(unmount(&daemon, false, false), attach);
    assert_eq!(unmounted, unmounted_clean());
    assert!(
        !matches!(attached, Ok(SpaceIpcResponse::Ok)),
        "{attached:?}"
    );
    timeout(PATIENCE, daemon.wait()).await.unwrap().unwrap();
    assert!(node.mounts.mounted().is_none());
    // Nor does it leave this host in the list of members.
    assert_eq!(t.store.list(s3_keys::PEERS_PREFIX).await.unwrap(), []);
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_first_attach_that_cannot_be_mounted_leaves_nothing_behind() {
    let node = Node::new().await;
    let mut t = Timed::plain(0xBF);
    t.mountpoint = Some(node.tmp.path().join("mnt"));
    let daemon = t.spawn(&node);
    node.mounts.refuse_mount(true);
    io_failure(t.attach_space(&daemon).await);
    let runs = || {
        let entries = std::fs::read_dir(node.state_dir().join("alpha")).unwrap();
        let dirs = entries.flatten().filter(|entry| entry.path().is_dir());
        dirs.count()
    };
    assert_eq!(runs(), 0);
    let request = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    assert!(matches!(
        send(&daemon, &request).await,
        SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::NotFound,
            ..
        }
    ));
    assert!(!daemon.daemon().has_live_subkeys().await);

    node.mounts.refuse_mount(false);
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(runs(), 1);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// Handle of `ws`, and whether `agent-1` is in it.
async fn look_for_workspace(node: &Node) -> (RpcClient, Vec<u8>, Option<Vec<u8>>) {
    let (mut client, root) = node.mounts.client().await;
    let workspaces = client.lookup(&root, "ws").await.1.unwrap();
    let found = client.lookup(&workspaces, "agent-1").await.1;
    (client, workspaces, found)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_workspace_is_not_served_before_it_is_loaded() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xBE, &node).await;
    t.write(&daemon, "stored.txt", b"1").await;
    daemon.shutdown().await.unwrap();

    let daemon = t.start(&node).await;
    let reads = t.store.snapshot_gate.write().await;
    let begun = || t.store.snapshot_reads.load(Ordering::SeqCst);
    let before = begun();
    let attach = t.attach_ws(&daemon, true);
    let look = async {
        wait_until(PATIENCE, || async { begun() > before }).await;
        let (mut client, workspaces, found) = look_for_workspace(&node).await;
        assert!(found.is_none(), "an edit made in here would be lost");
        let (refused, _) = client.mkdir(&workspaces, "agent-1").await;
        assert_eq!(refused, NfsStat3::RoFs as u32);
        drop(reads);
    };
    let (attached, ()) = tokio::join!(attach, look);
    assert_eq!(attached, SpaceIpcResponse::Ok);
    let (mut client, _, found) = look_for_workspace(&node).await;
    let workspace = found.unwrap();
    assert_eq!(client.lookup(&workspace, "stored.txt").await.0, 0);
    assert_eq!(client.create_unchecked(&workspace, "new.txt").await.0, 0);
    daemon.shutdown().await.unwrap();
    let files = ["stored.txt", "new.txt"];
    assert_eq!(stored_files(&t, &files).await, files);
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_that_cannot_be_loaded_takes_no_edits() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xBF, &node).await;
    t.write(&daemon, "stored.txt", b"1").await;
    daemon.shutdown().await.unwrap();
    let key = s3_keys::snapshot(&t.stored_lease().await.1.root_snapshot);
    let snapshot = t.store.get(&key).await.unwrap().unwrap().bytes;
    t.store.delete(&key).await.unwrap();

    let daemon = t.start(&node).await;
    let failed = t.attach_ws(&daemon, true).await;
    assert!(
        matches!(failed, SpaceIpcResponse::Error { .. }),
        "{failed:?}"
    );
    let (mut client, workspaces, found) = look_for_workspace(&node).await;
    assert!(found.is_none(), "no flush would store an edit made in here");
    let (refused, _) = client.mkdir(&workspaces, "agent-1").await;
    assert_eq!(refused, NfsStat3::RoFs as u32);
    // Another host can have the workspace without taking it over.
    assert_eq!(t.stored_lease().await.1.holder, None);

    let any = PutCondition::Unconditional;
    t.store.put(&key, snapshot, any).await.unwrap();
    assert_eq!(t.attach_ws(&daemon, true).await, SpaceIpcResponse::Ok);
    assert!(t.has_file(&daemon, "stored.txt").await);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

async fn release(t: &Timed, daemon: &RunningDaemon) -> SpaceIpcResponse {
    let request = SpaceIpcRequest::WsRelease {
        ipc_version: IPC_VERSION_V1,
        workspace: t.ws.clone(),
    };
    send(daemon, &request).await
}

/// Wait until a flush has read the local tree and stores what it has found.
async fn flush_has_read_the_tree(t: &Timed) {
    let stores = || t.store.recorded_puts();
    let is_snapshot = |key: &String| key.starts_with("snapshots/");
    wait_until(PATIENCE, || async { stores().iter().any(is_snapshot) }).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_release_accepts_no_edit_that_it_does_not_store() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xC4, &node).await;
    t.write(&daemon, "stored.txt", b"1").await;
    node.mounts.leave_dirty("agent-1", "late.txt", b"2");
    let (mut client, _, found) = look_for_workspace(&node).await;
    let workspace = found.unwrap();
    t.store.clear_puts();
    let writes = t.store.gate.write().await;
    let edit = async {
        flush_has_read_the_tree(&t).await;
        let (refused, _) = client.create_unchecked(&workspace, "missed.txt").await;
        assert_eq!(refused, NfsStat3::RoFs as u32);
        drop(writes);
    };
    let (released, ()) = tokio::join!(release(&t, &daemon), edit);
    assert_eq!(released, SpaceIpcResponse::Ok);
    assert_eq!(node.mounts.take_log(), ["write back"]);
    let files = ["stored.txt", "late.txt"];
    assert_eq!(stored_files(&t, &files).await, files);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_release_leaves_the_workspace_writable() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xC5, &node).await;
    let key = t.lease_key();
    let lease = t.store.get(&key).await.unwrap().unwrap().bytes;
    t.store.delete(&key).await.unwrap();
    refusal(release(&t, &daemon).await);
    t.write(&daemon, "kept.txt", b"1").await;
    let any = PutCondition::Unconditional;
    t.store.put(&key, lease, any).await.unwrap();
    assert_eq!(release(&t, &daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(stored_files(&t, &["kept.txt"]).await, ["kept.txt"]);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_edit_made_while_a_flush_finds_another_holder_is_in_quarantine() {
    let (node, other) = (Node::new().await, Node::new().await);
    let (t, daemon) = mounted(0xC6, &node).await;
    t.write(&daemon, "early.txt", b"1").await;
    let epoch = t.stored_lease().await.1.epoch;
    let winner = t.start(&other).await;
    let (mut client, _, found) = look_for_workspace(&node).await;
    let workspace = found.unwrap();

    t.store.clear_puts();
    let (waits, gate) = &t.store.lease_gate;
    waits.store(true, Ordering::SeqCst);
    let update = gate.write().await;
    let edit = async {
        flush_has_read_the_tree(&t).await;
        wait_until(PATIENCE, || async { !waits.load(Ordering::SeqCst) }).await;
        assert_eq!(t.attach_ws(&winner, true).await, SpaceIpcResponse::Ok);
        let created = client.create_unchecked(&workspace, "late.txt").await;
        assert_eq!(created.0, 0);
        drop(update);
    };
    let (flushed, ()) = tokio::join!(daemon.daemon().flush_workspace(&t.ws), edit);
    assert!(flushed.is_err());
    let vfs = daemon.daemon().vfs().await.unwrap();
    for name in ["early.txt", "late.txt"] {
        let path = format!("ws/.quarantine/{}@epoch-{epoch}/{name}", t.ws);
        assert!(vfs.lookup_rel_path(&path).unwrap().is_some(), "{path}");
        assert!(!t.has_file(&daemon, name).await);
    }
    winner.shutdown().await.unwrap();
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
    other.kleyad.stop().await;
}

/// A plain unmount can be repeated, so it must not have given anything up. With `--force`, what
/// is stored is also released.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_forced_unmount_releases_the_workspaces_that_did_not_fail() {
    for (seed, force) in [(0xC7, false), (0xC8, true)] {
        let (node, other) = (Node::new().await, Node::new().await);
        let (t, daemon) = mounted(seed, &node).await;
        let second = attach_with(&t, &daemon, Some("agent-2")).await;
        assert_eq!(second, SpaceIpcResponse::Ok);
        t.write(&daemon, "edit.txt", b"1").await;
        let winner = t.start(&other).await;
        assert_eq!(t.attach_ws(&winner, true).await, SpaceIpcResponse::Ok);

        let ended = unmount(&daemon, force, false).await;
        let lease = {
            let second = WorkspaceName::new("agent-2").unwrap();
            let key = s3_keys::workspace_lease(&t.auth.keys, &second);
            let bytes = t.store.get(&key).await.unwrap().unwrap().bytes;
            open_record::<WorkspaceLease>(&t.auth.keys, &key, LEASE_AAD, &bytes).unwrap()
        };
        assert_eq!(lease.holder.is_none(), force, "{ended:?}");
        let is_ended = matches!(ended, SpaceIpcResponse::Unmounted { .. });
        assert_eq!(is_ended, force, "{ended:?}");
        if !force {
            assert_eq!(status(&daemon).await.1, ["agent-2"]);
            daemon.shutdown().await.unwrap();
        }
        winner.shutdown().await.unwrap();
        node.kleyad.stop().await;
        other.kleyad.stop().await;
    }
}

async fn state_of(daemon: &RunningDaemon) -> WorkspaceFlushState {
    let request = SpaceIpcRequest::Status {
        ipc_version: IPC_VERSION_V1,
    };
    let answer = send(daemon, &request).await;
    let SpaceIpcResponse::Status { durability, .. } = answer else {
        panic!("expected a status, got {answer:?}");
    };
    durability.unwrap().workspaces[0].state
}

/// What programs wrote before the limit is among the edits that the pause keeps.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pause_comes_after_the_kernel_has_written_back() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0xC9, &node).await;
    let strict = SpaceIpcRequest::WsAttach {
        ipc_version: IPC_VERSION_V1,
        workspace: t.ws.clone(),
        mode: Some(LeaseMode::Strict),
        takeover: false,
    };
    assert_eq!(send(&daemon, &strict).await, SpaceIpcResponse::Ok);
    // Without its lease, the last check fails at once.
    let lease = t.stored_lease().await.0;
    t.store.delete(&t.lease_key()).await.unwrap();
    node.mounts.leave_dirty("agent-1", "late.txt", b"1");
    t.host.advance(LEASE_STRICT_GRACE_SECONDS);
    assert_eq!(daemon.daemon().heartbeat().await, 1);
    assert_eq!(node.mounts.take_log(), ["write back"]);
    assert_eq!(state_of(&daemon).await, WorkspaceFlushState::Paused);
    assert!(t.has_file(&daemon, "late.txt").await);
    let (mut client, _, found) = look_for_workspace(&node).await;
    let created = client.create_unchecked(&found.unwrap(), "no.txt").await;
    assert_eq!(created.0, NfsStat3::RoFs as u32);

    // The next checks have nothing to write back.
    t.host.advance(LEASE_HEARTBEAT_SECONDS);
    assert_eq!(daemon.daemon().heartbeat().await, 1);
    assert_eq!(node.mounts.take_log(), Vec::<&str>::new());

    // An unmount stores the edits of a paused workspace, once the store lets it.
    let reason = refusal(unmount(&daemon, false, false).await);
    assert!(reason.contains("no longer mounted"), "{reason}");
    assert_eq!(state_of(&daemon).await, WorkspaceFlushState::Paused);
    let any = PutCondition::Unconditional;
    t.store.put(&t.lease_key(), lease, any).await.unwrap();
    assert_eq!(unmount(&daemon, false, false).await, unmounted_clean());
    daemon.wait().await.unwrap();
    assert_eq!(stored_files(&t, &["late.txt"]).await, ["late.txt"]);
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_heartbeat_that_finds_a_takeover_saves_what_the_kernel_holds() {
    let (node, other) = (Node::new().await, Node::new().await);
    let (t, daemon) = mounted(0xCA, &node).await;
    let epoch = t.stored_lease().await.1.epoch;
    let winner = t.start(&other).await;
    assert_eq!(t.attach_ws(&winner, true).await, SpaceIpcResponse::Ok);
    // The daemon does not know of any edit when it finds the other lease.
    node.mounts.leave_dirty("agent-1", "late.txt", b"1");
    t.host.advance(LEASE_HEARTBEAT_SECONDS);
    assert_eq!(daemon.daemon().heartbeat().await, 1);
    assert_eq!(node.mounts.take_log(), ["write back"]);
    assert_eq!(state_of(&daemon).await, WorkspaceFlushState::Fenced);
    let vfs = daemon.daemon().vfs().await.unwrap();
    let kept = format!("ws/.quarantine/agent-1@epoch-{epoch}/late.txt");
    assert!(vfs.lookup_rel_path(&kept).unwrap().is_some());
    assert!(!t.has_file(&daemon, "late.txt").await);
    drop(vfs);
    winner.shutdown().await.unwrap();
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
    other.kleyad.stop().await;
}

/// A program that goes on writing to a paused workspace makes each write-back of the mount report
/// what was refused. The other workspaces are not to wait for that program.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pages_that_were_refused_do_not_keep_a_workspace_from_its_fence() {
    let (node, other) = (Node::new().await, Node::new().await);
    let (t, daemon) = mounted(0xCB, &node).await;
    t.write(&daemon, "edited.txt", b"1").await;
    node.mounts.refuse_pages(true);
    // Who asks for a release or an unmount is told that something was not stored.
    let reason = io_failure(release(&t, &daemon).await);
    assert!(reason.contains("refused some"), "{reason}");
    let reason = io_failure(unmount(&daemon, false, false).await);
    assert!(reason.contains("refused some"), "{reason}");
    assert_eq!(state_of(&daemon).await, WorkspaceFlushState::Pending);

    let epoch = t.stored_lease().await.1.epoch;
    let winner = t.start(&other).await;
    assert_eq!(t.attach_ws(&winner, true).await, SpaceIpcResponse::Ok);
    node.mounts.leave_dirty("agent-1", "late.txt", b"2");
    t.host.advance(LEASE_HEARTBEAT_SECONDS);
    assert_eq!(daemon.daemon().heartbeat().await, 1);
    assert_eq!(state_of(&daemon).await, WorkspaceFlushState::Fenced);
    let vfs = daemon.daemon().vfs().await.unwrap();
    let kept = format!("ws/.quarantine/agent-1@epoch-{epoch}/late.txt");
    assert!(vfs.lookup_rel_path(&kept).unwrap().is_some());
    drop(vfs);
    winner.shutdown().await.unwrap();
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
    other.kleyad.stop().await;
}
