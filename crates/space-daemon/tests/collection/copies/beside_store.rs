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

/// The record of the files stays where it is, so they are still found and deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_move_leaves_the_files_of_an_ended_copy_to_a_discard() {
    let lab = Lab::new(0xb3).await;
    let mut copied = Copied::ready(&lab).await;
    copied.write_edits();
    copied.outlive_the_grant().await;
    let stores = copied.stores();
    // The daemon still has the store open, and could not attach the Space as it was.
    let refused = copied.move_store(Some(&stores)).await;
    let said = error_of(refused, SpaceIpcErrorCode::Invalid);
    assert!(said.contains("--discard") && !said.contains("--no-mount"));

    copied.restart().await;
    copied.moves_store(Some(&stores)).await;
    assert!(stores.join("alpha/store/store.json").exists());
    assert_eq!(copied.copy().await.state, LocalCopyState::Left);
    let said = error_of(copied.mount("agent-1").await, SpaceIpcErrorCode::Invalid);
    assert!(said.contains("--discard"), "{said}");
    assert!(!is_retained(&copied.end(true, true, true).await));
    assert!(!copied.path().exists() && !stores.join("alpha/store").exists());
    assert!(!copied.state().join("copy.json").exists());
    copied.stop().await;
}
