use super::*;
use crate::limits::DECODED_LIST_CHUNKS_MIN;
use space_core::limits::{FILE_BYTES_MAX, LOCAL_EXTENT_BYTES};

const EXTENT: u64 = LOCAL_EXTENT_BYTES as u64;
const KEY: [u8; AEAD_KEY_BYTES] = [7; AEAD_KEY_BYTES];

fn reopen(dir: &Path) -> EncryptedLocalStore {
    EncryptedLocalStore::open(dir, KEY, 1024 * 1024).unwrap()
}

fn store() -> (tempfile::TempDir, EncryptedLocalStore) {
    let dir = tempfile::tempdir().unwrap();
    let store = reopen(dir.path());
    (dir, store)
}

/// A file with local extents. Without its inode, the extents would be removed on reopening.
fn put_file(store: &EncryptedLocalStore, ino: u64, size: u64) {
    let mut inode = StoredInode::new(ino, FType3::Reg, 0o644, (0, 0), 5);
    inode.has_extents = true;
    inode.size = size;
    let mut tx = store.begin(Room::Free).unwrap();
    tx.put_inode(&inode).unwrap();
    tx.commit().unwrap();
}

fn write(store: &EncryptedLocalStore, ino: u64, offset: u64, data: &[u8]) -> Result<()> {
    let mut tx = store.begin(Room::Free)?;
    tx.write_extents(ino, offset, data)?;
    tx.commit()
}

fn truncate(store: &EncryptedLocalStore, ino: u64, size: u64) -> usize {
    let mut tx = store.begin(Room::Free).unwrap();
    let removed = tx.truncate_extents(ino, size).unwrap();
    tx.commit().unwrap();
    removed
}

fn files_in(dir: &Path) -> usize {
    fs::read_dir(dir).unwrap().count()
}

#[test]
fn shrinking_a_sparse_file_visits_only_its_stored_extents() {
    let (_dir, store) = store();
    write(&store, 20, 0, b"head").unwrap();
    write(&store, 20, FILE_BYTES_MAX - 4, b"tail").unwrap();
    write(&store, 21, 5 * EXTENT, b"other").unwrap();
    assert_eq!(files_in(&store.upper_dir), 3);

    assert_eq!(truncate(&store, 20, 0), 2);
    assert_eq!(truncate(&store, 20, 0), 0);
    assert_eq!(files_in(&store.upper_dir), 1);
    let other = store.read_upper_range(21, 5 * EXTENT, 5, 6 * EXTENT);
    assert_eq!(other.unwrap(), b"other");
}

#[test]
fn a_shorter_file_keeps_the_extents_it_still_needs() {
    let (_dir, store) = store();
    let data = vec![9; 3 * LOCAL_EXTENT_BYTES];
    write(&store, 20, 0, &data).unwrap();
    write(&store, 20, EXTENT, &data[..10]).unwrap();
    assert_eq!(truncate(&store, 20, 2 * EXTENT), 1);
    assert_eq!(truncate(&store, 20, EXTENT + 1), 0);
    // What was cut off does not come back when the file grows again.
    let grown = store.read_upper_range(20, EXTENT, 3, 3 * EXTENT).unwrap();
    assert_eq!(grown, [9, 0, 0]);
    assert_eq!(truncate(&store, 20, 0), 2);
    assert_eq!(files_in(&store.upper_dir), 0);
}

#[test]
fn a_range_is_read_across_extents_and_holes() {
    let (_dir, store) = store();
    let store = Arc::new(store);
    write(&store, 20, EXTENT - 2, b"abcd").unwrap();
    write(&store, 20, 3 * EXTENT, b"z").unwrap();
    let size = 3 * EXTENT + 1;
    let all = store.read_upper_range(20, 0, usize::MAX, size).unwrap();
    assert_eq!(all.len() as u64, size);
    let extents = store.view().unwrap().extents(20).unwrap();
    for offset in [
        0,
        EXTENT - 3,
        EXTENT - 1,
        EXTENT,
        EXTENT + 1,
        2 * EXTENT,
        size - 1,
    ] {
        for count in [1, 3, LOCAL_EXTENT_BYTES, 2 * LOCAL_EXTENT_BYTES + 5] {
            let part = store.read_upper_range(20, offset, count, size).unwrap();
            let from = usize::try_from(offset).unwrap();
            assert_eq!(
                part,
                all[from..(from + count).min(all.len())],
                "{offset}+{count}"
            );
            let in_view = store.read_extents(20, &extents, offset, part.len());
            assert_eq!(in_view.unwrap().unwrap(), part, "{offset}+{count}");
        }
    }
    let at = usize::try_from(EXTENT - 2).unwrap();
    assert_eq!(&all[at..at + 4], b"abcd");
    assert_eq!(all.last(), Some(&b'z'));
    assert_eq!(store.read_upper_range(20, size, 1, size).unwrap(), b"");
}

#[test]
fn no_extent_is_written_past_the_largest_file() {
    let (_dir, store) = store();
    for offset in [FILE_BYTES_MAX, u64::MAX] {
        assert!(write(&store, 20, offset, b"x").is_err());
    }
    assert!(write(&store, 20, FILE_BYTES_MAX - 1, b"xy").is_err());
    write(&store, 20, FILE_BYTES_MAX - 1, b"x").unwrap();
    assert_eq!(files_in(&store.upper_dir), 1);
}

#[test]
fn a_transaction_that_is_dropped_changes_nothing() {
    let (_dir, store) = store();
    put_file(&store, 20, 4);
    write(&store, 20, 0, b"kept").unwrap();
    let mut tx = store.begin(Room::Free).unwrap();
    tx.write_extents(20, 0, b"lost").unwrap();
    tx.truncate_extents(20, 2).unwrap();
    tx.delete_inode(20).unwrap();
    tx.put_meta("m", b"v").unwrap();
    assert!(tx.inode(20).unwrap().is_none());
    assert_eq!(files_in(&store.upper_dir), 3);
    drop(tx);
    assert_eq!(files_in(&store.upper_dir), 1);
    assert_eq!(store.read_upper_range(20, 0, 4, 4).unwrap(), b"kept");
    assert!(store.get_inode(20).unwrap().is_some());
    assert_eq!(store.get_meta("m").unwrap(), None);
}

#[test]
fn an_extent_whose_file_is_missing_is_an_error_and_not_zeros() {
    let (_dir, store) = store();
    let store = Arc::new(store);
    write(&store, 20, 0, b"edit").unwrap();
    let extents = store.view().unwrap().extents(20).unwrap();
    let file = fs::read_dir(&store.upper_dir).unwrap().next().unwrap();
    let path = file.unwrap().path();
    // One that cannot be read is not one that was deleted after a snapshot was begun.
    let content = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert!(store.read_extents(20, &extents, 0, 4).is_err());
    fs::remove_dir(&path).unwrap();
    fs::write(&path, content).unwrap();
    let read = store.read_extents(20, &extents, 0, 4).unwrap();
    assert_eq!(read.unwrap(), b"edit");
    fs::remove_file(&path).unwrap();
    assert_eq!(store.read_extents(20, &extents, 0, 4).unwrap(), None);
    assert!(store.read_upper_range(20, 0, 4, 4).is_err());
    // A hole has no file and is not one.
    assert_eq!(
        store.read_upper_range(20, EXTENT, 2, 2 * EXTENT).unwrap(),
        [0, 0]
    );
}

#[test]
fn readers_see_the_old_content_or_the_new_while_it_is_replaced() {
    let (_dir, store) = store();
    let block = |byte: u8| vec![byte; 2 * LOCAL_EXTENT_BYTES];
    write(&store, 20, 0, &block(0)).unwrap();
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            for byte in 1..=40 {
                write(&store, 20, 0, &block(byte)).unwrap();
            }
        });
        let mut last = 0;
        while !writer.is_finished() {
            let read = store
                .read_upper_range(20, 0, usize::MAX, 2 * EXTENT)
                .unwrap();
            assert!(read.iter().all(|byte| *byte == read[0]));
            assert!(read[0] >= last);
            last = read[0];
        }
    });
}

#[test]
fn a_reopened_store_goes_on_where_it_was() {
    let (dir, store) = store();
    let future = wall_nanos() + 3_600_000_000_000;
    let mut tx = store.begin(Room::Free).unwrap();
    let ino = tx.alloc_ino().unwrap();
    let mut inode = StoredInode::new(ino, FType3::Reg, 0o644, (0, 0), future);
    inode.has_extents = true;
    inode.size = 4;
    tx.put_inode(&inode).unwrap();
    tx.write_extents(ino, 0, b"edit").unwrap();
    tx.commit().unwrap();
    drop(store);

    let store = reopen(dir.path());
    assert!(
        store.next_monotonic_ns() > future,
        "a change time went back"
    );
    let mut tx = store.begin(Room::Free).unwrap();
    assert_eq!(tx.alloc_ino().unwrap(), ino + 1);
    tx.write_extents(ino, 0, b"next").unwrap();
    tx.commit().unwrap();
    assert_eq!(store.read_upper_range(ino, 0, 4, 4).unwrap(), b"next");
    assert_eq!(files_in(&store.upper_dir), 1);
}

#[test]
fn an_edit_after_a_restart_is_newer_than_the_last_snapshot() {
    let (dir, store) = store();
    let main = space_core::model::WorkspaceName::new("main").unwrap();
    // The snapshot was taken before the clock was set back.
    let captured = wall_nanos() + 3_600_000_000_000;
    let mut tx = store.begin(Room::Free).unwrap();
    tx.update_edits(|edits| {
        edits.confirm(&main, captured);
        true
    })
    .unwrap();
    tx.commit().unwrap();
    drop(store);
    assert!(reopen(dir.path()).next_monotonic_ns() > captured);
}

/// A long chunk list is decoded once for each version of the inode, and not kept without the key.
#[test]
fn an_inode_with_a_long_list_stays_decoded_until_it_changes_or_the_store_is_locked() {
    let (dir, store) = store();
    let mut inode = StoredInode::new(20, FType3::Reg, 0o644, (0, 0), 5);
    let chunk = |offset| ChunkRef {
        blake3: Blake3Digest::hash(b"chunk"),
        offset,
        len: 1,
    };
    let list = |chunks: usize| Some(Arc::new((0..chunks as u64).map(chunk).collect()));
    let put = |inode: &StoredInode| {
        let mut tx = store.begin(Room::Free).unwrap();
        tx.put_inode(inode).unwrap();
        tx.commit().unwrap();
    };
    inode.remote_manifest = list(DECODED_LIST_CHUNKS_MIN - 1);
    put(&inode);
    assert_eq!(store.get_inode(20).unwrap().as_ref(), Some(&inode));
    assert_eq!(store.decoded.numbers(), Vec::<u64>::new());

    inode.remote_manifest = list(DECODED_LIST_CHUNKS_MIN);
    put(&inode);
    let read = || store.get_inode(20).unwrap().unwrap();
    let lists = [read(), read()].map(|inode| inode.remote_manifest.unwrap());
    assert!(Arc::ptr_eq(&lists[0], &lists[1]));
    assert_eq!(store.decoded.numbers(), [20]);
    // The same list in another version of the inode.
    inode.size = 9;
    put(&inode);
    assert_eq!(read(), inode);

    store.lock();
    assert_eq!(store.decoded.numbers(), Vec::<u64>::new());
    store.get_inode(20).unwrap_err();
    assert_eq!(store.decoded.numbers(), Vec::<u64>::new());
    drop(store);
    assert_eq!(reopen(dir.path()).get_inode(20).unwrap(), Some(inode));
}

#[test]
fn reopening_removes_what_no_inode_uses() {
    let (dir, store) = store();
    put_file(&store, 20, 4);
    write(&store, 20, 0, b"used").unwrap();
    write(&store, 21, 0, b"no inode").unwrap();
    fs::write(store.upper_dir.join("left.tmp.3"), b"x").unwrap();
    store
        .put_cached_chunk(&Blake3Digest::hash(b"c"), b"c", ChunkOrigin::Read)
        .unwrap();
    assert_eq!(files_in(&store.upper_dir), 3);
    drop(store);

    let store = reopen(dir.path());
    assert_eq!(files_in(&store.upper_dir), 1);
    // A chunk with an entry saves a request.
    assert!(store.has_cached_chunk(&Blake3Digest::hash(b"c")));
    assert_eq!(store.read_upper_range(20, 0, 4, 4).unwrap(), b"used");
    assert_eq!(store.read_upper_range(21, 0, 8, 8).unwrap(), [0; 8]);
    let kept = store.get_cached_chunk(&Blake3Digest::hash(b"c")).unwrap();
    assert_eq!(kept.as_deref(), Some(&b"c"[..]));
}

#[test]
fn another_key_does_not_open_the_store_and_changes_nothing() {
    let (dir, store) = store();
    write(&store, 21, 0, b"swept only by the right key").unwrap();
    drop(store);
    let wrong = EncryptedLocalStore::open(dir.path(), [8; 32], 1024);
    assert!(matches!(wrong, Err(SpaceError::Unauthorized { .. })));
    assert_eq!(files_in(&dir.path().join("upper")), 1);
    assert_eq!(files_in(&reopen(dir.path()).upper_dir), 0);
}

#[test]
fn a_store_exists_once_its_database_has_a_root() {
    let dir = tempfile::tempdir().unwrap();
    assert!(!EncryptedLocalStore::exists(dir.path()).unwrap());
    // What a crash during the creation leaves is replaced, whatever is in it.
    fs::write(dir.path().join(DATABASE_FILE_NEW), b"unfinished").unwrap();
    assert!(!EncryptedLocalStore::exists(dir.path()).unwrap());
    let store = reopen(dir.path());
    assert!(EncryptedLocalStore::exists(dir.path()).unwrap());
    assert!(store.get_inode(ROOT_INO).unwrap().is_some());
    assert!(!dir.path().join(DATABASE_FILE_NEW).exists());
}

#[test]
fn a_locked_store_answers_nothing_until_its_own_key_returns() {
    let (_dir, store) = store();
    write(&store, 20, 0, b"edit").unwrap();
    let chunk = |byte: &[u8]| Blake3Digest::hash(byte);
    store
        .put_cached_chunk(&chunk(b"c"), b"c", ChunkOrigin::Read)
        .unwrap();
    assert!(!store.is_locked());
    store.lock();
    assert!(store.is_locked());
    assert!(store.get_inode(ROOT_INO).is_err());
    assert!(write(&store, 20, 0, b"late").is_err());
    assert!(store.read_upper_range(20, 0, 4, 4).is_err());
    assert!(store.put_meta("m", b"v").is_err());
    assert!(store.edits().is_err());

    let wrong = store.unlock(Zeroizing::new([8; 32]));
    assert!(matches!(wrong, Err(SpaceError::Unauthorized { .. })));
    assert!(store.is_locked());
    store.unlock(Zeroizing::new(KEY)).unwrap();
    assert_eq!(store.read_upper_range(20, 0, 4, 4).unwrap(), b"edit");
    assert!(store.get_cached_chunk(&chunk(b"c")).unwrap().is_some());
}

#[test]
fn a_store_whose_cache_was_closed_has_no_chunks_and_caches_again_when_it_is_opened() {
    let (dir, store) = store();
    write(&store, 20, 0, b"edit").unwrap();
    let chunk = Blake3Digest::hash(b"c");
    store
        .put_cached_chunk(&chunk, b"c", ChunkOrigin::Read)
        .unwrap();
    store.lock();
    store.close_cache().unwrap();
    store.close_cache().unwrap();
    let left: Vec<_> = fs::read_dir(store.cache_dir()).unwrap().collect();
    assert_eq!(left.len(), 1, "only the empty database: {left:?}");
    assert!(!store.has_cached_chunk(&chunk));
    drop(store);
    assert!(!dir.path().join(RESERVE_FILE).exists());

    let store = reopen(dir.path());
    assert_eq!(store.get_cached_chunk(&chunk).unwrap(), None);
    store
        .put_cached_chunk(&chunk, b"c", ChunkOrigin::Read)
        .unwrap();
    assert!(store.get_cached_chunk(&chunk).unwrap().is_some());
}
