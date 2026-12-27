use super::*;
use crate::{
    flights::{ColdReadPolicy, OfflineChunkHydrator},
    proto::{CreateHow3, NfsStat3, SAttr3},
    storage::EncryptedLocalStore,
    FlushedFile,
};
use space_core::{
    merkle::build_file_entry,
    model::{Blake3Digest, SpaceName, UnpublishedArea, WorkspaceName},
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

/// A file as the shared slices hold it.
fn shared(data: &[u8]) -> Staged {
    let entry = build_file_entry("file", 0o644, 0, data).unwrap();
    let stored = Staged::file(0o644, data.len() as u64, entry.entry.payload, None);
    stored.unwrap().with_mtime(7).shared()
}

async fn remove(vfs: &SpaceVfs, path: &str) -> std::result::Result<(), NfsStat3> {
    let (dir, name) = path.rsplit_once('/').unwrap();
    let removed = vfs.remove(ino(vfs, dir), name).await;
    removed.map(drop).map_err(|(status, _)| status)
}

fn rename(vfs: &SpaceVfs, from: &str, to: &str) -> std::result::Result<(), NfsStat3> {
    let ((from_dir, from), (to_dir, to)) =
        (from.rsplit_once('/').unwrap(), to.rsplit_once('/').unwrap());
    let renamed = vfs.rename(ino(vfs, from_dir), from, ino(vfs, to_dir), to);
    renamed.map(drop).map_err(|(status, _, _)| status)
}

/// Move `ws/main`, which has one file, to the quarantine directory under `name`.
async fn quarantine(vfs: &SpaceVfs, name: &str) {
    let main = WorkspaceName::new("main").unwrap();
    create(vfs, "ws/main/edited").await.unwrap();
    let marks = |tx: &mut crate::storage::StoreTx<'_>| {
        let area = EditMark::Area(UnpublishedArea::Quarantine);
        tx.update_edits(|edits| edits.mark(&area))
    };
    vfs.quarantine_workspace(
        &main,
        name,
        Some(Staged::dir(0o755, BTreeMap::new())),
        marks,
    )
    .unwrap();
    vfs.activate_workspace_lease(&main).unwrap();
}

#[tokio::test]
async fn the_store_is_kept_until_the_last_quarantine_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    let (first, second) = ("main@epoch-1", "main@epoch-3");
    quarantine(&vfs, first).await;
    quarantine(&vfs, second).await;
    let is_marked = |vfs: &SpaceVfs| {
        let edits = vfs.store().edits().unwrap();
        edits.unpublished().contains(&UnpublishedArea::Quarantine)
    };
    let remove = |vfs: &SpaceVfs, name: &str| {
        vfs.remove_shared(|change| change.remove_quarantine(name).map(Some))
            .unwrap()
            .unwrap()
    };
    for other in [
        "",
        ".",
        "..",
        "main@epoch-2",
        "main@epoch-1/edited",
        "../main",
    ] {
        assert!(!remove(&vfs, other), "{other}");
    }
    let tree = ino(&vfs, &format!("{QUARANTINE_PATH}/{first}"));
    let file = ino(&vfs, &format!("{QUARANTINE_PATH}/{first}/edited"));
    assert!(remove(&vfs, first));
    assert!(is_marked(&vfs));
    assert!(vfs.store().get_inode(tree).unwrap().is_none());
    assert!(vfs.store().get_inode(file).unwrap().is_none());
    assert!(!remove(&vfs, first));
    ino(&vfs, &format!("{QUARANTINE_PATH}/{second}/edited"));
    assert!(remove(&vfs, second));
    assert!(!is_marked(&vfs));
}

#[tokio::test]
async fn an_object_gets_its_name_with_everything_that_is_known_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    create(&vfs, "ws/main/old").await.unwrap();
    let before = ino(&vfs, "ws/main/old");
    let content = b"new content".to_vec();
    let entry = build_file_entry("a", 0o755, 0, &content).unwrap().entry;
    let mut object = vfs.begin_object().unwrap();
    vfs.append_object(&mut object, &content).unwrap();
    let new = NewFile {
        mode: 0o755,
        mtime_ns: 7,
        payload: entry.payload.clone(),
        manifest: None,
    };
    let named = vfs.change_shared(|change| {
        change.put_object("ws/main/old", &object, new.clone())?;
        Ok(None::<()>)
    });
    assert!(named.unwrap().is_none());
    assert_eq!(ino(&vfs, "ws/main/old"), before, "nothing has changed yet");
    vfs.change_shared(|change| {
        change.put_object("ws/main/old", &object, new)?;
        Ok(Some(()))
    })
    .unwrap();
    let after = vfs.store().get_inode(ino(&vfs, "ws/main/old")).unwrap();
    let after = after.unwrap();
    assert_ne!(after.ino, before);
    assert_eq!((after.mode, after.mtime_ns, after.size), (0o755, 7, 11));
    assert!(after.has_extents && after.remote_payload == Some(entry.payload));
    let read = vfs.change_shared(|change| change.read("ws/main/old"));
    assert_eq!(read.unwrap().unwrap(), content);
}

#[tokio::test]
async fn a_chunk_is_read_from_a_file_only_if_it_is_there() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    let content: Vec<u8> = (0..20_000_u32).flat_map(u32::to_le_bytes).collect();
    let mut object = vfs.begin_object().unwrap();
    for extent in content.chunks(LOCAL_EXTENT_BYTES) {
        vfs.append_object(&mut object, extent).unwrap();
    }
    let new = NewFile {
        mode: 0o644,
        mtime_ns: 7,
        payload: build_file_entry("a", 0o644, 0, &content)
            .unwrap()
            .entry
            .payload,
        manifest: None,
    };
    vfs.change_shared(|change| {
        change.put_object("ws/main/file", &object, new)?;
        Ok(Some(()))
    })
    .unwrap();
    let ino = ino(&vfs, "ws/main/file");
    let chunk = |offset: usize, bytes: &[u8]| ChunkRef {
        offset: offset as u64,
        len: u32::try_from(bytes.len()).unwrap(),
        blake3: Blake3Digest::hash(bytes),
    };
    let there = &content[30_000..80_000];
    let read = vfs.read_chunk_here(ino, &chunk(30_000, there)).unwrap();
    assert_eq!(read.as_deref(), Some(there));
    // At another place, with an end behind that of the file, and of a file that is not there.
    let beyond = vec![0; 1_000];
    for (ino, chunk) in [
        (ino, chunk(30_001, there)),
        (ino, chunk(content.len() - 10, &beyond)),
        (ino, chunk(2 * content.len(), &beyond)),
        (ino + 1_000, chunk(30_000, there)),
    ] {
        assert!(!matches!(vfs.read_chunk_here(ino, &chunk), Ok(Some(_))));
    }
}

#[tokio::test]
async fn shared_files_belong_to_whoever_can_publish_them() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    let add = |path: &str| {
        vfs.change_shared(|change| change.put(path, shared(b"theirs")).map(Some))
            .unwrap();
    };
    for path in ["artifacts/a", "artifacts/b", "artifacts/dir/c", "shared/d"] {
        add(path);
    }
    vfs.set_writes_shared(false);
    create(&vfs, "artifacts/own").await.unwrap();
    assert_eq!(remove(&vfs, "artifacts/a").await, Err(NfsStat3::RoFs));
    for (from, to) in [
        ("artifacts/a", "artifacts/x"),
        ("artifacts/own", "artifacts/a"),
        ("artifacts/dir", "artifacts/other"),
    ] {
        assert_eq!(rename(&vfs, from, to), Err(NfsStat3::RoFs), "{from} {to}");
    }
    assert_eq!(remove(&vfs, "shared/d").await, Err(NfsStat3::RoFs));
    assert_eq!(create(&vfs, "shared/e").await, Err(NfsStat3::RoFs));
    // What this host has published itself stays as well.
    rename(&vfs, "artifacts/own", "artifacts/renamed").unwrap();
    let again = rename(&vfs, "artifacts/renamed", "artifacts/again");
    assert_eq!(again, Err(NfsStat3::RoFs));
    let removed = remove(&vfs, "artifacts/renamed").await;
    assert_eq!(removed, Err(NfsStat3::RoFs));
    create(&vfs, "artifacts/unfinished").await.unwrap();
    remove(&vfs, "artifacts/unfinished").await.unwrap();

    vfs.set_writes_shared(true);
    assert_eq!(
        create(&vfs, "artifacts/a").await,
        Err(NfsStat3::RoFs),
        "its content stays"
    );
    let moved = rename(&vfs, "artifacts/a", "artifacts/c");
    assert_eq!(moved, Err(NfsStat3::RoFs), "it keeps its key");
    create(&vfs, "artifacts/new").await.unwrap();
    rename(&vfs, "artifacts/new", "artifacts/b").unwrap();
    for name in ["a", "b", "renamed"] {
        remove(&vfs, &format!("artifacts/{name}")).await.unwrap();
    }
    remove(&vfs, "shared/d").await.unwrap();
}

#[tokio::test]
async fn an_applied_file_keeps_its_time_and_can_be_renamed() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    create(&vfs, "shared/mine").await.unwrap();
    vfs.link(ino(&vfs, "shared/mine"), ino(&vfs, "shared"), "link")
        .unwrap();
    let mine = ino(&vfs, "shared/mine");
    let changed = vfs.change_shared(|change| {
        change.put("shared/dir", Staged::dir(0o755, BTreeMap::new()))?;
        change.rename("shared/mine", "shared/dir/mine")?;
        change.put("shared/mine", shared(b"theirs"))?;
        change.set_mode("shared/dir", 0o700)?;
        assert!(change.rename("shared/none", "shared/x").is_err());
        assert!(change.rename("shared/link", "shared/mine").is_err());
        assert!(change.rename("shared/dir", "shared/dir/below").is_err());
        Ok(Some(()))
    });
    assert_eq!(changed.unwrap(), Some(()));
    let inode = |path: &str| vfs.store.get_inode(ino(&vfs, path)).unwrap().unwrap();
    assert_eq!(inode("shared/mine").mtime_ns, 7);
    assert_eq!(
        (inode("shared/dir").mode, inode("shared").nlink),
        (0o700, 3)
    );
    assert_eq!(ino(&vfs, "shared/dir/mine"), mine);
    assert_eq!(vfs.names_of(mine).len(), 2);
    // One name goes, and the file is still found by the other.
    vfs.change_shared(|change| change.remove("shared/dir").map(Some))
        .unwrap();
    assert_eq!(vfs.names_of(mine), ["shared/link"]);
    assert_eq!(vfs.store.get_inode(mine).unwrap().unwrap().nlink, 1);
}

#[tokio::test]
async fn a_listed_file_is_added_or_found_to_be_here() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    let inode = |path: &str| vfs.store.get_inode(ino(&vfs, path)).unwrap().unwrap();
    let adopt = |path: &str, data: &[u8]| {
        let adopted = vfs.change_shared(|change| change.adopt(path, shared(data)).map(Some));
        adopted.unwrap().unwrap()
    };
    let new = "repo/.git/objects/aa/00000000000000000000000000000000000000";
    assert!(adopt(new, b"stored"));
    assert!(!adopt(new, b"stored"));
    assert_eq!(inode(new).contributed, Some(Contributed::Shared));
    assert!(!inode(new).has_extents);

    // The one that is here keeps its bytes, and stays because nothing else has just these.
    create(&vfs, "repo/.git/own").await.unwrap();
    let own = ino(&vfs, "repo/.git/own");
    vfs.write(own, 0, b"here").await.unwrap();
    let file = FlushedFile {
        ino: own,
        content_ns: inode("repo/.git/own").content_ns,
        payload: InodePayload::SingleChunk {
            blake3: Blake3Digest::hash(b"here"),
        },
        manifest: None,
    };
    vfs.record_flushed(&[file]).unwrap();
    assert!(!adopt("repo/.git/own", b"stored"));
    let kept = inode("repo/.git/own");
    assert!(kept.has_extents && kept.remote_payload.is_none());
    assert_eq!(
        (kept.size, kept.contributed),
        (4, Some(Contributed::Shared))
    );
    assert!(!adopt("repo/.git/own", b"stored"));

    // Content that another snapshot stores is taken from the listing from now on.
    let elsewhere = Staged::file(
        0o444,
        9,
        InodePayload::SingleChunk {
            blake3: Blake3Digest::hash(b"elsewhere"),
        },
        None,
    );
    vfs.change_shared(|change| change.put("repo/.git/remote", elsewhere.unwrap()).map(Some))
        .unwrap();
    assert!(!adopt("repo/.git/remote", b"stored"));
    assert_eq!(inode("repo/.git/remote").size, 6);
    vfs.set_contributed(&[own], None).unwrap();
    assert_eq!(inode("repo/.git/own").contributed, None);

    let refused = vfs.change_shared(|change| change.adopt("repo/.git", shared(b"x")).map(Some));
    assert!(refused.is_err());
}

#[tokio::test]
async fn a_change_can_ask_what_is_there_and_note_what_is_to_be_stored() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    let main = WorkspaceName::new("main").unwrap();
    let small = InodePayload::Inline {
        data_b64: B64.encode(b"small"),
    };
    let inline = |size| Staged::file(0o644, size, small.clone(), None).unwrap();
    let remote = InodePayload::SingleChunk {
        blake3: Blake3Digest::hash(b"remote"),
    };
    let remote = Staged::file(0o644, 6, remote, None).unwrap();
    let limit = SHARED_REFS_BYTES_MAX as u64;
    vfs.change_shared(|change| {
        change.put("shared/small", inline(5))?;
        change.put("shared/at-limit", inline(limit))?;
        change.put("shared/over-limit", inline(limit + 1))?;
        change.put("shared/remote", remote)?;
        change.put("shared/own", file("own"))?;
        Ok(Some(()))
    })
    .unwrap();
    let small_ino = ino(&vfs, "shared/small");
    vfs.change_shared(|change| {
        assert_eq!(change.ino("shared/small")?, Some(small_ino));
        assert_eq!(change.ino("shared/none")?, None);
        assert_eq!(change.stored_as("shared/small")?, Some(small.clone()));
        assert_eq!(change.stored_as("shared/own")?, None);
        assert_eq!(change.read("shared/small")?, Some(b"small".to_vec()));
        assert_eq!(change.read("shared/own")?, Some(b"own".to_vec()));
        assert_eq!(change.read("shared/at-limit")?, Some(b"small".to_vec()));
        let too_large = change.read("shared/over-limit").unwrap_err();
        assert!(matches!(too_large, SpaceError::PayloadTooLarge { .. }));
        assert!(change.read("shared/remote").is_err(), "it is not here");
        assert_eq!(change.read("shared")?, None);
        let names = ["at-limit", "over-limit", "own", "remote", "small"];
        let found = change.entries("shared")?;
        assert_eq!(found, Some(names.map(String::from).into()));
        assert_eq!(change.entries("shared/own")?, None);

        change.set_attributes("shared/small", 0o100_600, 7)?;
        assert_eq!(change.meta("note")?, None);
        change.put_meta("note", b"kept")?;
        assert_eq!(change.meta("note")?, Some(b"kept".to_vec()));
        change.mark(&[])?;
        change.mark(&[EditMark::Area(UnpublishedArea::Shared)])?;
        change.mark_behind(&main)?;
        Ok(Some(()))
    })
    .unwrap();
    let changed = vfs.store.get_inode(small_ino).unwrap().unwrap();
    assert_eq!((changed.mode, changed.mtime_ns), (0o600, 7));
    assert_eq!(unpublished(&vfs), [UnpublishedArea::Shared]);
    assert!(vfs.store.edits().unwrap().is_behind(&main));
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
    vfs.set_contributed(&[first, 1 << 40], Some(Contributed::Needed))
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
    vfs.set_writes_shared(false);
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
