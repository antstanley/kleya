//! A local store at a place that the user has chosen, as the daemon handles it on its own.

use super::*;
use kleya_ipc::store_place::{StoreLocation, StorePlace, STORE_LOCATION_FILE};
use space_core::model::StorePlaceState;
use std::{fs, path::PathBuf};

/// A directory on the disk that has the tests, because `/tmp` can be a `tmpfs`.
pub(super) fn disk() -> (tempfile::TempDir, PathBuf) {
    let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let path = fs::canonicalize(tmp.path()).unwrap();
    (tmp, path)
}

pub(super) fn use_dir(dir: Option<&Path>) -> SpaceIpcRequest {
    SpaceIpcRequest::UseStoreDir {
        ipc_version: IPC_VERSION_V1,
        dir: dir.map(|dir| dir.display().to_string()),
    }
}

/// Have `daemon` use `dir`, in which there is nothing yet.
pub(super) async fn choose(daemon: &RunningDaemon, dir: &Path) {
    let answer = send(daemon, &use_dir(Some(dir))).await;
    let SpaceIpcResponse::StorePlace {
        state: StorePlaceState::Ready,
        store_dir,
        volume: Some(_),
        ..
    } = answer
    else {
        panic!("{answer:?}");
    };
    assert_eq!(Path::new(&store_dir), dir.join("alpha"));
}

/// The reason for which the daemon has refused a request as invalid.
pub(super) fn invalid(answer: SpaceIpcResponse) -> String {
    match answer {
        SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Invalid,
            reason,
        } => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

pub(super) fn has_store(dir: &Path) -> bool {
    dir.join("alpha/store/store.json").exists()
}

/// `Timed` without a mount, and a daemon that has chosen `dir`.
pub(super) async fn chosen(seed: u8, node: &Node, dir: &Path) -> (Timed, RunningDaemon) {
    let t = Timed::plain(seed);
    let daemon = t.spawn(node);
    choose(&daemon, dir).await;
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    (t, daemon)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_without_kleya_goes_by_the_record() {
    let (node, (_disk, dir)) = (Node::new().await, disk());
    let (t, daemon) = chosen(0x71, &node, &dir).await;
    t.write(&daemon, "edit.txt", b"1").await;
    let place = dir.join("alpha").display().to_string();
    let SpaceIpcResponse::Status { store_dir, .. } = send(&daemon, &STATUS).await else {
        panic!("no status");
    };
    assert_eq!(store_dir.as_deref(), Some(place.as_str()));
    assert!(kept(send(&daemon, &unmount(OFFLINE)).await).is_some());
    let left = daemon.wait().await.unwrap().unwrap();
    assert_eq!(left, dir.join("alpha/store"));
    assert!(has_store(&dir) && !node.store_dir().exists());

    // A grant alone, as it comes from the controller of a Node.
    let daemon = t.spawn(&node);
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
    // The marker stays when a clean unmount deletes the store.
    let left = kept(send(&daemon, &unmount(PLAIN)).await);
    assert_eq!(left, None);
    assert_eq!(daemon.wait().await.unwrap(), None);
    assert!(!has_store(&dir) && dir.join("alpha/place.json").exists());
    let daemon = t.start(&node).await;
    assert!(has_store(&dir) && !node.store_dir().exists());
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missing_place_lets_the_daemon_start_and_end() {
    let (node, (_disk, dir)) = (Node::new().await, disk());
    let (t, daemon) = chosen(0x72, &node, &dir).await;
    t.write(&daemon, "edit.txt", b"1").await;
    assert!(kept(send(&daemon, &unmount(OFFLINE)).await).is_some());
    daemon.wait().await.unwrap();
    let marker = dir.join("alpha/place.json");
    let away = dir.join("alpha/away.json");
    fs::rename(&marker, &away).unwrap();
    for how in [FORCE, OFFLINE] {
        let daemon = t.spawn(&node);
        let attach = t.attach_request(&t.enroll(&daemon).await);
        for request in [&STATUS, &attach, &unmount(PLAIN), &use_dir(Some(&dir))] {
            let refused = invalid(send(&daemon, request).await);
            assert!(refused.contains("which is not there"), "{refused}");
        }
        assert!(!node.store_dir().exists());
        let answer = send(&daemon, &unmount(how)).await;
        let SpaceIpcResponse::Unmounted { store_retained, .. } = answer else {
            panic!("{answer:?}");
        };
        assert!(store_retained, "it may still have one");
        assert!(daemon.wait().await.unwrap().is_some());
    }
    // It is looked at again with each request.
    let daemon = t.spawn(&node);
    invalid(send(&daemon, &STATUS).await);
    fs::rename(&away, &marker).unwrap();
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// The volume goes while the store is open, and something else is at its mountpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_place_that_vanishes_keeps_its_store() {
    let (node, (_disk, dir)) = (Node::new().await, disk());
    let volume = dir.join("volume");
    fs::create_dir(&volume).unwrap();
    let (t, daemon) = chosen(0x73, &node, &volume).await;
    t.write(&daemon, "edit.txt", b"1").await;
    // What is not synced yet goes with the volume.
    let store = daemon.daemon().local_store().await.unwrap();
    store.sync().unwrap();
    drop(store);
    fs::rename(&volume, dir.join("away")).unwrap();
    fs::create_dir(&volume).unwrap();
    let answer = send(&daemon, &unmount(FORCE)).await;
    assert!(kept(answer).is_some());
    assert!(daemon.wait().await.unwrap().is_some());
    assert!(has_store(&dir.join("away")));
    assert_eq!(fs::read_dir(&volume).unwrap().count(), 0);

    fs::remove_dir(&volume).unwrap();
    fs::rename(dir.join("away"), &volume).unwrap();
    let daemon = t.spawn(&node);
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mount_cannot_hide_the_store() {
    let (node, (_disk, dir)) = (Node::new().await, disk());
    let mut t = Timed::plain(0x74);
    let daemon = t.spawn(&node);
    choose(&daemon, &dir).await;
    let place = dir.join("alpha");
    for (mountpoint, fits) in [
        (dir.clone(), false),
        (place.clone(), false),
        (place.join("mnt"), false),
        (dir.join("alpha-mnt"), true),
    ] {
        t.mountpoint = Some(mountpoint.clone());
        let answer = t.attach_space(&daemon).await;
        if fits {
            assert_eq!(answer, SpaceIpcResponse::Ok);
        } else {
            let refused = invalid(answer);
            assert!(refused.contains("cannot be the mountpoint"), "{refused}");
            assert!(!has_store(&dir), "{}", mountpoint.display());
        }
    }
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// `current` is a chosen place, and the default one still has the old store.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_deletes_what_an_interrupted_move_has_left() {
    let (node, (_disk, dir)) = (Node::new().await, disk());
    let (t, daemon) = chosen(0x75, &node, &dir).await;
    t.write(&daemon, "edit.txt", b"1").await;
    assert!(kept(send(&daemon, &unmount(OFFLINE)).await).is_some());
    daemon.wait().await.unwrap();
    let copied = Command::new("cp")
        .arg("-Rp")
        .args([dir.join("alpha/store"), node.store_dir()])
        .status();
    assert!(copied.unwrap().success());
    let mut location = StoreLocation::read(&node.state_dir(), "alpha")
        .unwrap()
        .unwrap();
    location.leftover = Some(StorePlace::DEFAULT);
    let raw = serde_json::to_vec(&location).unwrap();
    fs::write(node.place().join(STORE_LOCATION_FILE), raw).unwrap();

    let daemon = t.spawn(&node);
    assert!(matches!(
        send(&daemon, &STATUS).await,
        SpaceIpcResponse::Status { .. }
    ));
    let begun = Instant::now();
    while node.store_dir().exists() {
        assert!(begun.elapsed() < PATIENCE, "the old store stays");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    choose(&daemon, &dir).await;
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
    let now = StoreLocation::read(&node.state_dir(), "alpha").unwrap();
    assert_eq!(now.unwrap().leftover, None);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// Two commands with different settings mount a Space without a store at the same moment.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_commands_with_two_settings_make_one_store() {
    let (node, (_disk, dir)) = (Node::new().await, disk());
    let dirs = [dir.join("a"), dir.join("b")];
    for dir in &dirs {
        fs::create_dir(dir).unwrap();
    }
    let t = Timed::plain(0x76);
    let daemon = t.spawn(&node);
    let mount = |dir: PathBuf| {
        let (t, daemon) = (&t, &daemon);
        async move {
            let _ = send(daemon, &use_dir(Some(&dir))).await;
            t.attach_space(daemon).await
        }
    };
    let [a, b] = dirs.clone();
    let answers = tokio::join!(mount(a), mount(b));
    assert_eq!(answers, (SpaceIpcResponse::Ok, SpaceIpcResponse::Ok));
    let stores = dirs.iter().filter(|dir| has_store(dir)).count();
    assert_eq!(stores, 1);
    assert!(!node.store_dir().exists());
    // Whoever compares later learns of the difference, and changes nothing.
    let mut agree = 0;
    for dir in &dirs {
        let answer = send(&daemon, &use_dir(Some(dir))).await;
        let SpaceIpcResponse::StorePlace { state, .. } = answer else {
            panic!("{answer:?}");
        };
        agree += usize::from(state == StorePlaceState::Ready);
        assert_eq!(state == StorePlaceState::Ready, has_store(dir));
    }
    assert_eq!(agree, 1);
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}
