use super::*;
use crate::{
    crash::{steps_taken, CRASH_AT_VAR},
    flights::{ColdReadPolicy, OfflineChunkHydrator},
    proto::{access3, CreateHow3, SAttr3},
    storage::{EncryptedLocalStore, Room, ROOT_INO},
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::model::{InodePayload, SpaceName};
use std::{
    collections::BTreeMap,
    path::Path,
    process::{Command, Stdio},
    sync::Arc,
};

const KEY: [u8; 32] = [7; 32];
/// Directory of the store, for the process that is to crash.
const CHILD_DIR_VAR: &str = "KLEYA_TEST_CRASH_DIR";

fn main_ws() -> WorkspaceName {
    WorkspaceName::new("main").unwrap()
}

fn mount(dir: &Path) -> SpaceVfs {
    let store = EncryptedLocalStore::open(dir, KEY, 1024 * 1024).unwrap();
    let (space, hydrator) = (
        SpaceName::new("work").unwrap(),
        Arc::new(OfflineChunkHydrator),
    );
    let vfs = SpaceVfs::new(space, Arc::new(store), hydrator, ColdReadPolicy::default()).unwrap();
    vfs.activate_workspace_lease(&main_ws()).unwrap();
    vfs
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

fn ino(vfs: &SpaceVfs, path: &str) -> u64 {
    vfs.lookup_rel_path(path).unwrap().unwrap()
}

/// One change by a client.
#[derive(Debug, Clone, Copy)]
enum Op {
    Create(&'static str),
    Write(&'static str, u64, u8, usize),
    Resize(&'static str, u64),
    Chmod(&'static str, u32),
    Mkdir(&'static str),
    Symlink(&'static str),
    Link(&'static str, &'static str),
    Rename(&'static str, &'static str),
    Remove(&'static str),
    Rmdir(&'static str),
}

async fn apply(vfs: &SpaceVfs, op: Op) {
    let any = SAttr3::default();
    let place = |path: &'static str| {
        let (dir, name) = split(path);
        (ino(vfs, dir), name)
    };
    match op {
        Op::Create(path) => {
            let (dir, name) = place(path);
            let how = CreateHow3::Unchecked(any);
            let _ = vfs.create(dir, name, how).await.unwrap();
        }
        Op::Write(path, offset, byte, len) => {
            let data = vec![byte; len];
            let _ = vfs.write(ino(vfs, path), offset, &data).await.unwrap();
        }
        Op::Resize(path, size) => {
            let size = Some(size);
            let sattr = SAttr3 { size, ..any };
            let _ = vfs.setattr(ino(vfs, path), sattr, None).await.unwrap();
        }
        Op::Chmod(path, mode) => {
            let mode = Some(mode);
            let sattr = SAttr3 { mode, ..any };
            let _ = vfs.setattr(ino(vfs, path), sattr, None).await.unwrap();
        }
        Op::Mkdir(path) => {
            let (dir, name) = place(path);
            let _ = vfs.mkdir(dir, name, any).unwrap();
        }
        Op::Symlink(path) => {
            let (dir, name) = place(path);
            let _ = vfs.symlink(dir, name, "target", any).unwrap();
        }
        Op::Link(file, path) => {
            let (dir, name) = place(path);
            let _ = vfs.link(ino(vfs, file), dir, name).unwrap();
        }
        Op::Rename(from, to) => {
            let ((from_dir, from), (to_dir, to)) = (place(from), place(to));
            let _ = vfs.rename(from_dir, from, to_dir, to).unwrap();
        }
        Op::Remove(path) => {
            let (dir, name) = place(path);
            let _ = vfs.remove(dir, name).await.unwrap();
        }
        Op::Rmdir(path) => {
            let (dir, name) = place(path);
            let _ = vfs.rmdir(dir, name).unwrap();
        }
    }
}

/// Everything a client can see, without times.
type Tree = BTreeMap<String, (FType3, u32, u32, u64, Vec<u8>, bool)>;

/// Also checks that the store has no inode that no name leads to.
fn tree(vfs: &SpaceVfs) -> Tree {
    let mut seen = BTreeSet::new();
    let mut tree = Tree::new();
    let mut waiting = vec![(ROOT_INO, String::new())];
    while let Some((ino, path)) = waiting.pop() {
        let inode = vfs.store.get_inode(ino).unwrap();
        let inode = inode.unwrap_or_else(|| panic!("'{path}' names a missing inode"));
        seen.insert(ino);
        let content = match inode.ftype {
            FType3::Reg => vfs.store.read_upper_range(ino, 0, usize::MAX, inode.size),
            FType3::Lnk => Ok(inode.symlink_target.clone().unwrap().into_bytes()),
            FType3::Dir => {
                for (name, child) in vfs.store.get_dirents(ino).unwrap() {
                    waiting.push((child, format!("{path}/{name}")));
                }
                Ok(Vec::new())
            }
        };
        let row = (
            inode.ftype,
            inode.mode,
            inode.nlink,
            inode.size,
            content.unwrap(),
            inode.artifact_published,
        );
        tree.insert(path, row);
    }
    assert_eq!(vfs.store.inode_numbers().unwrap(), seen);
    tree
}

/// Each kind of change, and each way in which one replaces or removes something.
const SCRIPT: &[Op] = &[
    Op::Create("ws/main/a"),
    Op::Write("ws/main/a", 0, b'1', 70_000),
    Op::Write("ws/main/a", 65_530, b'2', 12),
    Op::Resize("ws/main/a", 65_532),
    Op::Resize("ws/main/a", 140_000),
    Op::Chmod("ws/main/a", 0o600),
    Op::Mkdir("ws/main/dir"),
    Op::Create("ws/main/dir/b"),
    Op::Write("ws/main/dir/b", 0, b'3', 10),
    Op::Rename("ws/main/dir/b", "ws/main/a"),
    Op::Link("ws/main/a", "ws/main/c"),
    Op::Remove("ws/main/a"),
    Op::Symlink("ws/main/l"),
    Op::Mkdir("ws/main/empty"),
    Op::Rename("ws/main/dir", "ws/main/empty"),
    Op::Rename("ws/main/c", "ws/main/empty/d"),
    Op::Rename("ws/main/empty", "ws/main/dir"),
    Op::Resize("ws/main/dir/d", 0),
    Op::Remove("ws/main/dir/d"),
    Op::Rmdir("ws/main/dir"),
    Op::Mkdir("artifacts/new"),
    Op::Create("artifacts/new/a"),
    Op::Write("artifacts/new/a", 0, b'4', 10),
    Op::Create("artifacts/new/b"),
    Op::Rename("artifacts/new", "artifacts/v1"),
    Op::Create("artifacts/c"),
    Op::Rename("artifacts/c", "artifacts/v1/b"),
];

/// Runs in a process of its own. Does nothing in an ordinary test run.
#[tokio::test]
async fn crash_child() {
    let Ok(dir) = std::env::var(CHILD_DIR_VAR) else {
        return;
    };
    let vfs = mount(Path::new(&dir));
    for (done, op) in SCRIPT.iter().enumerate() {
        apply(&vfs, *op).await;
        // The server does this before it answers.
        vfs.store.synced().await.unwrap();
        std::fs::write(Path::new(&dir).join("done"), (done + 1).to_string()).unwrap();
    }
    std::fs::write(Path::new(&dir).join("steps"), steps_taken().to_string()).unwrap();
}

fn run_child(dir: &Path, crash_at: u64) -> bool {
    let child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "vfs::marks::tests::crash_child"])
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

/// A process that is killed at any step leaves the tree as it was before an operation or after
/// it, and every edit marked. An operation that was answered is never undone.
#[tokio::test(flavor = "multi_thread")]
async fn a_crash_at_any_step_leaves_each_operation_done_or_not_begun() {
    let model_dir = tempfile::tempdir().unwrap();
    let model = mount(model_dir.path());
    let mut states = vec![tree(&model)];
    for op in SCRIPT {
        apply(&model, *op).await;
        states.push(tree(&model));
    }
    let whole = tempfile::tempdir().unwrap();
    assert!(run_child(whole.path(), 0));
    let steps = number_in(&whole.path().join("steps"));
    assert!(steps > 2 * SCRIPT.len(), "{steps} steps");
    assert_eq!(tree(&mount(whole.path())), states[SCRIPT.len()]);

    let next = std::sync::atomic::AtomicUsize::new(1);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| loop {
                let step = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if step > steps {
                    return;
                }
                let dir = tempfile::tempdir().unwrap();
                // A slow child also syncs by itself, so the number of steps can differ a little.
                let is_whole = run_child(dir.path(), step as u64);
                assert!(!is_whole || step > steps / 2, "no crash at {step}");
                let done = number_in(&dir.path().join("done"));
                let vfs = mount(dir.path());
                let found = tree(&vfs);
                let later = states.get(done + 1);
                let is_next = later == Some(&found);
                assert!(is_next || found == states[done], "step {step} after {done}");
                let edits = vfs.store.edits().unwrap();
                assert!(
                    edits.is_unflushed(&main_ws()) || found == states[0],
                    "{step}"
                );
            });
        }
    });
}

#[tokio::test]
async fn each_place_marks_what_is_kept_there_only() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    // Neither the daemon's own directories nor what it loads are edits.
    assert_eq!(
        vfs.store.edits().unwrap(),
        crate::storage::EditLedger::default()
    );
    for op in [
        Op::Mkdir("ws/main/target"),
        Op::Create("ws/main/target/out"),
        Op::Write("ws/main/target/out", 0, 1, 100),
    ] {
        apply(&vfs, op).await;
    }
    assert!(
        !vfs.store.edits().unwrap().is_unflushed(&main_ws()),
        "scratch is no edit"
    );
    assert_eq!(
        vfs.unflushed_content(&main_ws()).unwrap(),
        UnflushedContent::default()
    );

    let areas = |vfs: &SpaceVfs| vfs.store.edits().unwrap().unpublished().clone();
    apply(&vfs, Op::Create("repo/.git/objects/x")).await;
    assert_eq!(areas(&vfs), [].into(), "nothing is lost with it");
    apply(&vfs, Op::Create("repo/.git/refs/heads/x")).await;
    assert_eq!(areas(&vfs), [UnpublishedArea::Repo].into());
    apply(&vfs, Op::Create("artifacts/x")).await;
    apply(&vfs, Op::Create("shared/x")).await;
    assert_eq!(areas(&vfs).len(), 3);
    assert!(!vfs.store.edits().unwrap().is_unflushed(&main_ws()));

    apply(&vfs, Op::Mkdir("ws/main/src")).await;
    assert!(vfs.store.edits().unwrap().is_unflushed(&main_ws()));
    let counted = vfs.unflushed_content(&main_ws()).unwrap();
    assert_eq!(
        counted,
        UnflushedContent::default(),
        "a directory has no content"
    );
}

#[tokio::test]
async fn an_access_time_is_no_edit() {
    const TIMES: u64 = 50;
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    let now = Some(None);
    let accessed = SAttr3 {
        atime: now,
        ..SAttr3::default()
    };
    let modified = SAttr3 {
        mtime: now,
        ..accessed
    };
    let mode = SAttr3 {
        mode: Some(0o600),
        ..accessed
    };
    for (edit, path) in [
        (modified, "ws/main/x"),
        (mode, "ws/main/y"),
        (modified, "repo/.git/refs/heads/x"),
        (mode, "artifacts/x"),
    ] {
        apply(&vfs, Op::Create(path)).await;
        // As if a snapshot had everything.
        let mut tx = vfs.store.begin(Room::Free).unwrap();
        tx.update_edits(|edits| {
            *edits = crate::storage::EditLedger::default();
            true
        })
        .unwrap();
        tx.commit().unwrap();
        let (file, before) = (ino(&vfs, path), vfs.store.edits().unwrap());
        let read_at = |vfs: &SpaceVfs| vfs.store.get_inode(file).unwrap().unwrap().atime_ns;
        let first = read_at(&vfs);
        vfs.setattr(file, accessed, None).await.unwrap();
        assert!(read_at(&vfs) > first, "{path}");
        assert_eq!(vfs.store.edits().unwrap(), before, "{path}");
        vfs.setattr(file, edit, None).await.unwrap();
        assert_ne!(vfs.store.edits().unwrap(), before, "{path}");
    }
    // A program that maps many files does not wait for the disk with each of them.
    let (file, before) = (ino(&vfs, "ws/main/x"), vfs.store.sync_stats());
    for _ in 0..TIMES {
        vfs.setattr(file, accessed, None).await.unwrap();
    }
    let after = vfs.store.sync_stats();
    assert_eq!(after.changes - before.changes, TIMES);
    assert!(after.rounds - before.rounds < TIMES);
}

#[test]
fn what_a_path_marks_follows_from_who_stores_it() {
    let ignore = SpaceIgnore::with_defaults();
    let object = format!("repo/.git/objects/ab/{}", "c".repeat(38));
    let repo = Some(EditMark::Area(UnpublishedArea::Repo));
    let of_repo = [
        &object,
        "repo/.git/HEAD",
        "repo/.git/packed-refs",
        "repo/.git/config",
        "repo/.git/refs/heads/a/b",
        "repo/.git/refs/tags/v1",
        "repo/.git/refs/stash",
    ];
    for path in of_repo {
        assert_eq!(edit_mark(path, &ignore), repo, "{path}");
    }
    for path in ["ws/main/src/x", "repo/.git/worktrees/main/HEAD"] {
        let main = Some(EditMark::Workspace(main_ws()));
        assert_eq!(edit_mark(path, &ignore), main, "{path}");
    }
    let of_nobody = [
        "",
        "ws",
        "ws/.quarantine/x",
        "ws/main/target/x",
        "other",
        "repo/.git/HEAD.lock",
        "repo/.git/index",
        "repo/.git/hooks/pre-push",
        "repo/.git/logs/HEAD",
        "repo/.git/objects/ab/tmp_obj_x",
        "repo/.git/worktrees/main/gitdir",
        "repo/.git/worktrees/main/index.lock",
        "repo/.git/refs/remotes/space/two/main",
        "repo/.jj/repo/index/x",
    ];
    for path in of_nobody {
        assert_eq!(edit_mark(path, &ignore), None, "{path}");
    }
}

/// The client of macOS asks before it creates something, and refuses by itself if it may not.
#[test]
fn a_directory_says_whether_something_can_be_created_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    let extend = access3::EXTEND;
    for path in [
        "repo/.git/hooks",
        "repo/.git/objects/aa",
        "repo/.git/refs/heads/topic",
        "repo/.git/worktrees/main",
        "repo/.git/worktrees/main/logs",
        "repo/.jj/repo/submodule_store",
        "artifacts/build",
        "shared/plans",
        "ws/main/src",
    ] {
        let (parent, name) = split(path);
        let parent = ino(&vfs, parent);
        assert_eq!(vfs.access(parent, extend).unwrap().0, extend, "{path}");
        vfs.mkdir(parent, name, SAttr3::default()).unwrap();
    }
    for path in ["repo/.git/kleya-space/x", "ws/.quarantine/x"] {
        let (parent, name) = split(path);
        let parent = ino(&vfs, parent);
        assert_eq!(vfs.access(parent, extend).unwrap().0, 0, "{path}");
        assert!(vfs.mkdir(parent, name, SAttr3::default()).is_err());
    }
}

#[tokio::test]
async fn the_worktree_of_a_workspace_that_is_not_held_marks_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    let marks = |workspace: &WorkspaceName| {
        let path = format!("repo/.git/worktrees/{workspace}/HEAD");
        let mut tx = vfs.store.begin(Room::Free).unwrap();
        tx.put_meta("test", b"x").unwrap();
        vfs.commit_edit(tx, &[path], Touched::Other).unwrap();
        vfs.store.edits().unwrap().is_unflushed(workspace)
    };
    assert!(marks(&main_ws()));
    assert!(!marks(&WorkspaceName::new("other").unwrap()));
}

#[tokio::test]
async fn a_capture_covers_what_came_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    for op in [
        Op::Create("ws/main/a"),
        Op::Write("ws/main/a", 0, 1, 100),
        Op::Link("ws/main/a", "ws/main/a2"),
        Op::Create("ws/main/b"),
    ] {
        apply(&vfs, op).await;
    }
    let counted = |vfs: &SpaceVfs| {
        let found = vfs.unflushed_content(&main_ws()).unwrap();
        (found.files, found.bytes)
    };
    assert_eq!(counted(&vfs), (2, 100));
    let captured = vfs.begin_capture(&main_ws(), false).unwrap().until_ns;
    assert!(!vfs.is_edited_since_capture(&main_ws()).unwrap());
    assert!(vfs.store.edits().unwrap().is_unflushed(&main_ws()));
    apply(&vfs, Op::Write("ws/main/b", 0, 2, 7)).await;
    assert!(vfs.is_edited_since_capture(&main_ws()).unwrap());

    let confirm = |captured| {
        let mut tx = vfs.store.begin(Room::Free).unwrap();
        let confirmed = |edits: &mut crate::storage::EditLedger| {
            edits.confirm(&main_ws(), captured);
            true
        };
        tx.update_edits(confirmed).unwrap();
        tx.commit().unwrap();
    };
    confirm(captured);
    assert_eq!(
        counted(&vfs),
        (1, 7),
        "only what changed since the capture is left"
    );
    assert!(vfs.store.edits().unwrap().is_unflushed(&main_ws()));
    confirm(vfs.begin_capture(&main_ws(), false).unwrap().until_ns);
    assert_eq!(counted(&vfs), (0, 0));

    // A new name or mode is an edit without unflushed content.
    apply(&vfs, Op::Rename("ws/main/b", "ws/main/c")).await;
    assert!(vfs.store.edits().unwrap().is_unflushed(&main_ws()));
    assert_eq!(counted(&vfs), (0, 0));
}

#[tokio::test]
async fn content_that_enters_a_workspace_is_unflushed_there() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    for op in [
        Op::Mkdir("ws/main/target"),
        Op::Mkdir("ws/main/target/kept"),
        Op::Create("ws/main/target/kept/a"),
        Op::Write("ws/main/target/kept/a", 0, 1, 9),
    ] {
        apply(&vfs, op).await;
    }
    let captured = vfs.begin_capture(&main_ws(), false).unwrap().until_ns;
    let mut tx = vfs.store.begin(Room::Free).unwrap();
    tx.update_edits(|edits| {
        edits.confirm(&main_ws(), captured);
        true
    })
    .unwrap();
    tx.commit().unwrap();
    apply(&vfs, Op::Rename("ws/main/target/kept", "ws/main/src")).await;
    let found = vfs.unflushed_content(&main_ws()).unwrap();
    assert_eq!((found.files, found.bytes), (1, 9));
    assert!(vfs.store.edits().unwrap().is_unflushed(&main_ws()));
}

#[tokio::test]
async fn loading_a_file_for_a_write_that_is_refused_is_no_edit() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    let data_b64 = B64.encode(b"stored");
    let payload = InodePayload::Inline { data_b64 };
    let file = vfs.seed_remote_file("ws/main/a", 0o644, 6, payload, None, false);
    let file = file.unwrap();
    vfs.fence_workspace(&main_ws());
    assert!(vfs.write(file, 0, b"late").await.is_err());
    assert!(vfs.store.get_inode(file).unwrap().unwrap().is_remote());
    assert!(!vfs.store.edits().unwrap().is_unflushed(&main_ws()));

    vfs.activate_workspace_lease(&main_ws()).unwrap();
    vfs.write(file, 1, b"T").await.unwrap();
    assert!(!vfs.store.get_inode(file).unwrap().unwrap().is_remote());
    let content = vfs.store.read_upper_range(file, 0, 6, 6).unwrap();
    assert_eq!(content, b"sTored");
    let found = vfs.unflushed_content(&main_ws()).unwrap();
    assert_eq!((found.files, found.bytes), (1, 6));
}

fn confirm_all(vfs: &SpaceVfs, workspaces: &[WorkspaceName]) {
    let captured = workspaces
        .iter()
        .map(|ws| vfs.begin_capture(ws, false).unwrap().until_ns);
    let captured: Vec<u64> = captured.collect();
    let mut tx = vfs.store.begin(Room::Free).unwrap();
    tx.update_edits(|edits| {
        for (ws, at) in workspaces.iter().zip(captured) {
            edits.confirm(ws, at);
        }
        true
    })
    .unwrap();
    tx.commit().unwrap();
}

#[tokio::test]
async fn a_change_of_a_file_marks_each_place_that_has_a_name_of_it() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    let dev = WorkspaceName::new("dev").unwrap();
    vfs.activate_workspace_lease(&dev).unwrap();
    for op in [
        Op::Mkdir("ws/main/target"),
        Op::Create("ws/main/a"),
        Op::Link("ws/main/a", "ws/main/b"),
        Op::Create("ws/main/c"),
        Op::Link("ws/main/c", "ws/main/d"),
        // The first name leaves the workspace, or at least its snapshots.
        Op::Rename("ws/main/a", "ws/dev/a"),
        Op::Rename("ws/main/c", "ws/main/target/c"),
    ] {
        apply(&vfs, op).await;
    }
    let both = [main_ws(), dev.clone()];
    for (path, op, marked) in [
        ("a", Op::Write("ws/dev/a", 0, 1, 9), &both[..]),
        ("b", Op::Write("ws/main/b", 0, 2, 9), &both[..]),
        ("a", Op::Resize("ws/dev/a", 3), &both[..]),
        ("a", Op::Chmod("ws/dev/a", 0o600), &both[..]),
        ("a", Op::Create("ws/dev/a"), &both[..]),
        ("c", Op::Write("ws/main/target/c", 0, 1, 9), &both[..1]),
        ("c", Op::Create("ws/main/target/c"), &both[..1]),
    ] {
        confirm_all(&vfs, &both);
        apply(&vfs, op).await;
        let edits = vfs.store.edits().unwrap();
        let found: Vec<&WorkspaceName> = edits.unflushed().collect();
        let mut expected: Vec<&WorkspaceName> = marked.iter().collect();
        expected.sort();
        assert_eq!(found, expected, "{path}: {op:?}");
    }

    // One of the names is in a read-only place, where the content must not change.
    vfs.fence_workspace(&main_ws());
    confirm_all(&vfs, &both);
    let file = ino(&vfs, "ws/dev/a");
    assert!(vfs.write(file, 0, b"late").await.is_err());
    assert!(vfs.setattr(file, SAttr3::default(), None).await.is_err());
    let how = CreateHow3::Unchecked(SAttr3::default());
    assert!(vfs.create(ino(&vfs, "ws/dev"), "a", how).await.is_err());
    assert_eq!(vfs.store.edits().unwrap().unflushed().count(), 0);
}

#[tokio::test]
async fn renaming_one_name_of_a_file_keeps_track_of_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    let before = vfs.store.inode_numbers().unwrap();
    for op in [
        Op::Create("ws/main/a"),
        Op::Link("ws/main/a", "ws/main/b"),
        Op::Rename("ws/main/b", "ws/main/c"),
        Op::Mkdir("ws/main/dir"),
        Op::Link("ws/main/a", "ws/main/dir/e"),
    ] {
        apply(&vfs, op).await;
    }
    let file = ino(&vfs, "ws/main/a");
    let names = || vfs.names_of(file);
    assert_eq!(names(), ["ws/main/a", "ws/main/c", "ws/main/dir/e"]);
    // A rename onto another name of the same file changes nothing.
    let unchanged = tree(&vfs);
    apply(&vfs, Op::Rename("ws/main/c", "ws/main/a")).await;
    apply(&vfs, Op::Rename("ws/main/dir/e", "ws/main/c")).await;
    assert_eq!(tree(&vfs), unchanged);
    assert_eq!(names(), ["ws/main/a", "ws/main/c", "ws/main/dir/e"]);

    apply(&vfs, Op::Remove("ws/main/a")).await;
    apply(&vfs, Op::Rename("ws/main/dir", "ws/main/moved")).await;
    let mut left = names();
    left.sort();
    assert_eq!(left, ["ws/main/c", "ws/main/moved/e"]);
    apply(&vfs, Op::Write("ws/main/c", 0, 1, 3)).await;
    apply(&vfs, Op::Remove("ws/main/c")).await;
    assert_eq!(names(), ["ws/main/moved/e"]);
    apply(&vfs, Op::Remove("ws/main/moved/e")).await;
    apply(&vfs, Op::Rmdir("ws/main/moved")).await;
    assert_eq!(vfs.store.inode_numbers().unwrap(), before);
}

fn clear(vfs: &SpaceVfs, dir_ino: u64) {
    let mut tx = vfs.store.begin(Room::Free).unwrap();
    tx.delete_contents(dir_ino, vfs.store.next_monotonic_ns())
        .unwrap();
    tx.commit().unwrap();
}

#[tokio::test]
async fn a_cleared_directory_leaves_no_inode_and_keeps_files_with_other_names() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    let before = vfs.store.inode_numbers().unwrap();
    for op in [
        Op::Mkdir("ws/main/src"),
        Op::Mkdir("ws/main/src/deep"),
        Op::Create("ws/main/src/deep/a"),
        Op::Write("ws/main/src/deep/a", 0, 1, 70_000),
        Op::Create("ws/main/b"),
        Op::Write("ws/main/b", 0, 2, 5),
        Op::Link("ws/main/b", "ws/main/src/b2"),
        Op::Symlink("ws/main/l"),
    ] {
        apply(&vfs, op).await;
    }
    let (src, kept) = (ino(&vfs, "ws/main/src"), ino(&vfs, "ws/main/b"));
    let link = ino(&vfs, "ws/main/l");
    clear(&vfs, src);
    let mut expected = before.clone();
    expected.extend([src, kept, link]);
    assert_eq!(vfs.store.inode_numbers().unwrap(), expected);
    assert_eq!(vfs.store.get_inode(kept).unwrap().unwrap().nlink, 1);
    assert_eq!(vfs.store.read_upper_range(kept, 0, 5, 5).unwrap(), [2; 5]);
    assert_eq!(std::fs::read_dir(vfs.store.upper_dir()).unwrap().count(), 1);
    drop(tree(&vfs));
    clear(&vfs, ino(&vfs, "ws/main"));
    assert_eq!(vfs.store.inode_numbers().unwrap(), before);
    assert_eq!(std::fs::read_dir(vfs.store.upper_dir()).unwrap().count(), 0);
}

/// The patterns decide which edits a flush has to store, so an edit must be judged by those that
/// apply now.
#[tokio::test]
async fn the_patterns_in_use_decide_what_is_an_edit() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    let is_edited = || vfs.store.edits().unwrap().is_unflushed(&main_ws());
    for folder in ["ws/main/docs", "ws/main/target"] {
        apply(&vfs, Op::Mkdir(folder)).await;
    }
    for (patterns, path, expected) in [
        (["target/"], "ws/main/target/a", false),
        (["target/"], "ws/main/docs/a", true),
        (["docs/"], "ws/main/docs/b", false),
        (["docs/"], "ws/main/target/b", true),
    ] {
        confirm_all(&vfs, &[main_ws()]);
        assert!(!is_edited());
        vfs.set_ignore(SpaceIgnore::from_patterns(patterns));
        apply(&vfs, Op::Create(path)).await;
        apply(&vfs, Op::Write(path, 0, 1, 10)).await;
        assert_eq!(is_edited(), expected, "{patterns:?}: {path}");
        let files = vfs.unflushed_content(&main_ws()).unwrap().files;
        assert_eq!(files, u64::from(expected), "{patterns:?}: {path}");
    }
}
