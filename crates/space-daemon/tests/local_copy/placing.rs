//! From the store to the disk.

use super::local_copy_support::{dev, disk_dir, Copy, Stored};
use space_core::{
    local_copy::{PassPurpose, TreeState},
    model::{InodePayload, WorkspaceName},
    SpaceError,
};
use space_daemon::local_copy::{
    disk::Disk,
    end::end_tree,
    pass::Stop,
    place::{check_room, Placing, Progress, TreePlan},
};
use space_nfs::{
    proto::{CreateHow3, SAttr3},
    DiskTree, VolumeSpace,
};
use std::{
    fs,
    os::unix::fs::{symlink, MetadataExt, PermissionsExt},
    path::Path,
    process::Command,
    sync::atomic::Ordering,
};

fn mode(copy: &Copy, path: &str) -> u32 {
    fs::symlink_metadata(copy.at(path)).unwrap().mode() & 0o7777
}

/// A workspace with every kind of file, written by an earlier copy.
fn filled(dir: &std::path::Path) -> Copy {
    let mut copy = Copy::with_repository(dir);
    copy.write("ws/dev/src/main.rs", "fn main() {}");
    copy.write("ws/dev/large", vec![7; 3_000_001]);
    copy.write("ws/dev/empty", "");
    copy.write("ws/dev/read only/x", "x");
    fs::create_dir(copy.at("ws/dev/nothing")).unwrap();
    symlink("../../outside", copy.at("ws/dev/link")).unwrap();
    for (path, mode) in [
        ("src/main.rs", 0o755),
        ("empty", 0o444),
        ("read only", 0o555),
    ] {
        let path = copy.at(&format!("ws/dev/{path}"));
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }
    copy.settled_pass();
    copy.assert_same();
    copy
}

#[test]
fn a_tree_comes_back_as_it_was() {
    let dir = disk_dir();
    let mut copy = filled(dir.path());
    let mut before = copy.on_disk(&dev());
    before.remove(".git");
    let time = |copy: &Copy, path: &str| {
        let meta = fs::symlink_metadata(copy.at(path)).unwrap();
        (meta.mtime(), meta.mtime_nsec())
    };
    let times = ["ws/dev/src/main.rs", "ws/dev/link", "ws/dev/large"];
    let was = times.map(|path| time(&copy, path));

    assert_eq!(copy.end(&dev()), [""; 0]);
    assert!(!copy.at("ws/dev").exists());
    assert_eq!(copy.state(&dev()), None);
    copy.place(&dev()).unwrap();

    let mut after = copy.on_disk(&dev());
    // It does not name the host any more.
    let link = Stored::text("gitdir: ../../repo/.git/worktrees/dev\n");
    assert_eq!(after.remove(".git"), Some(link));
    assert_eq!(after, before);
    assert_eq!(copy.git("ws/dev", &["branch", "--show-current"]), "dev");
    assert_eq!(times.map(|path| time(&copy, path)), was);
    for (path, expected) in [
        ("", 0o500),
        ("ws", 0o555),
        ("repo", 0o555),
        ("ws/dev/src/main.rs", 0o755),
        ("ws/dev/empty", 0o444),
        ("ws/dev/read only", 0o555),
    ] {
        assert_eq!(mode(&copy, path), expected, "{path}");
    }
    assert_eq!(copy.state(&dev()), Some(TreeState::Placed));
}

#[test]
fn what_was_copied_in_is_no_edit_and_is_not_read_again() {
    let dir = disk_dir();
    let mut copy = filled(dir.path());
    let trees = [dev(), DiskTree::Repository];
    for tree in &trees {
        assert_eq!(copy.end(tree), [""; 0]);
    }
    copy.place(&DiskTree::Repository).unwrap();
    copy.place(&dev()).unwrap();
    for tree in &trees {
        let noted = copy.vfs.noted_files(tree).unwrap();
        assert!(noted.len() > 4 && noted.values().all(|noted| noted.is_settled));
    }
    let report = copy.settled_pass();
    assert_eq!((report.edits, report.edited.len()), (0, 0));
    // The worktree came back with it.
    assert_eq!(copy.git("ws/dev", &["branch", "--show-current"]), "dev");
}

/// The mount makes such a link for `jj` in every worktree.
#[test]
fn a_link_in_a_worktree_comes_back_and_is_no_edit() {
    let dir = disk_dir();
    let mut copy = filled(dir.path());
    let link = copy.at("repo/.git/worktrees/dev/info/exclude");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink("../../../info/exclude", &link).unwrap();
    copy.settled_pass();
    copy.assert_same();
    let trees = [dev(), DiskTree::Repository];
    for tree in &trees {
        assert_eq!(copy.end(tree), [""; 0]);
    }
    copy.place(&DiskTree::Repository).unwrap();
    copy.place(&dev()).unwrap();
    let target = fs::read_link(&link).unwrap();
    assert_eq!(target.to_str(), Some("../../../info/exclude"));
    let report = copy.settled_pass();
    assert_eq!((report.edits, report.edited.len()), (0, 0));
    copy.git("ws/dev", &["fsck", "--strict"]);
}

/// A copy with nothing on the disk, whose store has two workspaces with a worktree each.
fn two_worktrees(dir: &Path) -> Copy {
    let mut copy = Copy::with_repository(dir);
    copy.place(&other()).unwrap();
    copy.git(
        "repo",
        &["worktree", "add", "-q", "../ws/other", "-b", "other"],
    );
    copy.write("ws/other/a", "a");
    copy.git("ws/other", &["add", "a"]);
    copy.settled_pass();
    for tree in [dev(), other(), DiskTree::Repository] {
        assert_eq!(copy.end(&tree), [""; 0]);
    }
    copy
}

fn other() -> DiskTree {
    super::local_copy_support::workspace("other")
}

/// Copying in stops at any place, and another workspace is the next one.
#[test]
fn each_workspace_brings_its_worktree_whichever_comes_first() {
    for first in [dev(), other()] {
        let dir = disk_dir();
        let mut copy = two_worktrees(dir.path());
        copy.place(&DiskTree::Repository).unwrap();
        assert!(!copy.at("repo/.git/worktrees/dev").exists());
        for tree in [first, dev(), other()] {
            if !copy.trees.contains_key(&tree) {
                copy.place(&tree).unwrap();
            }
        }
        for (path, name) in [("ws/dev", "dev"), ("ws/other", "other")] {
            assert_eq!(copy.git(path, &["branch", "--show-current"]), name);
        }
        assert_eq!(copy.git("ws/other", &["status", "--short"]), "A  a");
        copy.settled_pass();
        copy.assert_same();
    }
}

#[test]
fn a_worktree_that_is_there_already_is_used_unless_it_would_lose_something() {
    let dir = disk_dir();
    let mut copy = two_worktrees(dir.path());
    copy.place(&DiskTree::Repository).unwrap();
    copy.place(&other()).unwrap();
    // As after a stop between the worktree and its workspace.
    let hide = |copy: &mut Copy| {
        copy.trees.remove(&other());
        let place = "ws/other";
        copy.runtime.block_on(copy.vfs.store().synced()).unwrap();
        let ended = end_tree(&copy.vfs, &copy.disk(), &other(), place);
        assert_eq!(ended.unwrap(), []);
    };
    hide(&mut copy);
    let index = copy.at("repo/.git/worktrees/other/index");
    let before = fs::metadata(&index).unwrap().ino();
    copy.place(&other()).unwrap();
    assert_eq!(fs::metadata(&index).unwrap().ino(), before);

    // A part of it is gone, and nothing of it is new.
    hide(&mut copy);
    fs::remove_file(&index).unwrap();
    copy.place(&other()).unwrap();
    assert_eq!(copy.git("ws/other", &["status", "--short"]), "A  a");

    hide(&mut copy);
    fs::write(&index, "newer").unwrap();
    let refused = copy.place(&other()).unwrap_err();
    assert!(matches!(refused, SpaceError::Validation { .. }));
    assert!(refused.to_string().contains("worktrees/other/index"));
    assert_eq!(fs::read(&index).unwrap(), b"newer");
    assert!(!copy.at("ws/other").exists());
}

/// The daemon has ended when the worktree was at its path, and before it was noted. Its links say
/// whether it is that of the store, like its other files.
#[test]
fn a_worktree_with_links_that_was_not_noted_is_used_if_it_is_the_same() {
    let dir = disk_dir();
    let mut copy = two_worktrees(dir.path());
    copy.place(&DiskTree::Repository).unwrap();
    copy.place(&dev()).unwrap();
    copy.place(&other()).unwrap();
    let link = copy.at("repo/.git/worktrees/other/info/exclude");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink("../../../info/exclude", &link).unwrap();
    copy.settled_pass();
    // The same files, of which nothing is noted.
    let there = copy.at("repo/.git/worktrees/other");
    let aside = dir.path().join("aside");
    let copied = |from: &Path, to: &Path| {
        let done = Command::new("cp").arg("-a").args([from, to]).status();
        assert!(done.unwrap().success());
    };
    copied(&there, &aside);
    assert_eq!(copy.end(&other()), [""; 0]);
    copied(&aside, &there);

    let index = there.join("index");
    let before = fs::metadata(&index).unwrap().ino();
    copy.place(&other()).unwrap();
    assert_eq!(fs::metadata(&index).unwrap().ino(), before);
    // This writes to the index.
    assert_eq!(copy.git("ws/other", &["status", "--short"]), "A  a");
    copy.settled_pass();
    copy.assert_same();

    // One of a program is not taken for it.
    assert_eq!(copy.end(&other()), [""; 0]);
    copied(&aside, &there);
    fs::remove_file(&link).unwrap();
    symlink("elsewhere", &link).unwrap();
    let refused = copy.place(&other()).unwrap_err();
    assert!(matches!(refused, SpaceError::Validation { .. }));
    assert_eq!(fs::read_link(&link).unwrap(), Path::new("elsewhere"));
}

#[test]
fn jj_and_ignored_files_and_other_worktrees_stay_in_the_store() {
    let dir = disk_dir();
    let mut copy = Copy::new(dir.path());
    let payload = || InodePayload::Inline {
        data_b64: "eA==".into(),
    };
    for path in [
        "ws/dev/.jj/repo",
        "ws/dev/target/out",
        "ws/dev/a",
        "repo/.git/HEAD",
        "repo/.git/worktrees/dev/HEAD",
        "repo/.git/worktrees/other/HEAD",
    ] {
        copy.vfs
            .seed_remote_file(path, 0o644, 1, payload(), None, false)
            .unwrap();
    }
    copy.trees.insert(dev(), "ws/dev".into());
    copy.place(&DiskTree::Repository).unwrap();
    copy.place(&dev()).unwrap();
    assert_eq!(
        copy.on_disk(&dev()),
        [("a".into(), Stored::text("x"))].into()
    );
    assert!(copy.at("repo/.git/worktrees/dev/HEAD").exists());
    assert!(!copy.at("repo/.git/worktrees/other").exists());
    // Git needs these two for a repository.
    for dir in ["objects", "refs"] {
        fs::create_dir_all(copy.at(&format!("repo/.git/{dir}"))).unwrap();
    }
    let report = copy.pass();
    assert_eq!(report.problems.count(), 0);
    for path in ["ws/dev/.jj/repo", "ws/dev/target/out"] {
        assert!(copy.vfs.lookup_rel_path(path).unwrap().is_some(), "{path}");
    }
    let other = "repo/.git/worktrees/other/HEAD";
    assert!(copy.vfs.lookup_rel_path(other).unwrap().is_some());
}

#[test]
fn an_interrupted_or_impossible_copy_leaves_nothing_and_can_be_made_again() {
    let dir = disk_dir();
    let mut copy = Copy::new(dir.path());
    let blake3 = space_core::model::Blake3Digest::hash(b"nobody has it");
    let payload = InodePayload::SingleChunk { blake3 };
    copy.vfs
        .seed_remote_file("ws/dev/a", 0o644, 4_000, payload, None, false)
        .unwrap();
    let failed = copy.place(&dev()).unwrap_err();
    assert!(matches!(failed, SpaceError::NotFound { .. }), "{failed}");

    copy.stop.is_wanted.store(true, Ordering::SeqCst);
    let stopped = copy.place(&dev()).unwrap_err();
    assert!(matches!(stopped, SpaceError::Io(_)), "{stopped}");
    assert_eq!(copy.state(&dev()), None);
    assert!(!copy.at("ws/dev").exists() && !copy.at(".kleya/new").exists());

    copy.stop = Stop::default();
    let ino = copy.vfs.lookup_rel_path("ws/dev/a").unwrap();
    assert!(ino.is_some(), "the store has kept it");
    let payload = InodePayload::Inline {
        data_b64: "eA==".into(),
    };
    copy.vfs
        .seed_remote_file("ws/other/a", 0o644, 1, payload, None, false)
        .unwrap();
    copy.place(&super::local_copy_support::workspace("other"))
        .unwrap();
    assert!(copy.at("ws/other/a").exists());
}

#[test]
fn a_tree_is_not_written_over_what_is_there() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    copy.write("ws/dev/a", "stored");
    copy.settled_pass();
    copy.write("ws/dev/a", "not stored");
    // It differs from the store, so it stays when the tree ends.
    assert_eq!(copy.end(&dev()), [".kleya/ended/ws/dev/a"]);
    assert!(matches!(
        copy.place(&dev()),
        Err(SpaceError::Validation { .. })
    ));
    let kept = fs::read_to_string(copy.at(".kleya/ended/ws/dev/a")).unwrap();
    assert_eq!(kept, "not stored");
}

fn space(available: u64, files: u64) -> VolumeSpace {
    VolumeSpace {
        total_bytes: 1_000_000,
        free_bytes: available,
        available_bytes: available,
        total_files: 100,
        free_files: files,
        available_files: files,
    }
}

#[test]
fn a_copy_needs_room_beside_the_reserve() {
    let dir = disk_dir();
    let mut copy = Copy::new(dir.path());
    copy.place(&dev()).unwrap();
    copy.trees.remove(&dev());
    copy.vfs.seed_remote_dir("ws/other/d", 0o755).unwrap();
    let payload = InodePayload::Inline {
        data_b64: "eA==".into(),
    };
    copy.vfs
        .seed_remote_file("ws/other/a", 0o644, 1, payload, None, false)
        .unwrap();
    let tree = super::local_copy_support::workspace("other");
    let plan = TreePlan::new(&copy.vfs, tree).unwrap();
    assert_eq!((plan.count(), plan.bytes()), (2, 1));
    let reserve = space(0, 0).cache_reserve();
    assert!(reserve > 0);
    for (bytes, files, fits) in [
        (reserve, 100, false),
        (reserve + 1, 100, true),
        (reserve + 2, 100, true),
        (reserve + 1, 1, false),
        (reserve + 1, 2, true),
        (reserve + 1, 3, true),
    ] {
        let checked = check_room(&[&plan], &space(bytes, files));
        assert_eq!(checked.is_ok(), fits, "{bytes} {files}");
        if let Err(err) = checked {
            assert!(matches!(err, SpaceError::Validation { .. }));
        }
    }
    // A file system that does not count its files.
    let uncounted = VolumeSpace {
        total_files: 0,
        ..space(reserve + 1, 0)
    };
    check_room(&[&plan], &uncounted).unwrap();
}

#[test]
fn only_the_directory_that_was_copied_to_is_opened() {
    let dir = disk_dir();
    let copy = Copy::with_repository(dir.path());
    let (path, id) = (&copy.record.path, &copy.record.copy_id);
    assert!(Disk::open(path, id).is_ok());
    let link = dir.path().join("link");
    symlink(path, &link).unwrap();
    let other = "0".repeat(32);
    let shorter = &id[..31];
    for (path, id) in [
        (path.as_path(), other.as_str()),
        (path, shorter),
        (&link, id),
        (&dir.path().join("missing"), id),
        (dir.path(), id),
    ] {
        let refused = Disk::open(path, id);
        assert!(matches!(refused, Err(SpaceError::Validation { .. })));
    }
}

#[test]
fn a_directory_that_becomes_a_link_leads_nowhere() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    copy.write("ws/dev/d/a", "inside");
    copy.settled_pass();
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("a"), "outside").unwrap();
    fs::remove_dir_all(copy.at("ws/dev/d")).unwrap();
    symlink(&outside, copy.at("ws/dev/d")).unwrap();

    let disk = copy.disk();
    assert!(disk.open_file("ws/dev/d/a").is_err());
    assert!(disk.delete_file("ws/dev/d/a").is_err());
    assert!(disk.create_file("ws/dev/d/b").is_err());
    for path in ["../outside/a", "ws/dev/../../../outside/a", "ws/./dev/d"] {
        assert!(disk.open_file(path).is_err(), "{path}");
        assert!(disk.dir(path).is_err(), "{path}");
    }

    copy.settled_pass();
    let stored = copy.stored(&dev());
    assert!(matches!(stored["d"], Stored::Link(_)) && !stored.contains_key("d/a"));
    assert_eq!(copy.end(&dev()), [""; 0]);
    assert_eq!(fs::read_to_string(outside.join("a")).unwrap(), "outside");
}

#[test]
fn a_pass_reads_nothing_of_an_unfinished_tree() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    let other = super::local_copy_support::workspace("other");
    copy.vfs.seed_remote_dir("ws/other/d", 0o755).unwrap();
    copy.vfs
        .set_disk_tree(&other, Some(TreeState::New))
        .unwrap();
    copy.trees.insert(other, "ws/other".into());
    let refused = copy.try_pass(PassPurpose::Awaited).unwrap_err();
    assert!(refused.to_string().contains("not complete"), "{refused}");
}

/// A mode that a program has set on a mount can close a directory to its owner.
#[test]
fn a_directory_that_nobody_may_look_into_is_copied_in_and_ends() {
    let dir = disk_dir();
    let mut copy = Copy::new(dir.path());
    let modes = [0o000, 0o300, 0o600];
    for mode in modes {
        let path = format!("ws/dev/d{mode:o}");
        let payload = InodePayload::Inline {
            data_b64: "eA==".into(),
        };
        copy.vfs
            .seed_remote_file(&format!("{path}/below/x"), 0o644, 1, payload, None, false)
            .unwrap();
        copy.vfs.seed_remote_dir(&path, mode).unwrap();
    }
    copy.place(&dev()).unwrap();
    for closed in modes {
        assert_eq!(mode(&copy, &format!("ws/dev/d{closed:o}")), closed);
    }
    // A pass cannot see what is in it, and takes that for no deletion.
    let report = copy.pass();
    assert_eq!(report.problems.count(), modes.len() as u64);
    assert!(copy.stored(&dev()).contains_key("d0/below/x"));
    assert_eq!(copy.end(&dev()), [""; 0]);
    assert!(!copy.at(".kleya/ended/ws/dev").exists());
    assert!(copy.stored(&dev()).contains_key("d0/below/x"));
}

#[test]
fn a_worktree_that_could_not_be_noted_does_not_stay() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    let payload = |data: &str| InodePayload::Inline {
        data_b64: data.into(),
    };
    let path = "repo/.git/worktrees/other/empty";
    let seed = |copy: &Copy, size, data: &str| {
        copy.vfs
            .seed_remote_file(path, 0o644, size, payload(data), None, false)
            .unwrap();
    };
    seed(&copy, 0, "");
    let other = WorkspaceName::new("other").unwrap();
    let plan = TreePlan::of_worktree(&copy.vfs, &other).unwrap().unwrap();
    // The store has another version by the time the files are noted.
    seed(&copy, 1, "eA==");
    let place = |copy: &Copy, plan: &TreePlan| {
        let (disk, progress) = (copy.disk(), Progress::default());
        let placing = Placing {
            vfs: &copy.vfs,
            disk: &disk,
            tasks: copy.runtime.handle(),
            progress: &progress,
            stop: &copy.stop,
            clock: &copy.clock,
        };
        placing.bring_worktree(plan, &other)
    };
    let failed = place(&copy, &plan).unwrap_err();
    assert!(matches!(failed, SpaceError::Conflict { .. }), "{failed}");
    assert!(!copy.at("repo/.git/worktrees/other").exists());
    assert!(!copy.at(".kleya/new").exists());
    let plan = TreePlan::of_worktree(&copy.vfs, &other).unwrap().unwrap();
    place(&copy, &plan).unwrap();
    assert!(copy.at("repo/.git/worktrees/other/empty").exists());
    copy.place(&super::local_copy_support::workspace("other"))
        .unwrap();
    copy.settled_pass();
}

/// On a mount, no listing shows them to Git. On the disk nothing can hide them, and Git takes
/// `._pack-<id>.idx` for a pack.
#[test]
fn attributes_that_a_listing_hides_from_git_do_not_reach_the_disk() {
    const ATTRIBUTES: [u8; 8] = [0, 5, 0x16, 7, 0, 2, 0, 0];
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    copy.git("ws/dev", &["init", "-q", "clone"]);
    copy.write("ws/dev/clone/.git/refs/heads/topic/x", "");
    copy.settled_pass();
    assert_eq!(copy.end(&dev()), [""; 0]);
    let hidden = [
        "clone/.git/objects/pack/._pack-1.idx",
        "clone/.git/refs/heads/topic/._x",
    ];
    for path in hidden.iter().chain(&["clone/._shown"]) {
        put_in_store(&copy, &format!("ws/dev/{path}"), &ATTRIBUTES);
    }
    put_in_store(&copy, "ws/dev/clone/.git/objects/pack/._mine", b"mine");

    copy.place(&dev()).unwrap();
    let on_disk = copy.on_disk(&dev());
    for path in hidden {
        assert!(!on_disk.contains_key(path), "{path}");
        assert!(copy.stored(&dev()).contains_key(path), "{path}");
    }
    assert!(on_disk.contains_key("clone/._shown"));
    assert!(on_disk.contains_key("clone/.git/objects/pack/._mine"));
    // That they are not on the disk does not mean that they were deleted, nor do they keep the
    // directory that they are in.
    let report = copy.settled_pass();
    assert_eq!((report.edits, report.edited.len()), (0, 0));
    fs::remove_dir_all(copy.at("ws/dev/clone/.git/refs/heads/topic")).unwrap();
    copy.settled_pass();
    let stored = copy.stored(&dev());
    assert!(stored.contains_key(hidden[0]));
    assert!(!stored.keys().any(|path| path.contains("heads/topic")));
    // Nothing of them is in the way of the end of the copy.
    assert_eq!(copy.end(&dev()), [""; 0]);
}

/// Store a file as a client of a mount does.
fn put_in_store(copy: &Copy, path: &str, content: &[u8]) {
    let (dir, name) = path.rsplit_once('/').unwrap();
    let dir = copy.vfs.lookup_rel_path(dir).unwrap().unwrap();
    let how = CreateHow3::Unchecked(SAttr3::default());
    let written = async {
        let file = copy.vfs.create(dir, name, how).await.unwrap().ino;
        copy.vfs.write(file, 0, content).await.unwrap();
    };
    copy.runtime.block_on(written);
}
