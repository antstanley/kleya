//! `move-store` as a daemon answers it that also gets other requests.

use super::{
    places::{choose, chosen, disk, has_store, invalid, use_dir},
    *,
};
use space_core::model::StoreMoveState;
use space_nfs::crash::HELD_COPY_FILE;
use std::{fs, path::PathBuf};

pub(super) fn move_to(dir: Option<&Path>, cancel: bool) -> SpaceIpcRequest {
    SpaceIpcRequest::MoveStore {
        ipc_version: IPC_VERSION_V1,
        dir: dir.map(|dir| dir.display().to_string()),
        cancel,
    }
}

fn state_of(answer: &SpaceIpcResponse) -> StoreMoveState {
    match answer {
        SpaceIpcResponse::StoreMove { state, .. } => *state,
        other => panic!("{other:?}"),
    }
}

/// Repeat the request until the move has ended.
pub(super) async fn follow(daemon: &RunningDaemon, dir: Option<&Path>) -> SpaceIpcResponse {
    let begun = Instant::now();
    loop {
        let answer = send(daemon, &move_to(dir, false)).await;
        match &answer {
            SpaceIpcResponse::StoreMove {
                state: StoreMoveState::Done | StoreMoveState::Cancelled,
                ..
            } => return answer,
            SpaceIpcResponse::StoreMove { .. } => {}
            other => panic!("{other:?}"),
        }
        assert!(begun.elapsed() < Duration::from_secs(120), "{answer:?}");
    }
}

/// Repeat the request to cancel until the move has ended.
async fn follow_cancelled(daemon: &RunningDaemon, dir: &Path) -> SpaceIpcResponse {
    let begun = Instant::now();
    loop {
        let answer = send(daemon, &move_to(Some(dir), true)).await;
        if state_of(&answer) == StoreMoveState::Cancelled {
            return answer;
        }
        assert!(begun.elapsed() < PATIENCE, "{answer:?}");
    }
}

fn is_busy(answer: &SpaceIpcResponse) -> bool {
    matches!(answer, SpaceIpcResponse::Error { code: SpaceIpcErrorCode::Io, reason }
        if reason.contains("being moved"))
}

/// Holds up every copy of the store of a Node until it is dropped, however fast the disk is.
pub(super) struct HeldCopy(PathBuf);

impl HeldCopy {
    pub(super) fn new(node: &Node) -> Self {
        let file = node.place().join(HELD_COPY_FILE);
        fs::write(&file, b"").unwrap();
        Self(file)
    }
}

impl Drop for HeldCopy {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Ask the daemon at `socket` for a move that a [`HeldCopy`] holds up, and return once it copies.
/// Fails at once with the answer if the move ends or is refused before that.
pub(super) async fn copying(socket: &Path, dir: &Path) {
    let asked = Instant::now();
    loop {
        let answer = ipc_request(socket, &move_to(Some(dir), false)).await;
        match &answer {
            Ok(SpaceIpcResponse::StoreMove { state, .. }) => match state {
                StoreMoveState::Copying => return,
                StoreMoveState::Checking => {}
                _ => panic!("the move was not held up: {answer:?}"),
            },
            _ => panic!("no move has begun: {answer:?}"),
        }
        assert!(asked.elapsed() < PATIENCE, "no copy has begun: {answer:?}");
    }
}

/// A daemon without a grant, whose store at the default place has `edit.txt`.
pub(super) async fn with_store(seed: u8, node: &Node) -> (Timed, RunningDaemon) {
    let t = Timed::plain(seed);
    let daemon = t.start(node).await;
    assert_eq!(t.attach_ws(&daemon, false).await, SpaceIpcResponse::Ok);
    t.write(&daemon, "edit.txt", b"1").await;
    assert!(kept(send(&daemon, &unmount(OFFLINE)).await).is_some());
    daemon.wait().await.unwrap();
    let daemon = t.spawn(node);
    (t, daemon)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_moved_store_goes_on_at_its_new_place() {
    let (node, (_disk, dir)) = (Node::new().await, disk());
    let (t, daemon) = chosen(0x81, &node, &dir).await;
    t.write(&daemon, "edit.txt", b"1").await;
    // It is open.
    let refused = invalid(send(&daemon, &move_to(None, false)).await);
    // Only another machine attaches a Space without a mount.
    for command in [
        "\n  kleya space unmount alpha --offline",
        "\n  kleya space store move alpha",
        "`kleya space attach alpha --no-mount`",
    ] {
        assert!(refused.contains(command), "{refused}");
    }
    assert!(has_store(&dir) && !node.store_dir().exists());
    // It is where the request wants it, so there is nothing to do.
    let same = send(&daemon, &move_to(Some(&dir), false)).await;
    assert_eq!(state_of(&same), StoreMoveState::Done);
    assert!(kept(send(&daemon, &unmount(OFFLINE)).await).is_some());
    daemon.wait().await.unwrap();

    let daemon = t.spawn(&node);
    let end = follow(&daemon, None).await;
    assert_eq!(state_of(&end), StoreMoveState::Done);
    assert!(!dir.join("alpha").exists() && node.store_dir().exists());
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nothing_opens_the_store_during_a_move() {
    let (node, (_disk, dir)) = (Node::new().await, disk());
    let (t, daemon) = with_store(0x82, &node).await;
    let attach = t.attach_request(&t.enroll(&daemon).await);
    let other = dir.join("other");
    let requests = [
        attach,
        use_dir(None),
        use_dir(Some(&dir)),
        unmount(OFFLINE),
        unmount(DISCARD),
        move_to(Some(&other), false),
        move_to(None, true),
    ];
    let held = HeldCopy::new(&node);
    let refused = async {
        copying(daemon.control_socket(), &dir).await;
        for request in &requests {
            let answer = send(&daemon, request).await;
            assert!(is_busy(&answer), "{request:?}: {answer:?}");
        }
        drop(held);
    };
    // Two commands with one target follow the same move.
    let same = Some(dir.as_path());
    let ends = tokio::join!(follow(&daemon, same), follow(&daemon, same), refused);
    assert_eq!(state_of(&ends.0), StoreMoveState::Done);
    assert_eq!(state_of(&ends.1), StoreMoveState::Done);
    assert!(has_store(&dir) && !node.store_dir().exists());
    // Whatever was refused works at once.
    choose(&daemon, &dir).await;
    assert_eq!(t.attach_space(&daemon).await, SpaceIpcResponse::Ok);
    assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// Attach once what is left of a copy is deleted. Until then the answer is to repeat the request.
async fn attach_after_a_move(t: &Timed, daemon: &RunningDaemon) {
    let asked = Instant::now();
    loop {
        match t.attach_space(daemon).await {
            SpaceIpcResponse::Ok => return,
            SpaceIpcResponse::Error { code, .. } => assert_eq!(code, SpaceIpcErrorCode::Io),
            other => panic!("{other:?}"),
        }
        assert!(asked.elapsed() < PATIENCE, "the copy is not deleted");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_move_leaves_the_old_store() {
    let (node, (_disk, dir)) = (Node::new().await, disk());
    let (t, daemon) = with_store(0x83, &node).await;
    let held = HeldCopy::new(&node);
    copying(daemon.control_socket(), &dir).await;
    let answer = send(&daemon, &move_to(Some(&dir), true)).await;
    assert_eq!(state_of(&answer), StoreMoveState::Copying);
    drop(held);
    let end = follow_cancelled(&daemon, &dir).await;
    assert_eq!(state_of(&end), StoreMoveState::Cancelled);
    assert!(!dir.join("alpha").exists());
    attach_after_a_move(&t, &daemon).await;
    assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// Its process ends even while the disk is slow, and takes the lock of the Space with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_daemon_that_ends_during_a_move_leaves_the_old_store() {
    let (node, (_disk, dir)) = (Node::new().await, disk());
    let (t, daemon) = with_store(0x85, &node).await;
    daemon.shutdown().await.unwrap();
    let mut process = Process::start(&node).await;
    let held = HeldCopy::new(&node);
    copying(&socket(&node), &dir).await;
    process.signal(Signal::SIGTERM);
    assert!(!process.ended().await.success(), "a store is left");
    drop(held);
    assert!(node.store_dir().join("store.json").exists() && !has_store(&dir));

    let daemon = t.spawn(&node);
    attach_after_a_move(&t, &daemon).await;
    assert!(!dir.join("alpha").exists());
    assert_eq!(read(&daemon, "ws/agent-1/edit.txt").await.unwrap(), b"1");
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}

/// The first store of a Node, which its owner tells the place in advance.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_place_is_chosen_before_the_first_mount() {
    let (node, (_disk, dir)) = (Node::new().await, disk());
    let t = Timed::plain(0x84);
    let daemon = t.spawn(&node);
    let end = follow(&daemon, Some(&dir)).await;
    let SpaceIpcResponse::StoreMove {
        store_dir,
        total_bytes,
        ..
    } = &end
    else {
        panic!("{end:?}");
    };
    assert_eq!(PathBuf::from(store_dir), dir.join("alpha"));
    assert_eq!((state_of(&end), *total_bytes), (StoreMoveState::Done, 0));
    assert!(!has_store(&dir));
    daemon.shutdown().await.unwrap();
    // The controller attaches without a word about the place.
    let daemon = t.start(&node).await;
    assert!(has_store(&dir) && !node.store_dir().exists());
    daemon.shutdown().await.unwrap();
    node.kleyad.stop().await;
}
