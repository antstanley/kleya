use super::*;
use crate::{
    flights::{ColdReadPolicy, OfflineChunkHydrator},
    storage::EncryptedLocalStore,
};
use space_core::model::SpaceName;
use std::path::Path;

fn mount(dir: &Path) -> SpaceVfs {
    let store = EncryptedLocalStore::open(dir, [7; 32], 1024 * 1024).unwrap();
    let (space, hydrator) = (SpaceName::new("work"), Arc::new(OfflineChunkHydrator));
    let policy = ColdReadPolicy::default();
    SpaceVfs::new(space.unwrap(), Arc::new(store), hydrator, policy).unwrap()
}

fn names(vfs: &SpaceVfs, dir: u64) -> Vec<String> {
    let listed = vfs.readdir(dir, 0).unwrap().entries.into_iter();
    let mut names: Vec<String> = listed.map(|entry| entry.name).collect();
    names.retain(|name| !name.starts_with('.'));
    names.sort_unstable();
    names
}

/// Put what `shared/<name>` is at `shared/claims` instead, where no client can.
fn cover(vfs: &SpaceVfs, name: &str) {
    let shared = vfs.lookup_rel_path(SHARED_DIR).unwrap().unwrap();
    let mut tx = vfs.store.begin(Room::Reserve).unwrap();
    let mut entries = tx.dirents(shared).unwrap();
    let ino = entries.remove(name).unwrap();
    entries.insert(CLAIMS_DIR.to_owned(), ino);
    tx.put_dirents(shared, &entries).unwrap();
    tx.commit().unwrap();
}

#[tokio::test]
async fn files_that_are_at_the_place_of_the_claims_get_another() {
    let tmp = tempfile::tempdir().unwrap();
    let any = || CreateHow3::Unchecked(SAttr3::default());
    let vfs = mount(tmp.path());
    let shared = vfs.lookup_rel_path(SHARED_DIR).unwrap().unwrap();
    let old = vfs.mkdir(shared, "old", SAttr3::default()).unwrap().ino;
    let note = vfs.create(old, "note", any()).await.unwrap().ino;
    let _ = vfs.write(note, 0, b"mine").await.unwrap();
    cover(&vfs, "old");
    assert_eq!(names(&vfs, shared), [CLAIMS_DIR]);
    assert_eq!(names(&vfs, VIRTUAL_CLAIMS_DIR_INO), Vec::<String>::new());
    drop(vfs);

    let vfs = mount(tmp.path());
    assert_eq!(names(&vfs, shared), [CLAIMS_DIR, "claims.local"]);
    let found = vfs.lookup_rel_path("shared/claims.local/note");
    assert_eq!(found.unwrap(), Some(note));
    assert_eq!(vfs.read(note, 0, 100).await.unwrap().data, b"mine");
    // A name that is taken is left alone.
    let _ = vfs.create(shared, "file", any()).await.unwrap();
    cover(&vfs, "file");
    drop(vfs);
    let all = [CLAIMS_DIR, "claims.local", "claims.local-2"];
    for _ in 0..2 {
        assert_eq!(names(&mount(tmp.path()), shared), all);
    }
}

#[tokio::test]
async fn the_directory_of_the_claims_does_not_go_with_shared() {
    let tmp = tempfile::tempdir().unwrap();
    let vfs = mount(tmp.path());
    let removed = vfs.rmdir(ROOT_INO, SHARED_DIR).unwrap_err();
    assert_eq!(removed.0, NfsStat3::NotEmpty);
    let made = vfs.mkdir(ROOT_INO, "artifacts", SAttr3::default());
    assert_eq!(made.unwrap_err().0, NfsStat3::Exist);
    let artifacts = vfs.lookup_rel_path("artifacts").unwrap().unwrap();
    let _ = vfs.mkdir(artifacts, "new", SAttr3::default()).unwrap();
    for (from, to) in [
        ((artifacts, "new"), (ROOT_INO, SHARED_DIR)),
        ((ROOT_INO, SHARED_DIR), (artifacts, "old")),
    ] {
        let moved = vfs.rename(from.0, from.1, to.0, to.1).unwrap_err();
        assert_eq!(moved.0, NfsStat3::Perm);
    }
    let shared = vfs.lookup_rel_path(SHARED_DIR).unwrap().unwrap();
    assert_eq!(names(&vfs, shared), [CLAIMS_DIR]);
}
