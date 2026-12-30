//! Directories outside the mount: when they are made, and that nothing of them is left.

use super::{unmounted_clean, wait_until, Node, Timed};
use space_core::{
    limits::IPC_VERSION_V1,
    model::{
        HostFilesConfig, HostFilesPlace, HostFilesStatus, HostFilesTool, SpaceIpcErrorCode,
        SpaceIpcRequest, SpaceIpcResponse, WorkspaceName,
    },
};
use space_daemon::{ipc::ipc_request, run::RunningDaemon};
use std::{
    fs,
    os::unix::fs::{symlink, MetadataExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    time::Duration,
};

const PATIENCE: Duration = Duration::from_secs(20);

async fn send(daemon: &RunningDaemon, request: SpaceIpcRequest) -> SpaceIpcResponse {
    ipc_request(daemon.control_socket(), &request)
        .await
        .unwrap()
}

async fn asked(daemon: &RunningDaemon, workspace: &str) -> Option<HostFilesPlace> {
    let answer = send(
        daemon,
        SpaceIpcRequest::ExecEnv {
            ipc_version: IPC_VERSION_V1,
            workspace: WorkspaceName::new(workspace).unwrap(),
            sign_program: "/opt/kleya/kleya".into(),
            host_files: true,
        },
    );
    let SpaceIpcResponse::ExecEnv { host_files, .. } = answer.await else {
        panic!("no environment");
    };
    host_files
}

/// The directory of `agent-1`, with some files in it as tools leave them.
async fn filled(daemon: &RunningDaemon) -> PathBuf {
    let place = asked(daemon, "agent-1").await.unwrap();
    assert_eq!(place.error, None);
    let path = PathBuf::from(place.path.unwrap());
    let store = path.join("pnpm/v11/links");
    fs::create_dir_all(&store).unwrap();
    fs::write(store.join("package"), vec![1; 50_000]).unwrap();
    fs::set_permissions(&store, fs::Permissions::from_mode(0o500)).unwrap();
    path
}

async fn unmount(daemon: &RunningDaemon, how: &str) -> SpaceIpcResponse {
    let request = SpaceIpcRequest::Unmount {
        ipc_version: IPC_VERSION_V1,
        force: how == "force",
        offline: matches!(how, "offline" | "discard"),
        discard: how == "discard",
    };
    send(daemon, request).await
}

async fn status(daemon: &RunningDaemon) -> Vec<HostFilesStatus> {
    let ipc_version = IPC_VERSION_V1;
    match send(daemon, SpaceIpcRequest::Status { ipc_version }).await {
        SpaceIpcResponse::Status { host_files, .. } => host_files,
        other => panic!("expected a status, got {other:?}"),
    }
}

/// A Space that is mounted on `node`, with `agent-1` attached.
async fn mounted(seed: u8, node: &Node) -> (Timed, RunningDaemon) {
    let mut t = Timed::plain(seed);
    t.mountpoint = Some(node.tmp.path().join("mnt"));
    let daemon = t.start(node).await;
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    (t, daemon)
}

async fn wait_gone(path: &Path) {
    // Renamed first, and removed after that.
    let space = path.parent().unwrap().to_path_buf();
    wait_until(PATIENCE, || {
        let names = fs::read_dir(&space).map_or(0, Iterator::count);
        async move { names == 0 }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_directory_is_made_only_for_a_workspace_that_is_mounted_and_held() {
    let node = Node::new().await;
    let mut t = Timed::plain(0x41);
    t.auth.config.host_files = Some(HostFilesConfig {
        disabled: [HostFilesTool::Uv].into(),
    });
    let daemon = t.start(&node).await;
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    assert_eq!(asked(&daemon, "agent-1").await, None, "not mounted");
    t.mountpoint = Some(node.tmp.path().join("mnt"));
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    let answer = send(
        &daemon,
        SpaceIpcRequest::ExecEnv {
            ipc_version: IPC_VERSION_V1,
            workspace: t.ws.clone(),
            sign_program: "/opt/kleya/kleya".into(),
            host_files: false,
        },
    );
    let answer = answer.await;
    assert!(matches!(
        answer,
        SpaceIpcResponse::ExecEnv {
            host_files: None,
            ..
        }
    ));
    assert!(!node.tmp.path().join("cache").exists());

    let place = asked(&daemon, "agent-1").await.unwrap();
    assert!(place.created && place.error.is_none());
    assert_eq!(
        place.tools,
        [HostFilesTool::Pnpm, HostFilesTool::Cargo].into()
    );
    let path = PathBuf::from(place.path.unwrap());
    let space = t.auth.config.space_id.to_hex();
    let end = format!("cache/kleya/workspaces/{space}/agent-1");
    assert!(path.ends_with(end), "{}", path.display());
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, 0o700);
    assert!(!asked(&daemon, "agent-1").await.unwrap().created);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_directory_that_cannot_be_used_does_not_keep_a_program_from_starting() {
    let node = Node::new().await;
    let (_, daemon) = mounted(0x42, &node).await;
    let outside = tempfile::tempdir().unwrap();
    symlink(outside.path(), node.tmp.path().join("cache")).unwrap();
    symlink("/tmp", outside.path().join("kleya")).unwrap();
    let place = asked(&daemon, "agent-1").await.unwrap();
    let why = place.error.unwrap();
    assert!(why.contains("kleya' is a link or a file"), "{why}");
    assert!(place.path.is_none() && place.tools.is_empty());
    daemon.shutdown().await.unwrap();
    assert!(outside.path().join("kleya").is_symlink());
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_way_to_end_a_mount_deletes_the_host_files() {
    for (seed, how) in (0x43..).zip(["plain", "force", "offline", "discard", "stop"]) {
        let node = Node::new().await;
        let (_, daemon) = mounted(seed, &node).await;
        let path = filled(&daemon).await;
        if how != "stop" {
            let answer = unmount(&daemon, how).await;
            let SpaceIpcResponse::Unmounted {
                host_files_left, ..
            } = answer
            else {
                panic!("{how}: {answer:?}");
            };
            assert_eq!(host_files_left, None);
            assert!(!path.exists(), "{how}");
            // A program goes on, and writes to its old path.
            fs::create_dir_all(&path).unwrap();
            fs::write(path.join("late"), "x").unwrap();
        }
        daemon.shutdown().await.unwrap();
        assert!(!path.parent().unwrap().exists(), "{how}");
        assert!(node.tmp.path().join("cache/kleya/workspaces").exists());
        node.kleyad.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unmount_that_fails_and_a_new_grant_keep_the_host_files() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0x49, &node).await;
    let path = filled(&daemon).await;
    node.mounts.set_busy(true);
    let refused = unmount(&daemon, "plain").await;
    assert!(matches!(refused, SpaceIpcResponse::Error { .. }));
    assert!(path.join("pnpm").exists());
    node.mounts.set_busy(false);
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    let place = asked(&daemon, "agent-1").await.unwrap();
    assert!(!place.created && path.join("pnpm").exists());
    let ended = super::without_times(unmount(&daemon, "plain").await);
    assert_eq!(ended, unmounted_clean());
    assert!(!path.exists());
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_end_of_a_grant_deletes_the_host_files() {
    let node = Node::new().await;
    let (mut t, daemon) = mounted(0x4A, &node).await;
    let path = filled(&daemon).await;
    let end = t.grant.1;
    t.host.set(end);
    t.server.set(end);
    daemon.daemon().evict_ended_grant_if_needed().await;
    wait_gone(&path).await;
    // What a program writes afterwards goes before the next attach is used.
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join("late"), "x").unwrap();
    t.grant = (end, end + 86_400);
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    let place = asked(&daemon, "agent-1").await.unwrap();
    assert!(place.created && !path.join("late").exists());
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// The server refuses everything by then, so programs cannot use the files either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_end_of_a_grant_deletes_the_host_files_also_if_the_mount_stays() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0x51, &node).await;
    let path = filled(&daemon).await;
    node.mounts.set_busy(true);
    node.mounts.refuse_force(true);
    t.host.set(t.grant.1);
    t.server.set(t.grant.1);
    daemon.daemon().evict_ended_grant_if_needed().await;
    wait_gone(&path).await;
    node.mounts.refuse_force(false);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_release_deletes_the_files_of_that_workspace_only() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0x4B, &node).await;
    let path = filled(&daemon).await;
    let other = WorkspaceName::new("agent-2").unwrap();
    let attach = SpaceIpcRequest::WsAttach {
        ipc_version: IPC_VERSION_V1,
        workspace: other,
        mode: None,
        takeover: false,
    };
    assert_eq!(send(&daemon, attach).await, SpaceIpcResponse::Ok);
    let kept = PathBuf::from(asked(&daemon, "agent-2").await.unwrap().path.unwrap());
    fs::write(kept.join("kept"), "x").unwrap();
    let release = SpaceIpcRequest::WsRelease {
        ipc_version: IPC_VERSION_V1,
        workspace: t.ws.clone(),
    };
    assert_eq!(send(&daemon, release).await, SpaceIpcResponse::Ok);
    assert_eq!(asked(&daemon, "agent-1").await, None);
    wait_until(PATIENCE, || {
        let names = fs::read_dir(path.parent().unwrap()).unwrap().count();
        async move { names == 1 }
    })
    .await;
    assert!(kept.join("kept").exists());
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    let again = asked(&daemon, "agent-1").await.unwrap();
    assert!(again.created && !path.join("pnpm").exists());
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_takeover_deletes_the_files_of_the_host_that_loses_the_workspace() {
    for (seed, has_edits) in [(0x4C, false), (0x4D, true)] {
        let (node, winner) = (Node::new().await, Node::new().await);
        let (t, daemon) = mounted(seed, &node).await;
        let path = filled(&daemon).await;
        let other = t.start(&winner).await;
        if has_edits {
            t.write(&daemon, "edit", b"x").await;
        }
        assert_eq!(t.attach_ws(&other, true).await, SpaceIpcResponse::Ok);
        let _ = daemon.daemon().flush_workspace(&t.ws).await;
        daemon.daemon().heartbeat().await;
        wait_gone(&path).await;
        assert_eq!(asked(&daemon, "agent-1").await, None);
        for daemon in [daemon, other] {
            daemon.shutdown().await.unwrap();
        }
        node.kleyad.stop().await;
        winner.kleyad.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_next_daemon_deletes_what_a_crash_has_left_also_without_a_grant() {
    let node = Node::new().await;
    let (t, daemon) = mounted(0x4E, &node).await;
    let path = filled(&daemon).await;
    // Keeps the store, and with it the name of the Space.
    t.write(&daemon, "edit", b"x").await;
    unmount(&daemon, "offline").await;
    daemon.shutdown().await.unwrap();
    fs::create_dir_all(path.join("pnpm")).unwrap();
    let another = path.parent().unwrap().with_file_name("ab".repeat(32));
    fs::create_dir_all(another.join("agent-1")).unwrap();
    let daemon = t.spawn(&node);
    wait_gone(&path).await;
    assert!(another.join("agent-1").exists(), "of another Space");
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sizes_are_shown_and_a_request_deletes_the_files_of_a_mounted_space() {
    let node = Node::new().await;
    let (_, daemon) = mounted(0x4F, &node).await;
    assert_eq!(status(&daemon).await, vec![]);
    let path = filled(&daemon).await;
    let shown = status(&daemon).await;
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].path, path.display().to_string());
    assert!(shown[0].complete && shown[0].bytes[&HostFilesTool::Pnpm] >= 50_000);
    let ipc_version = IPC_VERSION_V1;
    let clean = || send(&daemon, SpaceIpcRequest::CleanHostFiles { ipc_version });
    assert_eq!(clean().await, SpaceIpcResponse::Ok);
    assert!(!path.parent().unwrap().exists());
    assert_eq!(status(&daemon).await, vec![]);
    assert_eq!(clean().await, SpaceIpcResponse::Ok, "nothing is left");
    // A link in the place of the directory is refused, and is an error.
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("kept"), "x").unwrap();
    symlink(outside.path(), path.parent().unwrap()).unwrap();
    let refused = clean().await;
    let SpaceIpcResponse::Error { code, reason } = refused else {
        panic!("not refused: {refused:?}");
    };
    assert_eq!(code, SpaceIpcErrorCode::Io);
    assert!(reason.contains("host files are left in '"), "{reason}");
    let ended = unmount(&daemon, "plain").await;
    let SpaceIpcResponse::Unmounted {
        host_files_left, ..
    } = ended
    else {
        panic!("not unmounted: {ended:?}");
    };
    let left = path.parent().unwrap().display().to_string();
    // On macOS `/tmp` is a link to `/private/tmp`, and only one of the two is resolved.
    let shown = host_files_left.unwrap();
    assert!(left.ends_with(&shown), "{shown} is not {left}");
    daemon.shutdown().await.unwrap();
    assert!(outside.path().join("kept").exists());
    node.kleyad.stop().await;
}

const EXCLUDE: &str = "repo/.git/info/exclude";

async fn exclude(daemon: &RunningDaemon) -> String {
    let vfs = daemon.daemon().vfs().await.unwrap();
    let ino = vfs.lookup_rel_path(EXCLUDE).unwrap().unwrap();
    String::from_utf8(vfs.read(ino, 0, 4_096).await.unwrap().data).unwrap()
}

/// Replace the file as a program does.
async fn set_exclude(daemon: &RunningDaemon, content: &str) {
    use space_nfs::proto::{CreateHow3, SAttr3};
    let vfs = daemon.daemon().vfs().await.unwrap();
    let dir = vfs.lookup_rel_path("repo/.git/info").unwrap().unwrap();
    let how = CreateHow3::Unchecked(SAttr3 {
        size: Some(0),
        ..SAttr3::default()
    });
    let file = vfs.create(dir, "exclude", how).await.unwrap();
    vfs.write(file.ino, 0, content.as_bytes()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_is_told_to_ignore_an_environment_that_is_a_link() {
    let earlier = "# Extended attributes of macOS\n._*\n";
    let own = format!("{earlier}/mine\n");
    let node = Node::new().await;
    let (t, daemon) = mounted(0x50, &node).await;
    let new = exclude(&daemon).await;
    assert!(new.starts_with(earlier) && new.ends_with("\n.venv\n"));
    t.write(&daemon, "edit", b"x").await;
    let mut running = daemon;
    for (written, expected) in [(earlier, &new), (&own, &own)] {
        set_exclude(&running, written).await;
        unmount(&running, "offline").await;
        running.shutdown().await.unwrap();
        running = t.start(&node).await;
        assert_eq!(&exclude(&running).await, expected);
    }
    running.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// Those of an earlier version have no link, and one of the user may have a file there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_links_the_ignored_names_into_worktrees_that_lack_them() {
    use space_nfs::proto::{CreateHow3, FType3, NfsStat3, SAttr3};
    let node = Node::new().await;
    let (t, daemon) = mounted(0x51, &node).await;
    t.write(&daemon, "edit", b"x").await;
    let vfs = daemon.daemon().vfs().await.unwrap();
    let find = |path: &str| vfs.lookup_rel_path(path).unwrap();
    let worktrees = find("repo/.git/worktrees").unwrap();
    let worktree = vfs
        .mkdir(worktrees, t.ws.as_str(), SAttr3::default())
        .unwrap()
        .ino;
    let path = format!("repo/.git/worktrees/{}/info", t.ws);
    let info = find(&path).unwrap();
    vfs.remove(info, "exclude").await.unwrap();
    let full = vfs.rmdir(worktrees, t.ws.as_str()).unwrap_err().0;
    assert_eq!(full, NfsStat3::NotEmpty);
    vfs.rmdir(worktree, "info").unwrap();
    drop(vfs);

    let mut running = daemon;
    let link = format!("{path}/exclude");
    for expected in [FType3::Lnk, FType3::Reg] {
        unmount(&running, "offline").await;
        running.shutdown().await.unwrap();
        running = t.start(&node).await;
        let vfs = running.daemon().vfs().await.unwrap();
        let at = vfs.lookup_rel_path(&link).unwrap().unwrap();
        assert_eq!(vfs.getattr(at).unwrap().ftype, expected);
        if expected == FType3::Lnk {
            assert_eq!(vfs.readlink(at).unwrap().0, "../../../info/exclude");
            let info = vfs.lookup_rel_path(&path).unwrap().unwrap();
            assert_eq!(t.attach_ws(&running, false).await, SpaceIpcResponse::Ok);
            vfs.remove(info, "exclude").await.unwrap();
            let how = CreateHow3::Unchecked(SAttr3::default());
            vfs.create(info, "exclude", how).await.unwrap();
        }
    }
    running.shutdown().await.unwrap();
    node.kleyad.stop().await;
}
