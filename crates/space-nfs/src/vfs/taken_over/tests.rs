use super::*;
use crate::{
    crash::{steps_taken, CRASH_AT_VAR},
    flights::{ChunkHydrator, ColdReadPolicy, FetchIntent, OfflineChunkHydrator},
    limits::{STORE_BACKLOG_CHANGES_MAX, STORE_BACKLOG_EXTENTS_MAX, TAKEN_MEMORY_BYTES_MAX},
    proto::{CreateHow3, SAttr3},
    storage::{
        disk::power::{Dice, Recording},
        EditLedger, EncryptedLocalStore,
    },
    vfs::{Staged, QUARANTINE_PATH},
};
use space_core::{
    limits::{CHUNK_MAX_BYTES, FILE_BYTES_MAX, FILE_NAME_BYTES_MAX, LOCAL_EXTENT_BYTES},
    local_copy::DiskState,
    merkle::build_file_entry,
    model::{Blake3Digest, InodePayload, SpaceName, UnpublishedArea, WorkspaceName},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Cursor,
    path::Path,
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

const KEY: [u8; 32] = [7; 32];
/// Directory of the store, for the process that is to crash.
const CHILD_DIR_VAR: &str = "KLEYA_TEST_TAKE_OVER_DIR";
/// Larger than what is held in memory, and no multiple of an extent.
const LARGE: usize = 1024 * 1024 + 70_001;

fn main_ws() -> WorkspaceName {
    WorkspaceName::new("main").unwrap()
}

fn main() -> DiskTree {
    DiskTree::Workspace(main_ws())
}

fn open(dir: &Path) -> SpaceVfs {
    let store = EncryptedLocalStore::open(dir, KEY, 1 << 20).unwrap();
    open_with(store, Arc::new(OfflineChunkHydrator))
}

fn open_with(store: EncryptedLocalStore, hydrator: Arc<dyn ChunkHydrator>) -> SpaceVfs {
    let space = SpaceName::new("work").unwrap();
    let policy = ColdReadPolicy::default();
    let vfs = SpaceVfs::new(space, Arc::new(store), hydrator, policy).unwrap();
    vfs.activate_workspace_lease(&main_ws()).unwrap();
    vfs
}

fn place(vfs: &SpaceVfs, tree: &DiskTree) {
    vfs.set_disk_tree(tree, Some(TreeState::New)).unwrap();
    vfs.set_disk_tree(tree, Some(TreeState::Placed)).unwrap();
}

/// A store whose workspace and repository are placed on a disk.
fn placed() -> (tempfile::TempDir, SpaceVfs) {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    place(&vfs, &main());
    place(&vfs, &DiskTree::Repository);
    (dir, vfs)
}

/// What the disk says of a file, whose times are both `time`.
fn state(kind: DiskKind, ino: u64, size: usize, time: i64) -> DiskState {
    let at = DiskTime {
        seconds: time,
        nanos: 5,
    };
    DiskState {
        ino,
        kind,
        mode: if kind.is_dir() { 0o755 } else { 0o644 },
        size: size as u64,
        mtime: at,
        ctime: at,
    }
}

const fn noted(state: DiskState) -> Noted {
    let is_settled = false;
    Noted { state, is_settled }
}

fn dir(path: &str) -> DiskFile<'static> {
    DiskFile {
        path: path.into(),
        noted: noted(state(DiskKind::Dir, 1, 4096, 1)),
        is: OnDiskAs::Dir,
    }
}

fn link(path: &str, target: &str) -> DiskFile<'static> {
    DiskFile {
        path: path.into(),
        noted: noted(state(DiskKind::Symlink, 2, target.len(), 1)),
        is: OnDiskAs::Symlink(target.into()),
    }
}

/// A file with this content, as it is after a reading, whose times are both `time`.
fn file<'v>(
    vfs: &'v SpaceVfs,
    tree: &DiskTree,
    path: &str,
    data: &[u8],
    time: i64,
) -> DiskFile<'v> {
    let state = state(DiskKind::File, 3, data.len(), time);
    let read = vfs.read_from_disk(tree, path, &state, &mut Cursor::new(data));
    DiskFile {
        path: path.into(),
        noted: noted(state),
        is: OnDiskAs::File(read.unwrap()),
    }
}

fn store<'v>(
    vfs: &'v SpaceVfs,
    tree: DiskTree,
    files: impl IntoIterator<Item = DiskFile<'v>>,
) -> Result<TakenOver> {
    let mut change = TakeOver::new(tree);
    for file in files {
        change.store(file);
    }
    vfs.take_over(change)
}

fn put(vfs: &SpaceVfs, path: &str, data: &[u8], time: i64) -> TakenOver {
    store(vfs, main(), [file(vfs, &main(), path, data, time)]).unwrap()
}

fn remove(vfs: &SpaceVfs, tree: DiskTree, paths: &[&str]) -> Result<TakenOver> {
    let mut change = TakeOver::new(tree);
    for path in paths {
        change.remove(*path);
    }
    vfs.take_over(change)
}

fn inode(vfs: &SpaceVfs, path: &str) -> Option<StoredInode> {
    let ino = vfs.lookup_rel_path(path).unwrap()?;
    vfs.store.get_inode(ino).unwrap()
}

fn content(vfs: &SpaceVfs, inode: &StoredInode) -> Vec<u8> {
    let size = usize::try_from(inode.size).unwrap();
    let read = vfs.store.read_upper_range(inode.ino, 0, size, inode.size);
    read.unwrap()
}

/// Type, mode, content or target, and what is noted, of everything in a tree.
type Tree = BTreeMap<String, (FType3, u32, blake3::Hash, Option<Noted>)>;

fn tree(vfs: &SpaceVfs, root: &str) -> Tree {
    let mut found = Tree::new();
    let mut waiting = vec![root.to_owned()];
    while let Some(path) = waiting.pop() {
        let inode = inode(vfs, &path).unwrap();
        let data = match inode.ftype {
            FType3::Dir => {
                let names = vfs.store.get_dirents(inode.ino).unwrap();
                waiting.extend(names.into_keys().map(|name| format!("{path}/{name}")));
                Vec::new()
            }
            FType3::Lnk => inode.symlink_target.clone().unwrap().into_bytes(),
            FType3::Reg => content(vfs, &inode),
        };
        let noted = inode.on_disk.map(|on_disk| on_disk.noted);
        found.insert(path, (inode.ftype, inode.mode, blake3::hash(&data), noted));
    }
    found
}

fn is_invalid<T: std::fmt::Debug>(result: Result<T>) -> bool {
    match result {
        Err(SpaceError::Validation { reason }) => reason.contains("nothing was taken over"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn content_and_note_are_stored_together() {
    let (_dir, vfs) = placed();
    assert!(vfs.noted_files(&main()).unwrap().is_empty());
    let files = [
        dir("src"),
        file(&vfs, &main(), "src/a", b"one", 4),
        link("src/l", "a"),
    ];
    let done = store(&vfs, main(), files).unwrap();
    assert_eq!(done.edited, ["src", "src/a", "src/l"]);
    assert_eq!(done.left_out, [""; 0]);
    let a = inode(&vfs, "ws/main/src/a").unwrap();
    assert_eq!(content(&vfs, &a), b"one");
    assert_eq!(
        (a.mode, a.nlink, a.mtime_ns),
        (0o644, 1, 4_000_000_005),
        "mode and time are those of the disk"
    );
    let known = vfs.noted_files(&main()).unwrap();
    assert_eq!(
        known.keys().collect::<Vec<_>>(),
        ["src", "src/a", "src/l"],
        "nothing else was on the disk"
    );
    assert_eq!(known["src/a"], noted(state(DiskKind::File, 3, 3, 4)));
    let edits = vfs.store.edits().unwrap();
    assert!(edits.is_unflushed(&main_ws()) && edits.unpublished().is_empty());
    assert!(vfs.edit_times(&main_ws(), false).is_some());
    assert_eq!(vfs.rel_path_for(a.ino, None), "ws/main/src/a");
}

#[test]
fn a_file_that_is_only_read_again_is_no_edit() {
    let (_dir, vfs) = placed();
    let large = vec![9; LARGE];
    put(&vfs, "a", b"one", 4);
    put(&vfs, "large", &large, 4);
    store(&vfs, main(), [dir("d"), link("l", "a")]).unwrap();
    let before = vfs.store.edits().unwrap();
    vfs.begin_capture(&main_ws(), false).unwrap();
    for (path, data) in [("a", &b"one"[..]), ("large", &large)] {
        let first = inode(&vfs, &format!("ws/main/{path}")).unwrap();
        let mut again = file(&vfs, &main(), path, data, 4);
        // Another name for the file has moved its change time.
        again.noted.state.ctime.seconds = 8;
        again.noted.is_settled = true;
        let expected = again.noted;
        assert!(matches!(&again.is, OnDiskAs::File(content) if content.is_unchanged()));
        assert_eq!(store(&vfs, main(), [again]).unwrap(), TakenOver::default());
        let second = inode(&vfs, &format!("ws/main/{path}")).unwrap();
        assert_eq!(second.on_disk.unwrap().noted, expected);
        assert_eq!(
            (second.ino, second.content_ns, second.ctime_ns),
            (first.ino, first.content_ns, first.ctime_ns)
        );
    }
    let same = store(&vfs, main(), [dir("d"), link("l", "a")]).unwrap();
    assert_eq!(same, TakenOver::default());
    assert!(!vfs.is_edited_since_capture(&main_ws()).unwrap());
    assert_ne!(vfs.store.edits().unwrap(), before);

    // Another mode or modification time is an edit, and keeps the content.
    let mut other = file(&vfs, &main(), "a", b"one", 4);
    other.noted.state.mode = 0o4_755;
    assert_eq!(store(&vfs, main(), [other]).unwrap().edited, ["a"]);
    assert_eq!(inode(&vfs, "ws/main/a").unwrap().mode, 0o755);
    assert!(vfs.is_edited_since_capture(&main_ws()).unwrap());
    let mut other = dir("d");
    other.noted.state.mode = 0o700;
    assert_eq!(store(&vfs, main(), [other]).unwrap().edited, ["d"]);
    assert_eq!(put(&vfs, "a", b"one", 5).edited, ["a"]);
    let last = inode(&vfs, "ws/main/a").unwrap();
    assert_eq!((last.mtime_ns, last.size), (5_000_000_005, 3));
}

#[test]
fn a_transaction_does_all_or_nothing() {
    let (_dir, vfs) = placed();
    put(&vfs, "keep", b"one", 1);
    let before = (tree(&vfs, "ws/main"), vfs.store.edits().unwrap());
    let inodes = vfs.store.inode_numbers().unwrap();
    let mut change = TakeOver::new(main());
    change.remove("keep");
    change.store(file(&vfs, &main(), "new", &vec![1; LARGE], 1));
    change.store(file(&vfs, &main(), "missing/file", b"x", 1));
    assert!(is_invalid(vfs.take_over(change)));
    assert_eq!((tree(&vfs, "ws/main"), vfs.store.edits().unwrap()), before);
    assert_eq!(
        vfs.store.inode_numbers().unwrap(),
        inodes,
        "the content that was staged is gone"
    );
}

#[test]
fn only_a_tree_on_the_disk_is_read() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    let attempt = || store(&vfs, main(), [link("l", "a")]);
    assert!(is_invalid(attempt()));
    for (state, is_read) in [
        (Some(TreeState::New), false),
        (Some(TreeState::Placed), true),
        (Some(TreeState::Lost), true),
        (Some(TreeState::Ended), false),
        (None, false),
    ] {
        vfs.set_disk_tree(&main(), state).unwrap();
        if is_read {
            attempt().unwrap();
        } else {
            assert!(is_invalid(attempt()), "{state:?}");
            assert!(is_invalid(remove(&vfs, main(), &["l"])), "{state:?}");
        }
    }
    // The other tree has no state, whatever this one has.
    assert!(is_invalid(store(&vfs, DiskTree::Repository, [dir_git()])));
    // What was noted for the last copy does not count for the next one.
    assert!(vfs.noted_files(&main()).unwrap().is_empty());
    place(&vfs, &main());
    assert!(vfs.noted_files(&main()).unwrap().is_empty());
    assert!(is_invalid(remove(&vfs, main(), &["l"])));
    assert!(inode(&vfs, "ws/main/l").is_some());
}

fn dir_git() -> DiskFile<'static> {
    dir(".git")
}

#[test]
fn a_workspace_that_is_not_held_takes_nothing() {
    let (_dir, vfs) = placed();
    put(&vfs, "a", b"one", 1);
    let before = tree(&vfs, "ws/main");
    let is_refused = || {
        let stored = store(&vfs, main(), [file(&vfs, &main(), "a", b"two", 2)]);
        let removed = remove(&vfs, main(), &["a"]);
        let is_refused = |done| matches!(done, Err(SpaceError::Conflict { .. }));
        assert_eq!(tree(&vfs, "ws/main"), before);
        is_refused(stored) && is_refused(removed)
    };
    vfs.release_workspace_lease(&main_ws());
    assert!(is_refused());
    vfs.activate_workspace_lease(&main_ws()).unwrap();
    vfs.fence_workspace(&main_ws());
    assert!(is_refused());
    vfs.activate_workspace_lease(&main_ws()).unwrap();
    remove(&vfs, main(), &["a"]).unwrap();
    assert!(inode(&vfs, "ws/main/a").is_none());
}

#[test]
fn what_no_store_can_have_is_refused() {
    let (_dir, vfs) = placed();
    let name = |len: usize| "n".repeat(len);
    // `ws/main` are two names more.
    let deep = |names: usize| vec!["d"; names - 2].join("/");
    for depth in 3..PATH_DEPTH_MAX {
        store(&vfs, main(), [dir(&deep(depth))]).unwrap();
    }
    for (path, is_valid) in [
        (name(FILE_NAME_BYTES_MAX - 1), true),
        (name(FILE_NAME_BYTES_MAX), true),
        (name(FILE_NAME_BYTES_MAX + 1), false),
        (deep(PATH_DEPTH_MAX), true),
        (deep(PATH_DEPTH_MAX + 1), false),
        (String::new(), false),
        ("/a".into(), false),
        ("a/".into(), false),
        ("..".into(), false),
        ("d/../../x".into(), false),
        ("d/./x".into(), false),
        ("a\0b".into(), false),
        (".jj".into(), false),
        (".jj/repo".into(), false),
    ] {
        let stored = store(&vfs, main(), [link(&path, "to")]);
        if is_valid {
            assert_eq!(stored.unwrap().edited, [path]);
            continue;
        }
        assert!(is_invalid(stored), "{path}");
        assert!(is_invalid(remove(&vfs, main(), &[&path])), "{path}");
        let empty = state(DiskKind::File, 3, 0, 1);
        let read = vfs.read_from_disk(&main(), &path, &empty, &mut Cursor::new(b""));
        assert!(is_invalid(read), "{path}");
    }
    for path in ["x", ".jj", ".jj/repo"] {
        let stored = store(&vfs, DiskTree::Repository, [dir(path)]);
        assert!(is_invalid(stored), "{path}");
    }
}

#[test]
fn what_was_read_has_to_fit_what_is_noted() {
    let (_dir, vfs) = placed();
    for target in ["", "a\0b"] {
        assert!(is_invalid(store(&vfs, main(), [link("l", target)])));
    }
    for kind in [DiskKind::File, DiskKind::Symlink, DiskKind::Special] {
        let mut other = dir("d");
        other.noted.state.kind = kind;
        assert!(is_invalid(store(&vfs, main(), [other])));
    }
    // A file that became shorter while it was read is stored as it was read, but is not settled.
    for is_settled in [true, false] {
        let before = state(DiskKind::File, 3, 5, 1);
        let read = vfs.read_from_disk(&main(), "short", &before, &mut Cursor::new(b"abc"));
        let content = read.unwrap();
        assert_eq!(content.bytes_read(), 3);
        let short = DiskFile {
            path: "short".into(),
            noted: Noted {
                state: before,
                is_settled,
            },
            is: OnDiskAs::File(content),
        };
        let stored = store(&vfs, main(), [short]);
        if is_settled {
            assert!(is_invalid(stored));
        } else {
            stored.unwrap();
        }
    }
    let short = inode(&vfs, "ws/main/short").unwrap();
    assert_eq!(content(&vfs, &short), b"abc");
    assert_eq!(short.on_disk.unwrap().noted.state.size, 5);
}

#[test]
fn a_reading_ends_where_the_file_ended_when_it_began() {
    let (_dir, vfs) = placed();
    let limit = usize::try_from(TAKEN_MEMORY_BYTES_MAX).unwrap();
    for size in [0, 1, limit - 1, limit, limit + 1, LARGE] {
        let data: Vec<u8> = (0..size)
            .map(|at| (at / 7 % 251).to_le_bytes()[0])
            .collect();
        let mut grown = data.clone();
        grown.extend([1; 100]);
        let before = state(DiskKind::File, 3, size, 1);
        let read = vfs.read_from_disk(&main(), "a", &before, &mut Cursor::new(&grown));
        let read = read.unwrap();
        assert_eq!(read.bytes_read(), size as u64);
        assert_eq!(matches!(read.held, Held::Staged(_)), size > limit, "{size}");
        assert_eq!(
            read.memory_bytes(),
            if size > limit { 0 } else { size as u64 }
        );
        let taken = DiskFile {
            path: "a".into(),
            noted: noted(before),
            is: OnDiskAs::File(read),
        };
        store(&vfs, main(), [taken]).unwrap();
        assert!(content(&vfs, &inode(&vfs, "ws/main/a").unwrap()) == data);
    }
    let mut endless = state(DiskKind::File, 3, 0, 1);
    endless.size = FILE_BYTES_MAX + 1;
    let read = vfs.read_from_disk(&main(), "a", &endless, &mut Cursor::new(b""));
    assert!(matches!(read, Err(SpaceError::PayloadTooLarge { .. })));
    endless.size = FILE_BYTES_MAX;
    let read = vfs.read_from_disk(&main(), "a", &endless, &mut Cursor::new(b"end"));
    assert_eq!(read.unwrap().bytes_read(), 3);
}

#[test]
fn a_batch_is_full_at_its_limits() {
    let (_dir, vfs) = placed();
    let mut change = TakeOver::new(main());
    assert!(change.is_empty() && !change.is_full());
    for number in 1..=TAKEN_BATCH_FILES + 1 {
        if number % 2 == 0 {
            change.remove("a");
        } else {
            change.store(dir("d"));
        }
        assert!(!change.is_empty());
        assert_eq!(change.is_full(), number >= TAKEN_BATCH_FILES, "{number}");
    }
    let limit = usize::try_from(TAKEN_BATCH_BYTES).unwrap();
    let piece = usize::try_from(TAKEN_MEMORY_BYTES_MAX).unwrap();
    for total in [limit - 1, limit, limit + 1] {
        let mut change = TakeOver::new(main());
        let mut left = total;
        while left > 0 {
            let len = left.min(piece);
            change.store(file(&vfs, &main(), "a", &vec![1; len], 1));
            left -= len;
        }
        assert_eq!(change.is_full(), total >= limit, "{total}");
    }
}

#[test]
fn a_name_goes_only_if_the_disk_had_it() {
    let (_dir, vfs) = placed();
    // As from a mount: neither of them was ever written to the disk.
    let change = |change: &mut SharedChange<'_>| {
        change.put("ws/main/old", Staged::local(0o644, b"old".to_vec()))?;
        change.put(
            "ws/main/d/target/x",
            Staged::local(0o644, b"built".to_vec()),
        )?;
        change.put("ws/main/e/file", Staged::local(0o644, b"kept".to_vec()))?;
        Ok(Some(()))
    };
    vfs.change_shared(change).unwrap();
    assert!(is_invalid(remove(&vfs, main(), &["old"])));
    assert!(is_invalid(remove(&vfs, main(), &["d"])));
    store(&vfs, main(), [dir("d"), dir("e")]).unwrap();
    assert!(is_invalid(remove(&vfs, main(), &["e"])));
    assert!(is_invalid(store(&vfs, main(), [link("e", "to")])));
    assert!(inode(&vfs, "ws/main/e/file").is_some());
    // Ignored files leave only with the directory that led to them.
    assert_eq!(remove(&vfs, main(), &["d"]).unwrap().edited, ["d"]);
    assert!(inode(&vfs, "ws/main/d").is_none());
    // A name that is gone already is no error.
    assert_eq!(
        remove(&vfs, main(), &["d", "d/x"]).unwrap(),
        TakenOver::default()
    );
}

/// A mount hides attribute files from Git, so those that are only in the store are not on the disk
/// either. Whatever else is in a directory keeps it.
#[tokio::test]
async fn only_attribute_files_that_git_must_not_see_go_with_their_directory() {
    const ATTRIBUTES: &[u8] = &[0, 5, 0x16, 7, 0, 2, 0, 0];
    // The directory, the content of `._x` in it, whether it is on the disk, and whether it goes.
    let cases = [
        ("clone/.git/refs", ATTRIBUTES, false, true),
        ("clone/.git/refs", ATTRIBUTES, true, false),
        ("clone/.git/refs", b"mine", false, false),
        ("clone/refs", ATTRIBUTES, false, false),
    ];
    for case @ (path, data, is_on_disk, goes) in cases {
        let (_dir, vfs) = placed();
        let dirs = ["clone", "clone/.git", path];
        store(&vfs, main(), dirs.map(dir)).unwrap();
        let name = format!("{path}/._x");
        if is_on_disk {
            put(&vfs, &name, data, 2);
        } else {
            let parent = vfs.lookup_rel_path(&format!("ws/main/{path}"));
            let how = CreateHow3::Unchecked(SAttr3::default());
            let made = vfs.create(parent.unwrap().unwrap(), "._x", how).await;
            vfs.write(made.unwrap().ino, 0, data).await.unwrap();
        }
        let removed = remove(&vfs, main(), &[path]);
        assert_eq!(removed.is_ok(), goes, "{case:?}: {removed:?}");
        assert!(goes || is_invalid(removed), "{case:?}");
        let left = inode(&vfs, &format!("ws/main/{name}"));
        assert_eq!(left.is_none(), goes, "{case:?}");
    }
}

/// Git deletes `refs/remotes` with the last ref in it. That is no order to delete the refs that the
/// daemon has put into the store since.
#[test]
fn a_directory_that_has_only_refs_of_the_daemon_stays() {
    let (_dir, vfs) = placed();
    let repository = DiskTree::Repository;
    let dirs = || [".git", ".git/refs", ".git/refs/remotes"].map(dir);
    store(&vfs, repository.clone(), dirs()).unwrap();
    let put = |name: &str| {
        let path = format!("repo/.git/refs/remotes/{name}");
        let change = |change: &mut SharedChange<'_>| {
            change.put(&path, Staged::local(0o644, b"1".to_vec()))?;
            Ok(Some(()))
        };
        vfs.change_shared(change).unwrap();
    };
    put("space/a/main");
    put("space-shared/main");
    let remove = || remove(&vfs, repository.clone(), &[".git/refs/remotes"]);
    remove().unwrap();
    let there = inode(&vfs, "repo/.git/refs/remotes").unwrap();
    // It is not on the disk any more, so no pass misses it there.
    assert_eq!(there.on_disk, None);
    for name in ["space/a/main", "space-shared/main"] {
        let path = format!("repo/.git/refs/remotes/{name}");
        assert!(inode(&vfs, &path).is_some(), "{name}");
    }
    assert!(is_invalid(remove()));

    // With something else in it, the store and the disk differ.
    store(&vfs, repository.clone(), dirs()).unwrap();
    put("origin/main");
    assert!(is_invalid(remove()));
}

/// `git gc` deletes a directory of objects once it has packed them. One from elsewhere can be in the
/// store by then that is not on the disk yet.
#[test]
fn a_directory_stays_for_the_object_that_was_not_on_the_disk_yet() {
    let (_dir, vfs) = placed();
    let repository = DiskTree::Repository;
    let ab = ".git/objects/ab";
    let object = |end: &str| format!("{ab}/{}", end.repeat(38));
    let dirs = || [".git", ".git/objects", ab].map(dir);
    store(&vfs, repository.clone(), dirs()).unwrap();
    let packed = file(&vfs, &repository, &object("1"), b"packed", 1);
    store(&vfs, repository.clone(), [packed]).unwrap();
    let waiting = format!("repo/{}", object("2"));
    vfs.change_shared(|change| {
        change.put(&waiting, Staged::local(0o444, b"waits".to_vec()))?;
        Ok(Some(()))
    })
    .unwrap();
    // The packed one was on the disk and is not deleted there.
    assert!(is_invalid(remove(&vfs, repository.clone(), &[ab])));
    let packed = object("1");
    let removed = remove(&vfs, repository.clone(), &[&packed, ab]).unwrap();
    assert_eq!(removed.edited, [packed]);
    let there = inode(&vfs, &format!("repo/{ab}")).unwrap();
    assert_eq!(there.on_disk, None);
    assert!(inode(&vfs, &waiting).is_some());
    let missing = vfs.objects_not_on_disk().unwrap();
    let missing: Vec<_> = missing.iter().map(|file| file.path.as_str()).collect();
    assert_eq!(missing, [ab, &object("2")]);
}

#[test]
fn a_pack_that_git_got_from_the_daemon_is_that_of_another_host() {
    let (_dir, vfs) = placed();
    let repository = DiskTree::Repository;
    let dirs = [".git", ".git/objects", ".git/objects/pack"].map(dir);
    store(&vfs, repository.clone(), dirs).unwrap();
    let (theirs, own) = ("1".repeat(40), "2".repeat(40));
    vfs.expect_pack(&theirs);
    for (id, expected) in [(theirs, Some(Contributed::Unneeded)), (own, None)] {
        let path = format!(".git/objects/pack/pack-{id}.pack");
        let pack = file(&vfs, &repository, &path, b"pack", 1);
        store(&vfs, repository.clone(), [pack]).unwrap();
        let stored = inode(&vfs, &format!("repo/{path}")).unwrap();
        assert_eq!(stored.contributed, expected);
    }
}

/// Git renews the time of an object that it would have written again.
#[test]
fn another_time_of_an_object_is_no_edit() {
    let (_dir, vfs) = placed();
    let repository = DiskTree::Repository;
    let dirs = [".git", ".git/objects", ".git/objects/11", ".git/refs"].map(dir);
    store(&vfs, repository.clone(), dirs).unwrap();
    let object = format!(".git/objects/11/{}", "1".repeat(38));
    for (path, is_edit) in [(object.as_str(), false), (".git/refs/x", true)] {
        let again = |time| file(&vfs, &repository, path, b"content", time);
        let first = store(&vfs, repository.clone(), [again(1)]).unwrap();
        assert_eq!(first.edited, [path]);
        let edited = store(&vfs, repository.clone(), [again(2)]).unwrap().edited;
        assert_eq!(!edited.is_empty(), is_edit, "{path}");
        let stored = inode(&vfs, &format!("repo/{path}")).unwrap();
        assert_eq!(stored.mtime_ns, 2_000_000_005);
        assert_eq!(stored.on_disk.unwrap().noted.state.mtime.seconds, 2);
    }
}

#[test]
fn a_directory_and_a_file_are_exchanged_in_one_transaction() {
    let (_dir, vfs) = placed();
    store(&vfs, main(), [dir("d"), link("d/l", "x")]).unwrap();
    put(&vfs, "d/f", b"one", 1);
    let mut change = TakeOver::new(main());
    change.remove("d/l");
    change.remove("d/f");
    change.store(file(&vfs, &main(), "d", b"now a file", 2));
    assert_eq!(vfs.take_over(change).unwrap().edited, ["d/l", "d/f", "d"]);
    let d = inode(&vfs, "ws/main/d").unwrap();
    assert_eq!(
        (d.ftype, content(&vfs, &d)),
        (FType3::Reg, b"now a file".to_vec())
    );
    assert_eq!(inode(&vfs, "ws/main").unwrap().nlink, 2);
    let back = [dir("d"), file(&vfs, &main(), "d/f", b"two", 3)];
    assert_eq!(store(&vfs, main(), back).unwrap().edited, ["d", "d/f"]);
    assert_eq!(inode(&vfs, "ws/main").unwrap().nlink, 3);
    let expected: BTreeSet<String> = ["d", "d/f"].map(String::from).into();
    let known = vfs.noted_files(&main()).unwrap();
    assert_eq!(known.into_keys().collect::<BTreeSet<_>>(), expected);
}

#[test]
fn the_state_of_git_does_not_fail_for_a_foreign_worktree() {
    let (_dir, vfs) = placed();
    let repo = || DiskTree::Repository;
    let head = |workspace: &str| format!(".git/worktrees/{workspace}/HEAD");
    let mut files = vec![dir(".git"), dir(".git/worktrees")];
    for workspace in ["main", "other"] {
        files.push(dir(&format!(".git/worktrees/{workspace}")));
        files.push(file(&vfs, &repo(), &head(workspace), b"ref: x\n", 1));
    }
    files.push(file(&vfs, &repo(), ".git/HEAD", b"ref: y\n", 1));
    let done = store(&vfs, repo(), files).unwrap();
    let left_out = [".git/worktrees/other".to_owned(), head("other")];
    assert_eq!(done.left_out, left_out);
    assert_eq!(
        done.edited,
        [".git/worktrees/main", &head("main"), ".git/HEAD"]
    );
    assert!(inode(&vfs, "repo/.git/worktrees/other").is_none());
    let edits = vfs.store.edits().unwrap();
    assert!(edits.is_unflushed(&main_ws()));
    assert_eq!(vfs.repository_changes(), 1);

    let known = vfs.noted_files(&repo()).unwrap();
    assert!(known.contains_key(".git/worktrees") && !known.contains_key(&head("other")));
    // Git removes the directory with its last worktree. The store always has it.
    let gone = remove(&vfs, repo(), &[".git/worktrees"]).unwrap();
    assert_eq!(gone.left_out, [".git/worktrees"]);
    let link = link(".git/worktrees", "x");
    assert_eq!(store(&vfs, repo(), [link]).unwrap().left_out.len(), 1);
    vfs.fence_workspace(&main_ws());
    let gone = remove(&vfs, repo(), &[&head("main")]).unwrap();
    assert_eq!(gone.left_out, [head("main")]);
    let branch = file(&vfs, &repo(), ".git/refs/heads/a", b"1\n", 1);
    let done = store(&vfs, repo(), [branch]).unwrap();
    assert_eq!(done.edited, [".git/refs/heads/a"]);
    let areas = vfs.store.edits().unwrap().unpublished();
    assert_eq!(areas, [UnpublishedArea::Repo].into());
}

/// On the mount only macOS can put a file there. One on the disk is no reason to take nothing over.
#[test]
fn the_state_of_git_does_not_fail_for_a_file_beside_the_worktrees() {
    let (_dir, vfs) = placed();
    let repo = || DiskTree::Repository;
    let beside = [".git/worktrees/._mine", ".git/worktrees/._main"];
    let files = [
        dir(".git"),
        dir(".git/worktrees"),
        file(&vfs, &repo(), beside[0], b"mine", 1),
        file(&vfs, &repo(), beside[1], &[0, 5, 0x16, 7], 1),
        file(&vfs, &repo(), ".git/HEAD", b"ref: y\n", 1),
    ];
    let done = store(&vfs, repo(), files).unwrap();
    assert_eq!(done.left_out, beside);
    assert_eq!(done.edited, [".git/HEAD"]);
}

#[test]
fn links_between_a_worktree_and_the_repository_do_not_name_the_host() {
    let (_dir, vfs) = placed();
    vfs.set_mount_root(Some("/home/me/space/work".into()));
    let text = b"gitdir: /home/me/space/work/repo/.git/worktrees/main\n";
    put(&vfs, ".git", text, 1);
    let stored = inode(&vfs, "ws/main/.git").unwrap();
    let relative = b"gitdir: ../../repo/.git/worktrees/main\n";
    assert_eq!(content(&vfs, &stored), relative);
    let known = vfs.noted_files(&main()).unwrap();
    assert_eq!(known[".git"].state.size, text.len() as u64);
    // The disk has another text, but it says the same.
    assert_eq!(put(&vfs, ".git", text, 1), TakenOver::default());
    assert_eq!(put(&vfs, ".git", relative, 1), TakenOver::default());
}

/// Put `data` into the workspace as a snapshot stores it, and return the file.
fn put_remote(vfs: &SpaceVfs, path: &str, data: &[u8]) {
    let built = build_file_entry("f", 0o644, 1_000_000_005, data).unwrap();
    let manifest = built.manifest.map(|named| named.1);
    let staged = Staged::file(0o644, data.len() as u64, built.entry.payload, manifest);
    let staged = staged.unwrap().with_mtime(1_000_000_005);
    let change = |change: &mut SharedChange<'_>| {
        change.put(&format!("ws/main/{path}"), staged)?;
        Ok(Some(()))
    };
    vfs.change_shared(change).unwrap();
}

/// The chunks are nowhere to be had here, so nothing but their digests can be compared.
#[test]
fn content_that_is_only_in_the_bucket_is_compared_by_its_digests() {
    let (_dir, vfs) = placed();
    for size in [1, 1_024, 1_025, 65_536, 65_537, 700_000, LARGE] {
        let data: Vec<u8> = (0..size)
            .map(|at| blake3::hash(&(at / 32).to_le_bytes()).as_bytes()[at % 32])
            .collect();
        put_remote(&vfs, "f", &data);
        assert!(inode(&vfs, "ws/main/f").unwrap().is_remote());
        assert_eq!(put(&vfs, "f", &data, 1), TakenOver::default(), "{size}");
        assert!(inode(&vfs, "ws/main/f").unwrap().is_remote());
        for at in [0, size / 2, size - 1] {
            let mut other = data.clone();
            other[at] ^= 1;
            put_remote(&vfs, "f", &data);
            assert_eq!(put(&vfs, "f", &other, 1).edited, ["f"], "{at} of {size}");
            let now = inode(&vfs, "ws/main/f").unwrap();
            assert!(now.has_extents && now.remote_payload.is_none());
            assert!(content(&vfs, &now) == other);
        }
    }
}

#[test]
fn chunks_have_to_make_up_the_whole_file() {
    let data = vec![3; CHUNK_MAX_BYTES + 1];
    let digest = |len: usize| {
        (
            space_core::model::Blake3Digest::hash(&data[..len]),
            len as u64,
        )
    };
    let has = |size: usize, lens: &[usize]| {
        let chunks = lens.iter().map(|len| digest(*len));
        content::has_chunks(&mut Cursor::new(&data), size as u64, chunks).unwrap()
    };
    assert!(has(0, &[]) && has(5, &[2, 3]));
    assert!(!has(5, &[]) && !has(5, &[2]) && !has(5, &[2, 4]));
    for (len, is_valid) in [
        (CHUNK_MAX_BYTES - 1, true),
        (CHUNK_MAX_BYTES, true),
        (CHUNK_MAX_BYTES + 1, false),
    ] {
        assert_eq!(has(len, &[len]), is_valid, "{len}");
    }
    let short = content::has_chunks(&mut Cursor::new(&data[..4]), 5, [digest(5)].into_iter());
    assert!(!short.unwrap());
}

#[test]
fn content_that_changes_in_the_store_meanwhile_is_not_called_the_same() {
    let (_dir, vfs) = placed();
    put(&vfs, "a", b"one", 1);
    let again = file(&vfs, &main(), "a", b"one", 2);
    put(&vfs, "a", b"two", 3);
    let refused = store(&vfs, main(), [again]);
    assert!(matches!(refused, Err(SpaceError::Conflict { .. })));
    let now = inode(&vfs, "ws/main/a").unwrap();
    assert_eq!(content(&vfs, &now), b"two");

    // An extent that is damaged is replaced by what the disk has.
    let extents = std::fs::read_dir(vfs.store.upper_dir()).unwrap();
    for extent in extents {
        std::fs::write(extent.unwrap().path(), b"damaged").unwrap();
    }
    assert_eq!(put(&vfs, "a", b"two", 3).edited, ["a"]);
    let now = inode(&vfs, "ws/main/a").unwrap();
    assert_eq!(content(&vfs, &now), b"two");
}

/// The inode stays the same one then, and only the time of its content tells.
#[tokio::test]
async fn content_that_is_written_in_place_meanwhile_is_not_called_the_same() {
    let (_dir, vfs) = placed();
    let large = vec![4; LARGE];
    for old in [b"one".as_slice(), &large] {
        put(&vfs, "a", old, 1);
        let again = file(&vfs, &main(), "a", old, 2);
        assert!(matches!(&again.is, OnDiskAs::File(content) if content.is_unchanged()));
        let ino = inode(&vfs, "ws/main/a").unwrap().ino;
        vfs.write(ino, 0, b"two").await.unwrap();
        let refused = store(&vfs, main(), [again]);
        assert!(matches!(refused, Err(SpaceError::Conflict { .. })));
        let now = inode(&vfs, "ws/main/a").unwrap();
        assert_eq!((now.ino, now.size), (ino, old.len() as u64));
        assert!(content(&vfs, &now).starts_with(b"two"));
        assert_eq!(now.on_disk.unwrap().noted.state.mtime.seconds, 1);
    }
}

/// Two names of one file of the size `size`, as a mount leaves them.
fn linked(vfs: &SpaceVfs, data: &[u8]) -> StoredInode {
    let change = |change: &mut SharedChange<'_>| {
        change.remove("ws/main/a")?;
        change.remove("ws/main/b")?;
        change.put("ws/main/a", Staged::local(0o644, data.to_vec()))?;
        Ok(Some(()))
    };
    vfs.change_shared(change).unwrap();
    let a = inode(vfs, "ws/main/a").unwrap();
    let dir = vfs.lookup_rel_path("ws/main").unwrap().unwrap();
    vfs.link(a.ino, dir, "b").unwrap();
    inode(vfs, "ws/main/a").unwrap()
}

#[test]
fn each_name_of_a_hard_link_becomes_a_file_of_its_own() {
    let (_dir, vfs) = placed();
    let data: Vec<u8> = (0..3 * LOCAL_EXTENT_BYTES + 9)
        .map(|at| (at % 253).to_le_bytes()[0])
        .collect();
    let written = |path: &str, linked: &StoredInode, ino| WrittenFile {
        path: path.into(),
        ino: linked.ino,
        content_ns: linked.content_ns,
        noted: noted(state(DiskKind::File, ino, data.len(), 1)),
    };
    let both = linked(&vfs, &data);
    assert_eq!(both.nlink, 2);
    let files = [written("a", &both, 3), written("b", &both, 4)];
    vfs.note_written(&main(), &files).unwrap();
    let [a, b] = ["ws/main/a", "ws/main/b"].map(|path| inode(&vfs, path).unwrap());
    assert!(a.ino != b.ino && a.nlink == 1 && b.nlink == 1);
    assert!(content(&vfs, &a) == data && content(&vfs, &b) == data);
    let known = vfs.noted_files(&main()).unwrap();
    assert_eq!((known["a"].state.ino, known["b"].state.ino), (3, 4));

    // A change of one name leaves the other alone, whether or not it is one of the content.
    for (new, time) in [(b"new".as_slice(), 2), (&data, 2)] {
        linked(&vfs, &data);
        assert_eq!(put(&vfs, "a", new, time).edited, ["a"]);
        let [a, b] = ["ws/main/a", "ws/main/b"].map(|path| inode(&vfs, path).unwrap());
        assert!(a.ino != b.ino && b.nlink == 1 && a.nlink == 1);
        assert!(content(&vfs, &a) == new && content(&vfs, &b) == data);
        assert_eq!(a.mtime_ns, 2_000_000_005);
        assert!(b.on_disk.is_none() && b.mtime_ns != a.mtime_ns);
        assert_eq!(vfs.rel_path_for(b.ino, None), "ws/main/b");
        assert_eq!(vfs.names_of(a.ino), ["ws/main/a"]);
    }
    linked(&vfs, &data);
    let both = inode(&vfs, "ws/main/a").unwrap();
    vfs.note_written(&main(), &[written("a", &both, 3)])
        .unwrap();
    remove(&vfs, main(), &["a"]).unwrap();
    assert!(content(&vfs, &inode(&vfs, "ws/main/b").unwrap()) == data);
}

#[test]
fn only_what_the_store_still_has_is_noted_as_written() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = open(dir.path());
    let change = |change: &mut SharedChange<'_>| {
        change.put("ws/main/a", Staged::local(0o644, b"one".to_vec()))?;
        change.put("ws/main/d/l", Staged::symlink(0o777, "to".into())?)?;
        Ok(Some(()))
    };
    vfs.change_shared(change).unwrap();
    let written = |path: &str, kind, size| {
        let inode = inode(&vfs, &format!("ws/main/{path}")).unwrap();
        WrittenFile {
            path: path.into(),
            ino: inode.ino,
            content_ns: inode.content_ns,
            noted: noted(state(kind, 3, size, 1)),
        }
    };
    let all = [
        written("a", DiskKind::File, 3),
        written("d", DiskKind::Dir, 4096),
        written("d/l", DiskKind::Symlink, 2),
    ];
    assert!(is_invalid(vfs.note_written(&main(), &all)));
    vfs.set_disk_tree(&main(), Some(TreeState::New)).unwrap();
    for wrong in [
        written("a", DiskKind::File, 2),
        written("a", DiskKind::Symlink, 3),
        written("d", DiskKind::Special, 0),
    ] {
        let batch = [all[1].clone(), wrong];
        assert!(is_invalid(vfs.note_written(&main(), &batch)));
    }
    // The same file, of the same size, with content from before a write.
    let mut older = all[0].clone();
    older.content_ns -= 1;
    let refused = vfs.note_written(&main(), &[all[1].clone(), older]);
    assert!(matches!(refused, Err(SpaceError::Conflict { .. })));
    assert!(vfs.noted_files(&main()).unwrap().is_empty());
    vfs.note_written(&main(), &all).unwrap();
    assert_eq!(vfs.noted_files(&main()).unwrap().len(), 3);
    assert_eq!(vfs.store.edits().unwrap(), EditLedger::default());

    vfs.set_disk_tree(&main(), Some(TreeState::Placed)).unwrap();
    put(&vfs, "a", b"two", 2);
    for tree_state in [TreeState::Placed, TreeState::Ended] {
        if tree_state == TreeState::Ended {
            vfs.set_disk_tree(&main(), Some(tree_state)).unwrap();
            assert!(is_invalid(vfs.note_written(&main(), &all[1..])));
        }
        let old = vfs.note_written(&main(), &all[..1]);
        assert!(old.is_err(), "the store has something newer");
    }
    let known = vfs.noted_files(&main()).unwrap();
    assert_eq!(known["a"].state.mtime.seconds, 2);
}

/// A snapshot that was begun reads what was there then, whatever a pass stores meanwhile.
#[test]
fn a_flush_that_has_begun_is_not_disturbed() {
    let (_dir, vfs) = placed();
    let old = vec![1; 200_000];
    put(&vfs, "a", &old, 1);
    let before = inode(&vfs, "ws/main/a").unwrap();
    let capture = vfs.begin_capture(&main_ws(), false).unwrap();
    let extents = capture.view.extents(before.ino).unwrap();
    put(&vfs, "a", &vec![2; 200_000], 2);
    remove(&vfs, main(), &["a"]).unwrap();
    vfs.store.sync().unwrap();
    let read = vfs.store.read_extents(before.ino, &extents, 0, old.len());
    assert_eq!(read.unwrap(), Some(old));
    assert!(vfs.is_edited_since_capture(&main_ws()).unwrap());
    // What it has stored is not taken for the content of the new file.
    let flushed = crate::FlushedFile {
        ino: before.ino,
        content_ns: before.content_ns,
        payload: InodePayload::Inline {
            data_b64: String::new(),
        },
        manifest: None,
    };
    put(&vfs, "a", b"new", 3);
    vfs.record_flushed(&[flushed]).unwrap();
    assert!(inode(&vfs, "ws/main/a").unwrap().remote_payload.is_none());
}

#[test]
fn content_that_gets_no_name_is_deleted() {
    let (_dir, vfs) = placed();
    let before = vfs.store.inode_numbers().unwrap();
    let extents = || std::fs::read_dir(vfs.store.upper_dir()).unwrap().count();
    let large = vec![1; LARGE];
    let read = file(&vfs, &main(), "a", &large, 1);
    assert_eq!(vfs.store.inode_numbers().unwrap().len(), before.len() + 1);
    assert!(extents() > 0);
    drop(read);
    vfs.store.sync().unwrap();
    assert_eq!((vfs.store.inode_numbers().unwrap(), extents()), (before, 0));
    // One for a worktree that is left out has none either.
    let path = ".git/worktrees/other/index";
    let index = file(&vfs, &DiskTree::Repository, path, &large, 1);
    let done = store(&vfs, DiskTree::Repository, [index]).unwrap();
    assert_eq!(done.left_out, [path]);
    vfs.store.sync().unwrap();
    assert_eq!(extents(), 0);
    put(&vfs, "a", &large, 1);
    vfs.store.sync().unwrap();
    assert_eq!(extents(), LARGE.div_ceil(LOCAL_EXTENT_BYTES));
}

/// Another program fills the volume until the space of a flushed file is asked for.
struct FullUntilAsked(Arc<AtomicBool>);

#[async_trait::async_trait]
impl ChunkHydrator for FullUntilAsked {
    async fn fetch_chunk(&self, _: &Blake3Digest, _: &FetchIntent) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }

    fn can_find(&self, _: &Blake3Digest) -> bool {
        self.0.store(false, Ordering::SeqCst);
        true
    }
}

/// So much waits for the disk that the next piece has to wait, too, and there is no room for that.
/// The piece must not be stored a second time once there is.
#[test]
fn a_piece_that_waits_for_a_full_disk_is_stored_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = EncryptedLocalStore::open(dir.path(), KEY, 1 << 20).unwrap();
    let is_full = store.has_no_room_for_sync();
    let vfs = open_with(store, Arc::new(FullUntilAsked(Arc::clone(&is_full))));
    place(&vfs, &main());
    let old = vec![5; LOCAL_EXTENT_BYTES];
    put(&vfs, "flushed", &old, 1);
    let flushed = inode(&vfs, "ws/main/flushed").unwrap();
    let built = build_file_entry("f", 0o644, 0, &old).unwrap();
    let digest = Blake3Digest::hash(&old);
    vfs.carry_chunks(&main_ws(), Arc::new([digest].into()));
    vfs.record_flushed(&[crate::FlushedFile {
        ino: flushed.ino,
        content_ns: flushed.content_ns,
        payload: built.entry.payload,
        manifest: None,
    }])
    .unwrap();
    vfs.store.sync().unwrap();

    is_full.store(true, Ordering::SeqCst);
    let len = (STORE_BACKLOG_EXTENTS_MAX + 9) * LOCAL_EXTENT_BYTES;
    let data: Vec<u8> = (0..len / 4)
        .flat_map(|at| u32::try_from(at).unwrap().to_le_bytes())
        .collect();
    put(&vfs, "large", &data, 1);
    assert!(!is_full.load(Ordering::SeqCst), "the volume was never full");
    let large = inode(&vfs, "ws/main/large").unwrap();
    assert_eq!(large.size, len as u64);
    assert!(content(&vfs, &large) == data);
}

/// A pass that is told of a failure takes the store for unchanged.
#[test]
fn a_disk_that_is_far_behind_and_full_fails_a_change_before_it_is_made() {
    let (_dir, vfs) = placed();
    put(&vfs, "a", b"one", 1);
    let a = inode(&vfs, "ws/main/a").unwrap();
    vfs.store.sync().unwrap();
    let is_full = vfs.store.has_no_room_for_sync();
    is_full.store(true, Ordering::SeqCst);
    for number in 0..STORE_BACKLOG_CHANGES_MAX - 1 {
        let value = number.to_le_bytes();
        let mut tx = vfs.store.begin(Room::Free).unwrap();
        tx.put_meta("other", &value).unwrap();
        tx.commit_unsynced().unwrap();
    }
    // The last one that need not wait.
    put(&vfs, "a", b"two", 2);
    let before = (tree(&vfs, "ws/main"), vfs.store.edits().unwrap());
    let written = WrittenFile {
        path: "a".into(),
        ino: inode(&vfs, "ws/main/a").unwrap().ino,
        content_ns: inode(&vfs, "ws/main/a").unwrap().content_ns,
        noted: noted(state(DiskKind::File, 8, 3, 8)),
    };
    assert_ne!(written.ino, a.ino);
    for refused in [
        store(&vfs, main(), [file(&vfs, &main(), "a", b"three", 3)]).map(drop),
        remove(&vfs, main(), &["a"]).map(drop),
        vfs.note_written(&main(), std::slice::from_ref(&written)),
    ] {
        assert!(crate::is_out_of_space(&refused.unwrap_err()));
        let after = (tree(&vfs, "ws/main"), vfs.store.edits().unwrap());
        assert_eq!(after, before);
    }
    is_full.store(false, Ordering::SeqCst);
    vfs.note_written(&main(), &[written]).unwrap();
    assert_eq!(remove(&vfs, main(), &["a"]).unwrap().edited, ["a"]);
}

#[test]
fn a_time_before_1970_is_the_first_one() {
    let at = |seconds, nanos| super::nanos(DiskTime { seconds, nanos });
    assert_eq!(at(0, 7), 7);
    assert_eq!(at(3, 7), 3_000_000_007);
    assert_eq!(at(-1, 999_999_999), 0);
    assert_eq!(at(i64::MAX, 7), u64::MAX);
}

/// The transactions of a pass, one for each number.
fn step(vfs: &SpaceVfs, number: usize) -> bool {
    let repo = DiskTree::Repository;
    let data = |byte: u8, len: usize| vec![byte; len];
    let mut change = TakeOver::new(if number == 4 { repo.clone() } else { main() });
    match number {
        0 => {
            for file in [
                dir("d"),
                file(vfs, &main(), "d/a", b"one", 1),
                file(vfs, &main(), "d/b", &data(1, 100_000), 1),
            ] {
                change.store(file);
            }
        }
        1 => change.store(file(vfs, &main(), "large", &data(2, LARGE), 1)),
        // A file that was written to.
        2 => change.store(file(vfs, &main(), "d/a", &data(3, 70_000), 2)),
        3 => change.store(file(vfs, &main(), "large", &data(4, LARGE), 2)),
        4 => {
            for (path, text) in [(".git/HEAD", "ref: x\n"), (".git/refs/heads/x", "1\n")] {
                change.store(file(vfs, &repo, path, text.as_bytes(), 1));
            }
        }
        // A directory has become a file.
        5 => {
            change.remove("d/b");
            change.remove("d/a");
            change.store(file(vfs, &main(), "d", &data(5, 80_000), 3));
        }
        6 => change.remove("large"),
        _ => return false,
    }
    vfs.take_over(change).unwrap();
    true
}

const STEPS: usize = 7;

fn whole(vfs: &SpaceVfs) -> (Tree, Tree) {
    (tree(vfs, "ws/main"), tree(vfs, "repo/.git"))
}

/// Runs in a process of its own. Does nothing in an ordinary test run.
#[test]
fn crash_child() {
    let Ok(dir) = std::env::var(CHILD_DIR_VAR) else {
        return;
    };
    let dir = Path::new(&dir);
    let vfs = open(dir);
    place(&vfs, &main());
    place(&vfs, &DiskTree::Repository);
    std::fs::write(dir.join("placed"), "").unwrap();
    for number in 0..STEPS {
        assert!(step(&vfs, number));
        // Only some passes wait for the disk.
        if number % 3 == 2 {
            vfs.store.sync().unwrap();
            std::fs::write(dir.join("synced"), (number + 1).to_string()).unwrap();
        }
    }
    std::fs::write(dir.join("steps"), steps_taken().to_string()).unwrap();
}

fn run_child(dir: &Path, crash_at: u64) -> bool {
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "vfs::taken_over::tests::crash_child"])
        .env(CHILD_DIR_VAR, dir)
        .env(CRASH_AT_VAR, crash_at.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    child.unwrap().success()
}

fn number_in(file: &Path) -> usize {
    std::fs::read_to_string(file).map_or(0, |text| text.parse().unwrap())
}

/// A daemon that is killed at any step leaves the store as one of its transactions has left it,
/// content together with notes, and the next one goes on from there.
#[test]
fn a_crash_leaves_no_file_that_only_seems_to_be_stored() {
    let (_dir, model) = placed();
    let mut states = vec![whole(&model)];
    for number in 0..STEPS {
        assert!(step(&model, number));
        states.push(whole(&model));
    }
    assert!(!step(&model, STEPS));
    let all = tempfile::tempdir().unwrap();
    assert!(run_child(all.path(), 0));
    let steps = number_in(&all.path().join("steps"));
    assert!(steps > 5 * STEPS, "{steps}");
    let next = std::sync::atomic::AtomicUsize::new(1);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| loop {
                let at = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if at > steps {
                    return;
                }
                let dir = tempfile::tempdir().unwrap();
                run_child(dir.path(), at as u64);
                let vfs = open(dir.path());
                if !dir.path().join("placed").exists() {
                    continue;
                }
                let synced = number_in(&dir.path().join("synced"));
                let found = whole(&vfs);
                let done = states.iter().position(|state| *state == found);
                let done = done.unwrap_or_else(|| panic!("step {at} left something else"));
                assert!(done >= synced, "step {at}: {done} after {synced}");
                let edits = vfs.store.edits().unwrap();
                assert_eq!(edits.is_unflushed(&main_ws()), done > 0, "step {at}");
                for number in done..STEPS {
                    step(&vfs, number);
                }
                assert_eq!(whole(&vfs), states[STEPS], "step {at}");
            });
        }
    });
}

/// A disk that loses power keeps any part of what was not synced. The store is then as one of the
/// transactions has left it, with notes that fit the content, and the pass can be repeated.
#[test]
fn a_power_failure_after_any_transaction_leaves_whole_transactions() {
    let (dir, vfs) = placed();
    drop(vfs);
    // A new database has another name until it is complete.
    let vfs = open(dir.path());
    vfs.store.sync().unwrap();
    let recording = Recording::of_store(dir.path());
    let mut states = vec![whole(&vfs)];
    let mut moments = vec![recording.moment()];
    let mut promises = vec![(recording.moment(), 0)];
    for number in 0..STEPS {
        assert!(step(&vfs, number));
        moments.push(recording.moment());
        states.push(whole(&vfs));
        if number % 3 == 2 {
            vfs.store.sync().unwrap();
            promises.push((recording.moment(), number + 1));
        }
    }
    let end = recording.moment();
    // Whether something was undone by each thread, which has its own dice.
    let has_lost = &|seed: u64| {
        let mut dice = Dice::new(seed);
        let random = (0..10).map(|_| dice.below(end + 1)).collect::<Vec<_>>();
        let mut has_lost = false;
        for moment in moments.iter().copied().chain(random) {
            let after = tempfile::tempdir().unwrap();
            recording.fail_at(moment, &mut dice, after.path());
            let vfs = open(after.path());
            let found = whole(&vfs);
            let done = states.iter().position(|state| *state == found);
            let done = done.unwrap_or_else(|| panic!("{moment} left something else"));
            let last = promises.iter().rev().find(|(at, _)| *at <= moment);
            assert!(done >= last.unwrap().1, "{done} at {moment}");
            let begun = moments.iter().rposition(|at| *at <= moment).unwrap();
            has_lost |= done < begun;
            for number in done..STEPS {
                step(&vfs, number);
            }
            assert_eq!(whole(&vfs), states[STEPS], "{moment}");
        }
        has_lost
    };
    let lost = std::thread::scope(|scope| {
        let threads = (0..8).map(|seed| scope.spawn(move || has_lost(seed)));
        let threads = threads.collect::<Vec<_>>();
        let lost = threads.into_iter().map(|thread| thread.join().unwrap());
        lost.filter(|has_lost| *has_lost).count()
    });
    assert!(lost > 0, "no failure has undone anything");
}

fn quarantine(vfs: &SpaceVfs, name: &str) {
    vfs.set_disk_tree(&main(), Some(TreeState::Lost)).unwrap();
    vfs.quarantine_workspace(&main_ws(), name, None, |_| Ok(()))
        .unwrap();
}

#[test]
fn what_is_noted_of_a_lost_workspace_is_found_in_quarantine() {
    let (_dir, vfs) = placed();
    put(&vfs, "a", b"ours", 1);
    assert_eq!(vfs.quarantined_at(&main()).unwrap(), None);
    let noted = vfs.noted_files(&main()).unwrap();
    assert_eq!(noted.len(), 1);

    quarantine(&vfs, "main@epoch-3");
    let place = format!("{QUARANTINE_PATH}/main@epoch-3");
    assert_eq!(vfs.quarantined_at(&main()).unwrap(), Some(place));
    assert_eq!(vfs.noted_files(&main()).unwrap(), noted);
    let has = |data: &[u8]| {
        let size = data.len() as u64;
        vfs.has_content(&main(), "a", size, &mut Cursor::new(data))
            .unwrap()
    };
    assert!(has(b"ours") && !has(b"them"));
    assert_eq!(
        vfs.quarantined_at(&DiskTree::Repository).unwrap(),
        None,
        "a repository is never lost"
    );
}

#[test]
fn a_quarantine_of_an_earlier_time_is_not_that_of_a_lost_workspace() {
    let (_dir, vfs) = placed();
    put(&vfs, "a", b"first", 1);
    quarantine(&vfs, "main@epoch-3");
    for state in [Some(TreeState::Ended), None] {
        vfs.set_disk_tree(&main(), state).unwrap();
    }
    assert_eq!(vfs.quarantined_at(&main()).unwrap(), None);

    vfs.activate_workspace_lease(&main_ws()).unwrap();
    place(&vfs, &main());
    put(&vfs, "b", b"second", 1);
    vfs.set_disk_tree(&main(), Some(TreeState::Lost)).unwrap();
    // It is lost, but its content is still at its path.
    assert_eq!(vfs.quarantined_at(&main()).unwrap(), None);
    vfs.quarantine_workspace(&main_ws(), "main@epoch-5", None, |_| Ok(()))
        .unwrap();
    let place = format!("{QUARANTINE_PATH}/main@epoch-5");
    assert_eq!(vfs.quarantined_at(&main()).unwrap(), Some(place));
    let noted = vfs.noted_files(&main()).unwrap();
    assert_eq!(noted.keys().collect::<Vec<_>>(), ["b"]);
}
