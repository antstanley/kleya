use super::*;
use crate::{
    flights::{ColdReadPolicy, OfflineChunkHydrator},
    proto::{CreateHow3, NfsStat3, SAttr3},
    storage::EncryptedLocalStore,
};
use space_core::{
    merkle::build_file_entry,
    model::{SpaceName, UnpublishedArea, WorkspaceName},
};
use std::{path::Path, sync::Arc};

fn open(dir: &Path) -> SpaceVfs {
    let store = EncryptedLocalStore::open(dir, [7; 32], 1 << 20).unwrap();
    let (space, hydrator) = (
        SpaceName::new("work").unwrap(),
        Arc::new(OfflineChunkHydrator),
    );
    let policy = ColdReadPolicy::default();
    let vfs = SpaceVfs::new(space, Arc::new(store), hydrator, policy).unwrap();
    let main = WorkspaceName::new("main").unwrap();
    vfs.activate_workspace_lease(&main).unwrap();
    vfs
}

fn oid(first: u8) -> Oid {
    Oid::from_bytes([first; 20]).unwrap()
}

fn stored(data: &[u8]) -> Staged {
    let entry = build_file_entry("object", 0o444, 0, data).unwrap();
    Staged::contributed(
        0o444,
        data.to_vec(),
        (entry.entry.payload, entry.manifest.map(|named| named.1)),
    )
}

fn file(data: &str) -> Staged {
    Staged::local(0o644, data.into())
}

fn ino(vfs: &SpaceVfs, path: &str) -> u64 {
    vfs.lookup_rel_path(path).unwrap().unwrap()
}

async fn content(vfs: &SpaceVfs, path: &str) -> Vec<u8> {
    let ino = ino(vfs, path);
    assert_eq!(vfs.rel_path_for(ino, None), path);
    let size = vfs.store.get_inode(ino).unwrap().unwrap().size;
    let read = vfs.read(ino, 0, u32::try_from(size).unwrap() + 1).await;
    read.unwrap().data
}

async fn create(vfs: &SpaceVfs, path: &str) -> std::result::Result<u64, NfsStat3> {
    let (dir, name) = path.rsplit_once('/').unwrap();
    let how = CreateHow3::Unchecked(SAttr3::default());
    let made = vfs.create(ino(vfs, dir), name, how).await;
    made.map(|made| made.ino).map_err(|(status, _)| status)
}

fn unpublished(vfs: &SpaceVfs) -> Vec<UnpublishedArea> {
    let areas = vfs.store.edits().unwrap().unpublished();
    areas.into_iter().collect()
}

#[tokio::test]
async fn a_file_that_goes_leaves_its_other_names() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    let heads = "repo/.git/refs/heads";
    let put = |change: &mut SharedChange<'_>| {
        for name in ["main", "feat/x"] {
            change.put(&format!("{heads}/{name}"), file(name))?;
        }
        change.put("repo/.git/refs/tags/notes", file(""))?;
        Ok(Some(()))
    };
    vfs.change_shared(put).unwrap();
    let kept = ino(&vfs, "repo/.git/refs/tags");
    for (path, name) in [("main", "one"), ("feat/x", "two")] {
        let from = ino(&vfs, &format!("{heads}/{path}"));
        vfs.link(from, kept, name).unwrap();
    }
    // One goes by itself, and one with its directory.
    for path in ["main", "feat"] {
        let path = format!("{heads}/{path}");
        let removed = vfs.change_shared(|change| change.remove(&path).map(Some));
        assert_eq!(removed.unwrap(), Some(true));
    }
    assert_eq!(content(&vfs, "repo/.git/refs/tags/one").await, b"main");
    assert_eq!(content(&vfs, "repo/.git/refs/tags/two").await, b"feat/x");
}

#[tokio::test]
async fn only_unfinished_packs_with_the_same_beginning_are_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    let begin: Vec<u8> = (0..=u8::MAX).cycle().take(1_000).collect();
    let (whole, other) = ([&begin[..], b"more"].concat(), vec![7; 1_000]);
    let least = PACK_BEGIN_BYTES_MIN;
    let files: [(&str, &[u8], bool); 7] = [
        ("tmp_pack_aaaaaa", &whole, false),
        ("tmp_pack_bbbbbb", &begin[..least], false),
        ("tmp_pack_cccccc", &begin[..=least], false),
        ("tmp_pack_dddddd", &begin[..least - 1], true),
        ("tmp_pack_eeeeee", &other, true),
        ("tmp_idx_aaaaaa", &whole, true),
        ("pack-1.pack", &whole, true),
    ];
    let path = |name: &str| format!("repo/.git/objects/pack/{name}");
    let put = |change: &mut SharedChange<'_>| {
        for (name, data, _) in files {
            change.put(&path(name), Staged::local(0o444, data.to_vec()))?;
        }
        Ok(Some(()))
    };
    vfs.change_shared(put).unwrap();
    assert_eq!(vfs.drop_unfinished_packs(&begin).unwrap(), 3);
    assert_eq!(vfs.drop_unfinished_packs(&begin).unwrap(), 0);
    for (name, _, stays) in files {
        let found = vfs.lookup_rel_path(&path(name)).unwrap();
        assert_eq!(found.is_some(), stays, "{name}");
    }
}

#[tokio::test]
async fn contributed_objects_can_be_read_and_are_no_edits() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    let (small, large) = (b"small".to_vec(), vec![5; 3 * LOCAL_EXTENT_BYTES + 7]);
    let objects = BTreeMap::from([(oid(1), stored(&small)), (oid(2), stored(&small))]);
    assert_eq!(vfs.install_objects(objects).unwrap(), 2);
    let again = BTreeMap::from([(oid(1), stored(b"other")), (oid(3), stored(&small))]);
    assert_eq!(vfs.install_objects(again).unwrap(), 1);
    assert_eq!(content(&vfs, &object_path(&oid(1))).await, small);

    let mut object = vfs.begin_object().unwrap();
    for part in large.chunks(LOCAL_EXTENT_BYTES) {
        vfs.append_object(&mut object, part).unwrap();
    }
    assert_eq!(vfs.lookup_rel_path(&object_path(&oid(4))).unwrap(), None);
    vfs.finish_object(&object, &oid(4)).unwrap();
    assert_eq!(content(&vfs, &object_path(&oid(4))).await, large);
    // One that is there already is left as it is.
    let mut second = vfs.begin_object().unwrap();
    vfs.append_object(&mut second, b"x").unwrap();
    vfs.finish_object(&second, &oid(4)).unwrap();
    assert_eq!(vfs.store.get_inode(second.ino).unwrap(), None);
    assert_eq!(content(&vfs, &object_path(&oid(4))).await, large);
    assert_eq!(unpublished(&vfs), []);

    let first = ino(&vfs, &object_path(&oid(1)));
    let state = |vfs: &SpaceVfs| vfs.store.get_inode(first).unwrap().unwrap().contributed;
    assert_eq!(state(&vfs), Some(Contributed::Unneeded));
    vfs.set_contributed(&[first, 1 << 40], Contributed::Needed)
        .unwrap();
    assert_eq!(state(&vfs), Some(Contributed::Needed));
    drop(vfs);
    let vfs = open(dir.path());
    assert_eq!(state(&vfs), Some(Contributed::Needed));
    assert_eq!(content(&vfs, &object_path(&oid(4))).await, large);
}

#[tokio::test]
async fn a_shared_change_takes_effect_as_a_whole() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    let refs = "repo/.git/refs/remotes/space/two";
    let made = vfs.change_shared(|change| {
        change.put(&format!("{refs}/feat/x"), file("1"))?;
        change.put(&format!("{refs}/head"), file("2"))?;
        assert_eq!(change.read(&format!("{refs}/head"))?, Some(b"2".to_vec()));
        change.put_meta("applied", b"one").map(Some)
    });
    made.unwrap().unwrap();
    assert_eq!(content(&vfs, &format!("{refs}/feat/x")).await, b"1");
    let feat = ino(&vfs, &format!("{refs}/feat"));
    let files = |vfs: &SpaceVfs| {
        let files = vfs.change_shared(|change| change.files(refs).map(Some));
        files.unwrap().unwrap()
    };
    let before = [format!("{refs}/feat/x"), format!("{refs}/head")];
    assert_eq!(files(&vfs), before);

    // Refused by the one who makes it, or because it fails.
    let refused = vfs.change_shared(|change| {
        change.remove(refs)?;
        Ok(None::<()>)
    });
    assert_eq!(refused.unwrap(), None);
    let failed = vfs.change_shared(|change| {
        change.remove(&format!("{refs}/feat"))?;
        change.put(&format!("{refs}/head/x"), file("3"))?;
        Ok(Some(()))
    });
    assert!(failed.is_err(), "a file is in the way");
    assert_eq!(files(&vfs), before);
    assert_eq!(vfs.rel_path_for(feat, None), format!("{refs}/feat"));

    // A directory gives way to a file, and nothing is left of what was in it.
    let done = vfs.change_shared(|change| {
        change.put(&format!("{refs}/feat"), file("4"))?;
        assert!(!change.exists(&format!("{refs}/feat/x"))?);
        assert!(!change.remove(&format!("{refs}/none"))?);
        change.put_meta("applied", b"two").map(Some)
    });
    done.unwrap().unwrap();
    assert_eq!(content(&vfs, &format!("{refs}/feat")).await, b"4");
    assert_eq!(vfs.rel_path_for(feat, None), "");
    assert_eq!(vfs.store.get_inode(feat).unwrap(), None);
    assert_eq!(
        vfs.store.get_meta("applied").unwrap(),
        Some(b"two".to_vec())
    );
    assert_eq!(unpublished(&vfs), []);
    let bad = vfs.change_shared(|change| change.put("artifacts/../x", file("")).map(Some));
    assert!(bad.is_err());
}

#[tokio::test]
async fn the_artifacts_of_other_workspaces_are_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    let tree = BTreeMap::from([("plan.md".to_owned(), file("a plan"))]);
    let put = vfs.change_shared(|change| {
        change
            .put("artifacts/.ws/two", Staged::dir(0o755, tree))
            .map(Some)
    });
    put.unwrap().unwrap();
    assert_eq!(content(&vfs, "artifacts/.ws/two/plan.md").await, b"a plan");
    for path in [
        "artifacts/.ws/x",
        "artifacts/.ws/two/x",
        "artifacts/.ws/two/plan.md",
    ] {
        assert_eq!(create(&vfs, path).await, Err(NfsStat3::RoFs), "{path}");
    }
    let shown = ino(&vfs, "artifacts/.ws/two");
    assert_eq!(
        vfs.remove(shown, "plan.md").await.unwrap_err().0,
        NfsStat3::RoFs
    );
    let artifacts = ino(&vfs, "artifacts");
    let moved = vfs.rename(artifacts, ".ws", artifacts, "mine");
    assert_eq!(moved.unwrap_err().0, NfsStat3::RoFs);
    assert_eq!(unpublished(&vfs), []);
    create(&vfs, "artifacts/mine").await.unwrap();
    assert_eq!(unpublished(&vfs), [UnpublishedArea::Artifacts]);
}

#[tokio::test]
async fn a_pack_from_another_host_is_no_edit() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    let put = |id: &str| format!("repo/.git/objects/pack/pack-{id}.pack");
    let (theirs, mine) = ("ab".repeat(20), "cd".repeat(20));
    let made = vfs.change_shared(|change| {
        change
            .put("repo/.git/objects/pack/tmp_pack_1", file(""))
            .map(Some)
    });
    made.unwrap().unwrap();
    vfs.expect_pack(&theirs);
    let packs = ino(&vfs, "repo/.git/objects/pack");
    let name = put(&theirs);
    let name = name.rsplit_once('/').unwrap().1;
    vfs.rename(packs, "tmp_pack_1", packs, name).unwrap();
    assert_eq!(unpublished(&vfs), []);
    create(&vfs, &put(&mine)).await.unwrap();
    assert_eq!(unpublished(&vfs), [UnpublishedArea::Repo]);
}

#[tokio::test]
async fn an_artifact_that_was_taken_over_is_published_and_its_copies_can_be_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    let names = [
        "plan.md",
        "plan.md.conflict-0123abcd",
        "same.md",
        "draft.md",
    ];
    for name in &names[2..] {
        create(&vfs, &format!("artifacts/{name}")).await.unwrap();
    }
    let put = vfs.change_shared(|change| {
        for name in &names[..2] {
            change.put(&format!("artifacts/{name}"), file("a plan"))?;
        }
        change.publish_artifact("artifacts/same.md")?;
        change.publish_artifact("artifacts/absent").map(Some)
    });
    put.unwrap().unwrap();
    let artifacts = ino(&vfs, "artifacts");
    for (name, is_published) in names.into_iter().zip([true, true, true, false]) {
        let ino = ino(&vfs, &format!("artifacts/{name}"));
        let written = vfs.write(ino, 0, b"other").await;
        assert_eq!(written.is_err(), is_published, "{name}");
    }
    let removed = vfs.remove(artifacts, "plan.md").await;
    assert_eq!(removed.unwrap_err().0, NfsStat3::RoFs);
    for name in ["plan.md.conflict-0123abcd", "draft.md"] {
        vfs.remove(artifacts, name).await.unwrap();
    }
}

#[test]
fn the_name_of_a_copy_is_told_from_others() {
    for copy in [
        "a.conflict-0123abcd",
        "a.conflict-0123abcd-2",
        "a.conflict-0123abcd.conflict-ffffffff-10",
    ] {
        assert!(is_conflict_copy(copy), "{copy}");
    }
    for other in [
        "a",
        ".conflict-0123abcd",
        "a.conflict-",
        "a.conflict-0123abc",
        "a.conflict-0123abcde",
        "a.conflict-0123ABCD",
        "a.conflict-0123abcg",
        "a.conflict-0123abcd-",
        "a.conflict-0123abcd-x",
        "a.conflict-0123abcd.txt",
    ] {
        assert!(!is_conflict_copy(other), "{other}");
    }
}
