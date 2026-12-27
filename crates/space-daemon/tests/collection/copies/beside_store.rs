//! A copy on a host whose local store has a place that the user has chosen, or is moved.

use super::*;
use space_core::model::{StoreMoveState, StorePlaceState};

impl Copied {
    /// A directory on the disk of the copy, for the store.
    fn stores(&self) -> PathBuf {
        let dir = self.dir.path().join("stores");
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(dir).unwrap()
    }

    async fn use_store_dir(&self, dir: &Path) -> SpaceIpcResponse {
        let request = SpaceIpcRequest::UseStoreDir {
            ipc_version: IPC_VERSION_V1,
            dir: Some(dir.display().to_string()),
        };
        self.host.ipc(request).await
    }

    async fn choose_stores(&self) -> PathBuf {
        let stores = self.stores();
        match self.use_store_dir(&stores).await {
            SpaceIpcResponse::StorePlace {
                state: StorePlaceState::Ready,
                ..
            } => stores,
            other => panic!("{other:?}"),
        }
    }

    /// Repeat the request until the move has ended or is refused.
    async fn move_store(&self, dir: Option<&Path>) -> SpaceIpcResponse {
        let request = SpaceIpcRequest::MoveStore {
            ipc_version: IPC_VERSION_V1,
            dir: dir.map(|dir| dir.display().to_string()),
            cancel: false,
        };
        let moved = async {
            loop {
                let answer = self.host.ipc(request.clone()).await;
                let is_under_way = matches!(
                    &answer,
                    SpaceIpcResponse::StoreMove { state, .. } if *state != StoreMoveState::Done
                );
                if !is_under_way {
                    return answer;
                }
            }
        };
        let limit = Duration::from_secs(60);
        tokio::time::timeout(limit, moved).await.unwrap()
    }

    async fn moves_store(&self, dir: Option<&Path>) {
        let answer = self.move_store(dir).await;
        assert!(
            matches!(answer, SpaceIpcResponse::StoreMove { .. }),
            "{answer:?}"
        );
    }

    /// Where the daemon keeps what is not in the store.
    fn state(&self) -> PathBuf {
        self.host.node.state_dir().join("alpha")
    }
}

/// Passes would take the files of the store for those of programs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_and_the_place_of_the_store_are_apart() {
    let lab = Lab::new(0xb0).await;
    let mut copied = Copied::idle(&lab, &["agent-1"]).await;
    let stores = copied.choose_stores().await;
    let link = copied.dir.path().join("link");
    std::os::unix::fs::symlink(&stores, &link).unwrap();
    let place = stores.join("alpha");
    for at in [place.join("work"), link.join("alpha/work"), place.clone()] {
        copied.at = Some(at.clone());
        let said = error_of(copied.mount("agent-1").await, SpaceIpcErrorCode::Invalid);
        // The place itself has a file already.
        let is_told = said.contains("cannot hold the local copy") || at == place;
        assert!(is_told, "{at:?}: {said}");
        assert_eq!(lab.stored_lease().await, None);
        assert!(!place.join("work").exists());
    }
    // A move of the store back to its usual place clears that place first.
    for at in [copied.state().join("store"), copied.state().join("work")] {
        copied.at = Some(at.clone());
        let said = error_of(copied.mount("agent-1").await, SpaceIpcErrorCode::Invalid);
        assert!(said.contains("state directory of Kleya"), "{said}");
        assert!(!at.exists() && !copied.state().join("copy.json").exists());
    }
    copied.at = None;
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    copied.copy_in().await;
    copied.write_edits();
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(committed(&lab).await, files(&EDITS));
    // The record is found without the place of the store.
    assert!(copied.state().join("copy.json").exists());
    assert!(!place.join("copy.json").exists() && place.join("store").exists());

    // Another Space does not get its store in the copy either.
    let inside = copied.file("agent-1/deep");
    fs::create_dir(&inside).unwrap();
    let to_inside = copied.dir.path().join("to-inside");
    std::os::unix::fs::symlink(&inside, &to_inside).unwrap();
    let second = Lab::new(0xb1).await;
    let other = Copied::idle(&second, &["agent-1"]).await;
    for dir in [&inside, &to_inside, &copied.path()] {
        for answer in [
            other.use_store_dir(dir).await,
            other.move_store(Some(dir)).await,
        ] {
            let said = error_of(answer, SpaceIpcErrorCode::Invalid);
            assert!(said.contains("it is in the local copy at"), "{said}");
        }
    }
    assert_eq!(fs::read_dir(&inside).unwrap().count(), 0);
    other.stop().await;
    copied.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_store_of_a_copy_is_moved_once_the_copy_has_ended() {
    let lab = Lab::new(0xb2).await;
    let mut copied = Copied::ready(&lab).await;
    copied.write_edits();
    let stores = copied.stores();
    let refused = copied.move_store(Some(&stores)).await;
    let said = error_of(refused, SpaceIpcErrorCode::Invalid);
    let again = format!(
        "\n  kleya space mount alpha --copy --ws agent-1 --mountpoint '{}' --lease-mode strict",
        copied.path().display()
    );
    for part in [
        "is a local copy.",
        "\n  kleya space unmount alpha --offline\n  kleya space store move alpha\n",
        &again,
    ] {
        assert!(said.contains(part), "{said}");
    }
    assert!(!said.contains("--no-mount"), "{said}");
    assert_eq!(copied.copy().await.state, LocalCopyState::Ready);

    assert!(is_retained(&copied.end(false, true, false).await));
    copied.begin_anew().await;
    copied.moves_store(Some(&stores)).await;
    assert!(stores.join("alpha/store/store.json").exists());
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    copied.copy_in().await;
    assert_eq!(fs::read(copied.file("agent-1/a.txt")).unwrap(), b"one");
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(committed(&lab).await, files(&EDITS));
    copied.stop().await;
}

/// The noted states move with the store, and the record of the files stays where it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_was_left_goes_on_before_and_after_a_move_of_its_store() {
    let lab = Lab::new(0x63).await;
    let mut copied = Copied::ready(&lab).await;
    copied.write("agent-1/a.txt", b"early");
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    let stores = copied.stores();
    for is_moved in [false, true] {
        copied.kill().await;
        copied.write_edits();
        copied.write("agent-1/moved", is_moved.to_string().as_bytes());
        copied.host.spawn();
        // The setting has changed. Nothing is moved or read for that alone.
        assert!(matches!(
            copied.use_store_dir(&stores).await,
            SpaceIpcResponse::StorePlace {
                state: StorePlaceState::Differs,
                has_store: true,
                ..
            }
        ));
        if is_moved {
            copied.moves_store(Some(&stores)).await;
        }
        assert_eq!(stores.join("alpha/store/store.json").exists(), is_moved);
        assert_eq!(copied.copy().await.state, LocalCopyState::Left);
        assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
        let status = copied.copy().await;
        assert_eq!(status.state, LocalCopyState::Ready);
        assert!(status.copying.is_empty() && status.problems.is_empty());
        assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
        let moved = is_moved.to_string();
        let wanted = files(&[EDITS[0], EDITS[1], ("moved", moved.as_bytes())]);
        assert_eq!(committed(&lab).await, wanted);
    }
    assert!(!is_retained(&copied.end(false, false, false).await));
    assert!(!copied.path().exists() && !stores.join("alpha/store").exists());
    copied.stop().await;
}

/// Without the disk of the store, nothing says which files are stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_was_left_waits_for_the_disk_of_its_store() {
    let lab = Lab::new(0x64).await;
    let mut copied = Copied::idle(&lab, &["agent-1"]).await;
    let stores = copied.choose_stores().await;
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    copied.copy_in().await;
    copied.kill().await;
    copied.write_edits();
    let away = copied.dir.path().join("unplugged");
    fs::rename(&stores, &away).unwrap();
    copied.host.spawn();
    let elsewhere = copied.dir.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    for answer in [
        copied.mount("agent-1").await,
        copied.use_store_dir(&elsewhere).await,
        copied.move_store(Some(&elsewhere)).await,
    ] {
        let said = error_of(answer, SpaceIpcErrorCode::Invalid);
        assert!(said.contains("Connect the disk"), "{said}");
    }
    assert!(copied.state().join("copy.json").exists());
    assert_eq!(copied.read("agent-1/a.txt"), b"one");
    assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);

    fs::rename(&away, &stores).unwrap();
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(committed(&lab).await, files(&EDITS));
    copied.stop().await;
}

/// The end of a grant leaves what it could not store. The commands of the refusal bring it along.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_store_of_a_copy_whose_grant_has_ended_is_moved_as_printed() {
    let lab = Lab::new(0x65).await;
    let mut copied = Copied::ready(&lab).await;
    copied.write_edits();
    set_mode(&copied.file("agent-1/b.txt"), 0);
    copied.outlive_the_grant().await;
    let stores = copied.stores();
    // The daemon still has the store open.
    let refused = copied.move_store(Some(&stores)).await;
    let said = error_of(refused, SpaceIpcErrorCode::Invalid);
    let again = format!(
        "\n  kleya space unmount alpha --offline\n  kleya space store move alpha\n  kleya space \
         mount alpha --copy --ws agent-1 --mountpoint '{}' --lease-mode strict",
        copied.path().display()
    );
    for part in [
        "is suspended, and files of its local copy are left.",
        &again,
    ] {
        assert!(said.contains(part), "{said}");
    }
    assert!(!said.contains("--discard"), "{said}");

    assert!(is_retained(&copied.end(false, true, false).await));
    copied.begin_anew().await;
    copied.moves_store(Some(&stores)).await;
    assert!(stores.join("alpha/store/store.json").exists());
    assert_eq!(copied.copy().await.state, LocalCopyState::Left);
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    copied.copy_in().await;
    assert_eq!(copied.read("agent-1/a.txt"), b"one");
    assert_eq!(named(&copied.copy().await), [".kleya/ended/kept-1/b.txt"]);
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(committed(&lab).await, files(&EDITS[..1]));

    assert!(!is_retained(&copied.end(true, true, true).await));
    assert!(!copied.path().exists() && !stores.join("alpha/store").exists());
    assert!(!copied.state().join("copy.json").exists());
    copied.stop().await;
}

/// The Space is attached then, and a changed setting must not keep its grant from being renewed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_could_not_go_on_keeps_its_store_and_can_be_repeated() {
    let lab = Lab::new(0x66).await;
    let mut copied = Copied::ready(&lab).await;
    copied.kill().await;
    copied.write_edits();
    let second = copied.path().join(".kleya/ended/ws/agent-1");
    fs::create_dir_all(&second).unwrap();
    copied.host.spawn();
    let said = error_of(copied.mount("agent-1").await, SpaceIpcErrorCode::Invalid);
    assert!(said.contains("in two places"), "{said}");

    let stores = copied.stores();
    assert!(matches!(
        copied.use_store_dir(&stores).await,
        SpaceIpcResponse::StorePlace {
            state: StorePlaceState::Differs,
            ..
        }
    ));
    let ipc_version = IPC_VERSION_V1;
    let status = copied.host.ipc(SpaceIpcRequest::Status { ipc_version });
    let SpaceIpcResponse::Status {
        copy: Some(copy),
        hydration: Some(_),
        store_retained: false,
        ..
    } = status.await
    else {
        panic!("it is not attached with files that are left");
    };
    assert_eq!(copy.state, LocalCopyState::Left);
    let refused = copied.move_store(Some(&stores)).await;
    let said = error_of(refused, SpaceIpcErrorCode::Invalid);
    let again = "\n  kleya space mount alpha --copy --ws agent-1 --mountpoint '";
    assert!(
        said.contains("is a local copy.") && said.contains(again),
        "{said}"
    );

    fs::remove_dir(&second).unwrap();
    assert_eq!(copied.mount("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(copied.flush("agent-1").await, SpaceIpcResponse::Ok);
    assert_eq!(committed(&lab).await, files(&EDITS));
    copied.stop().await;
}

/// What a program committed, and what another host did, while no daemon ran and the store moved.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commits_cross_a_copy_that_was_left_and_whose_store_was_moved() {
    let lab = Lab::new(0x67).await;
    let first = Copied::ready(&lab).await;
    first.add_worktree();
    let commit = |text: &str| {
        first.write("agent-1/a.txt", text.as_bytes());
        first.git("ws/agent-1", &["add", "."]);
        first.git("ws/agent-1", &["commit", "-qm", text]);
        first.git("ws/agent-1", &["rev-parse", "HEAD"])
    };
    let early = commit("early");
    assert_eq!(first.flush("agent-1").await, SpaceIpcResponse::Ok);

    let mut second = Copied::idle(&lab, &["agent-1", "agent-2"]).await;
    assert_eq!(second.mount("agent-2").await, SpaceIpcResponse::Ok);
    second.copy_in().await;
    let shown = "refs/remotes/space/agent-1/agent-1";
    Box::pin(second.host.daemon().daemon().apply_contributions()).await;
    assert_eq!(second.git("repo", &["rev-parse", shown]), early);

    second.kill().await;
    // A branch of a program, and a change that programs cannot make to what the daemon shows.
    second.git("repo", &["branch", "mine", shown]);
    second.git("repo", &["update-ref", "-d", shown]);
    let late = commit("late");
    assert_eq!(first.flush("agent-1").await, SpaceIpcResponse::Ok);
    second.host.spawn();
    let stores = second.stores();
    second.moves_store(Some(&stores)).await;
    assert_eq!(second.mount("agent-2").await, SpaceIpcResponse::Ok);
    Box::pin(second.host.daemon().daemon().apply_contributions()).await;
    assert_eq!(second.git("repo", &["rev-parse", shown]), late);
    assert_eq!(second.git("repo", &["rev-parse", "mine"]), early);
    second.git("repo", &["fsck", "--connectivity-only"]);
    let status = second.copy().await;
    assert_eq!(
        (status.state, status.last_error),
        (LocalCopyState::Ready, None)
    );
    assert_eq!(second.flush("agent-2").await, SpaceIpcResponse::Ok);
    assert!(!is_retained(&second.end(false, false, false).await));
    assert!(!second.path().exists());
    second.stop().await;
    first.stop().await;
}
