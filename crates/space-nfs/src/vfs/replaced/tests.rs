use super::*;
use crate::{
    flights::{ColdReadPolicy, OfflineChunkHydrator},
    proto::{CreateHow3, SAttr3},
    storage::{EditState, EncryptedLocalStore, Room},
    Staged,
};
use space_core::model::SpaceName;
use std::{path::Path, sync::Arc};

const PATH: &str = "ws/main/dir/file";

fn main_ws() -> WorkspaceName {
    WorkspaceName::new("main").unwrap()
}

fn host() -> IrohEndpointId {
    IrohEndpointId::from_bytes([0xab; 32])
}

fn open(dir: &Path) -> SpaceVfs {
    let store = EncryptedLocalStore::open(dir, [7; 32], 1 << 20).unwrap();
    let space = SpaceName::new("work").unwrap();
    let (hydrator, policy) = (Arc::new(OfflineChunkHydrator), ColdReadPolicy::default());
    let vfs = SpaceVfs::new(space, Arc::new(store), hydrator, policy).unwrap();
    vfs.activate_workspace_lease(&main_ws()).unwrap();
    vfs
}

fn ino(vfs: &SpaceVfs, path: &str) -> Option<u64> {
    vfs.lookup_rel_path(path).unwrap()
}

/// Content of the file at `path`, which the server also knows by that path.
async fn content(vfs: &SpaceVfs, path: &str) -> String {
    let ino = ino(vfs, path).unwrap();
    assert_eq!(vfs.rel_path_for(ino, None), path);
    let read = vfs.read(ino, 0, 1 << 10).await.unwrap();
    String::from_utf8(read.data).unwrap()
}

fn file(text: &str) -> Staged {
    Staged::local(0o644, text.into())
}

/// The space with an old file, and the inode of that.
fn with_file(dir: &Path) -> (SpaceVfs, u64) {
    let vfs = open(dir);
    let put = |change: &mut SharedChange<'_>| change.put(PATH, file("old")).map(Some);
    vfs.change_shared(put).unwrap();
    let old = ino(&vfs, PATH).unwrap();
    (vfs, old)
}

fn replace(vfs: &SpaceVfs, text: &str) {
    let replaced = vfs.change_shared(|change| {
        let put = |change: &mut SharedChange<'_>| change.put(PATH, file(text));
        change.replace(&main_ws(), PATH, &host(), put).map(Some)
    });
    assert_eq!(replaced.unwrap(), Some(()));
}

fn noted(vfs: &SpaceVfs) -> usize {
    let list = open_list(vfs.store.get_meta(META_REPLACED).unwrap());
    list.unwrap().len()
}

fn copy(number: usize) -> String {
    conflict_name(PATH, &host(), number)
}

fn state(vfs: &SpaceVfs) -> EditState {
    vfs.store.edits().unwrap().state(&main_ws())
}

#[tokio::test]
async fn a_replaced_file_is_deleted_when_its_time_is_over() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, old) = with_file(dir.path());
    replace(&vfs, "new");
    assert_eq!(content(&vfs, PATH).await, "new");
    assert_eq!(vfs.getattr(old).unwrap().nlink, 0);
    assert_eq!(vfs.settle_replaced(&main_ws()).unwrap(), []);
    assert_eq!(vfs.read(old, 0, 9).await.unwrap().data, b"old");
    let other = WorkspaceName::new("other").unwrap();
    let settled = vfs.settle_kept(Some(&other), Duration::ZERO);
    assert_eq!((settled.unwrap(), noted(&vfs)), (vec![], 1));

    let settled = vfs.settle_kept(Some(&main_ws()), Duration::ZERO);
    assert_eq!((settled.unwrap(), noted(&vfs)), (vec![], 0));
    assert!(vfs.store.get_inode(old).unwrap().is_none());
    assert_eq!(vfs.getattr(old).unwrap_err(), crate::proto::NfsStat3::Stale);
    assert_eq!(content(&vfs, PATH).await, "new");
    assert_eq!(state(&vfs), EditState::Clean);
}

#[test]
fn the_time_is_over_at_its_end() {
    let kept = Duration::from_nanos(10);
    let version = Version {
        payload: None,
        content_ns: 3,
        mode: 0o644,
    };
    let file = Replaced {
        workspace: main_ws(),
        path: PATH.into(),
        ino: 1,
        root: 2,
        before: version.clone(),
        since_ns: 100,
        by: (4, version),
        host: host(),
    };
    // A clock that has gone back ends nothing.
    let is_over = [99, 109, 110, 111].map(|now| file.is_over(now, kept));
    assert_eq!(is_over, [false, false, true, true]);
}

/// The daemon can store the content of a file on this host at any time.
#[test]
fn content_that_is_only_stored_elsewhere_is_no_edit() {
    let inode = |payload: Option<&str>, content_ns, mode| {
        let mut inode = StoredInode::new(9, FType3::Reg, mode, (0, 0), 7);
        inode.remote_payload = payload.map(|text| InodePayload::Inline {
            data_b64: text.into(),
        });
        inode.content_ns = content_ns;
        inode
    };
    let stored = Version::of(&inode(Some("YQ=="), 1, 0o644));
    assert!(!stored.is_changed(&inode(Some("YQ=="), 2, 0o644)));
    for changed in [
        inode(None, 1, 0o644),
        inode(Some("Yg=="), 1, 0o644),
        inode(Some("YQ=="), 1, 0o755),
    ] {
        assert!(stored.is_changed(&changed));
    }
    let local = Version::of(&inode(None, 1, 0o644));
    assert!(!local.is_changed(&inode(None, 1, 0o644)));
    assert!(local.is_changed(&inode(None, 2, 0o644)));
}

#[tokio::test]
async fn a_file_that_was_written_to_has_its_name_again() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, old) = with_file(dir.path());
    replace(&vfs, "new");
    vfs.write(old, 0, b"late").await.unwrap();
    assert_eq!(state(&vfs), EditState::Edited);
    let returned = Returned {
        path: PATH.into(),
        moved_to: Some(copy(1)),
    };
    assert_eq!(vfs.settle_replaced(&main_ws()).unwrap(), [returned]);
    assert_eq!(ino(&vfs, PATH), Some(old));
    assert_eq!(content(&vfs, PATH).await, "late");
    assert_eq!(content(&vfs, &copy(1)).await, "new");
    assert_eq!((vfs.getattr(old).unwrap().nlink, noted(&vfs)), (1, 0));
}

/// A program has changed the restored file as well, or has moved it, or its directory is gone.
#[tokio::test]
async fn a_late_write_replaces_nothing_that_a_program_has_made() {
    for (path, late_at) in [
        (Some(PATH), copy(1)),
        (Some("ws/main/moved"), PATH.to_owned()),
        (None, PATH.to_owned()),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (vfs, old) = with_file(dir.path());
        replace(&vfs, "new");
        let new = ino(&vfs, PATH).unwrap();
        vfs.write(new, 0, b"mine").await.unwrap();
        let moved = vfs.change_shared(|change| {
            match path {
                Some(PATH) => {}
                Some(to) => change.rename(PATH, to)?,
                None => drop(change.remove("ws/main/dir")?),
            }
            Ok(Some(()))
        });
        moved.unwrap();
        vfs.write(old, 0, b"late").await.unwrap();
        let settled = vfs.settle_replaced(&main_ws()).unwrap();
        assert_eq!(settled.len(), 1);
        assert_eq!(settled[0].moved_to, None);
        assert_eq!(content(&vfs, &late_at).await, "late");
        if let Some(path) = path {
            assert_eq!(content(&vfs, path).await, "mine");
        }
    }
}

#[tokio::test]
async fn a_file_in_the_place_of_the_directory_stays_too() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, old) = with_file(dir.path());
    replace(&vfs, "new");
    vfs.change_shared(|change| change.put("ws/main/dir", file("mine")).map(Some))
        .unwrap();
    vfs.write(old, 0, b"late").await.unwrap();
    vfs.settle_replaced(&main_ws()).unwrap();
    let beside = format!("{}/file", conflict_name("ws/main/dir", &host(), 1));
    assert_eq!(content(&vfs, &beside).await, "late");
    assert_eq!(content(&vfs, "ws/main/dir").await, "mine");
}

#[tokio::test]
async fn every_late_write_is_in_a_capture_or_is_an_edit_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, old) = with_file(dir.path());
    replace(&vfs, "new");
    vfs.write(old, 0, b"late").await.unwrap();
    drop(vfs.begin_capture(&main_ws(), false).unwrap());
    assert_eq!(content(&vfs, PATH).await, "late");
    assert_eq!(state(&vfs), EditState::Captured);
    let replaced = ino(&vfs, PATH).unwrap();
    replace(&vfs, "newer");
    vfs.write(replaced, 0, b"last").await.unwrap();
    assert_eq!(state(&vfs), EditState::Edited);
}

/// A changed mode is an edit too. Another store knows the files after a restart.
#[tokio::test]
async fn a_restart_settles_what_was_left() {
    for is_edited in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (vfs, old) = with_file(dir.path());
        replace(&vfs, "new");
        // Whoever reads the names again knows it as well.
        vfs.rebuild_parent_map().unwrap();
        if is_edited {
            let mode = SAttr3 {
                mode: Some(0o755),
                ..SAttr3::default()
            };
            vfs.setattr(old, mode, None).await.unwrap();
        }
        drop(vfs);
        let vfs = open(dir.path());
        assert_eq!(noted(&vfs), 0);
        if is_edited {
            assert_eq!(content(&vfs, PATH).await, "old");
            assert_eq!(content(&vfs, &copy(1)).await, "new");
            assert_eq!(state(&vfs), EditState::Edited);
        } else {
            assert!(vfs.store.get_inode(old).unwrap().is_none());
            assert_eq!(content(&vfs, PATH).await, "new");
        }
    }
}

#[tokio::test]
async fn only_a_file_without_other_names_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, old) = with_file(dir.path());
    let parent = ino(&vfs, "ws/main").unwrap();
    vfs.link(old, parent, "second").unwrap();
    replace(&vfs, "new");
    assert_eq!(noted(&vfs), 0);
    vfs.write(old, 0, b"late").await.unwrap();
    assert_eq!(content(&vfs, "ws/main/second").await, "late");
    assert_eq!(content(&vfs, PATH).await, "new");
}

#[tokio::test]
async fn a_change_that_fails_keeps_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, old) = with_file(dir.path());
    let failed = vfs.change_shared(|change| {
        let put = |change: &mut SharedChange<'_>| change.put(PATH, file("new"));
        change.replace(&main_ws(), PATH, &host(), put)?;
        Ok(None::<()>)
    });
    assert_eq!((failed.unwrap(), noted(&vfs)), (None, 0));
    assert_eq!(ino(&vfs, PATH), Some(old));
    assert_eq!(vfs.getattr(old).unwrap().nlink, 1);
}

#[test]
fn a_damaged_list_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    let mut tx = vfs.store.begin(Room::Free).unwrap();
    tx.put_meta(META_REPLACED, b"{").unwrap();
    tx.commit_unsynced().unwrap();
    let err = vfs.settle_replaced(&main_ws()).unwrap_err();
    assert!(matches!(err, SpaceError::Serialization { .. }), "{err}");
}

#[tokio::test]
async fn the_first_free_copy_name_is_taken() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, old) = with_file(dir.path());
    replace(&vfs, "new");
    let how = CreateHow3::Unchecked(SAttr3::default());
    let parent = ino(&vfs, "ws/main/dir").unwrap();
    let name = copy(1).rsplit_once('/').unwrap().1.to_owned();
    vfs.create(parent, &name, how).await.unwrap();
    vfs.write(old, 0, b"late").await.unwrap();
    let settled = vfs.settle_replaced(&main_ws()).unwrap();
    assert_eq!(settled[0].moved_to, Some(copy(2)));
}

/// A program goes on writing while a restore replaces the file, and only some of it is stored.
#[tokio::test]
async fn a_refused_write_to_a_replaced_file_is_known_once_it_has_a_name_again() {
    let dir = tempfile::tempdir().unwrap();
    let (vfs, old) = with_file(dir.path());
    assert_eq!(vfs.replaced_path(old), None);
    replace(&vfs, "new");
    assert_eq!(vfs.replaced_path(old), Some(format!("ws/main/{NO_NAME}")));
    vfs.write(old, 0, b"late").await.unwrap();
    let too_far = space_core::limits::FILE_BYTES_MAX;
    vfs.write(old, too_far, b"1").await.unwrap_err();
    assert!(vfs.refused_writes().is_empty(), "nobody can read it yet");
    assert_eq!(vfs.settle_replaced(&main_ws()).unwrap().len(), 1);
    assert_eq!(vfs.refused_writes().writes[0].path, PATH);
    assert_eq!(content(&vfs, PATH).await, "late");
}
