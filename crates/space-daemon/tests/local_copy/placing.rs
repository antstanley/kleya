//! From the store to the disk.

use super::local_copy_support::{dev, disk_dir, Copy, Stored};
use space_core::{
    local_copy::{PassPurpose, TreeState},
    model::{InodePayload, WorkspaceName},
    SpaceError,
};
use space_daemon::local_copy::{
    disk::Disk,
    pass::Stop,
    place::{check_room, Placing, Progress, TreePlan},
};
use space_nfs::{DiskTree, VolumeSpace};
use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::{symlink, MetadataExt, PermissionsExt},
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
    copy.place_for(&DiskTree::Repository, &[dev()]).unwrap();
    copy.place(&dev()).unwrap();
    for tree in &trees {
        let noted = copy.vfs.noted_files(tree).unwrap();
        assert!(noted.len() > 4 && noted.values().all(|noted| noted.is_settled));
    }
    let report = copy.settled_pass();
    assert_eq!((report.edits, report.first_edit), (0, None));
    // The worktree came back with it.
    assert_eq!(copy.git("ws/dev", &["branch", "--show-current"]), "dev");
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
    let held = BTreeSet::from([WorkspaceName::new("other").unwrap()]);
    let plans = [TreePlan::new(&copy.vfs, tree, &held).unwrap()];
    assert_eq!((plans[0].count(), plans[0].bytes()), (2, 1));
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
        let checked = check_room(&plans, &space(bytes, files));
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
    check_room(&plans, &uncounted).unwrap();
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
        placing.place_worktree(plan, &other)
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
