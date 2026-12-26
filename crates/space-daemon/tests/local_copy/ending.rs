//! The end of a copy, and of one workspace of it.

use super::local_copy_support::{dev, disk_dir, Copy, Stored};
use space_core::local_copy::TreeState;
use space_daemon::local_copy::end::delete_all;
use space_nfs::DiskTree;
use std::{
    fs,
    os::unix::{
        fs::{symlink, PermissionsExt},
        net::UnixListener,
    },
};

#[test]
fn only_files_that_the_store_has_are_deleted() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    copy.write("ws/dev/kept/stored", "stored");
    copy.write("ws/dev/gone/stored", "stored");
    copy.settled_pass();
    let same_size = "changed".len();
    assert_eq!(same_size, "changed".len());
    copy.write("ws/dev/kept/new", "new");
    copy.write("ws/dev/changed", "x");
    copy.write("ws/dev/kept/.jj/x", "x");
    copy.write("ws/dev/target/deep/x", "build");
    fs::set_permissions(
        copy.at("ws/dev/target/deep"),
        fs::Permissions::from_mode(0o500),
    )
    .unwrap();
    let _socket = UnixListener::bind(copy.at("ws/dev/gone/s")).unwrap();
    symlink("/etc", copy.at("ws/dev/link")).unwrap();

    let mut kept = copy.end(&dev());
    kept.sort();
    let place = ".kleya/ended/ws/dev";
    let expected = ["changed", "kept/.jj", "kept/new", "link"];
    // A directory that nobody has stored is named only if nothing in it is.
    let expected: Vec<String> = expected.map(|path| format!("{place}/{path}")).into();
    let jj = format!("{place}/kept/.jj/x");
    let expected: Vec<String> = expected
        .into_iter()
        .map(|path| {
            if path.ends_with("/.jj") {
                jj.clone()
            } else {
                path
            }
        })
        .collect();
    assert_eq!(kept, expected);
    assert!(!copy.at("ws/dev").exists());
    assert!(!copy.at(place).join("gone").exists() && !copy.at(place).join("target").exists());
    assert!(!copy.at(place).join("kept/stored").exists());
    assert_eq!(copy.state(&dev()), Some(TreeState::Ended));
    assert!(fs::metadata("/etc/passwd").is_ok());
    // The store keeps what it had.
    assert_eq!(copy.stored(&dev())["kept/stored"], Stored::text("stored"));
}

#[test]
fn a_workspace_ends_with_its_worktree_and_the_repository_stays() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    let stored = copy.stored(&DiskTree::Repository);
    assert!(stored.contains_key(".git/worktrees/dev/HEAD"));
    assert_eq!(copy.end(&dev()), [""; 0]);
    assert!(!copy.at("repo/.git/worktrees/dev").exists());
    copy.git("repo", &["fsck"]);
    // The next pass does not take that for a deletion.
    copy.settled_pass();
    let after = copy.vfs.files_for_disk(&DiskTree::Repository).unwrap();
    assert!(after
        .iter()
        .any(|file| file.path == ".git/worktrees/dev/HEAD"));
    copy.place(&dev()).unwrap();
}

#[test]
fn an_edit_of_the_index_after_the_last_pass_stays() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    copy.write("ws/dev/a", "a");
    copy.settled_pass();
    copy.git("ws/dev", &["add", "a"]);
    let kept = copy.end(&dev());
    assert!(
        kept.contains(&"repo/.git/worktrees/dev/index".to_owned()),
        "{kept:?}"
    );
    assert!(copy.at("repo/.git/worktrees/dev/index").exists());
}

#[test]
fn everything_of_a_copy_can_be_given_up_and_nothing_else() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    copy.write("ws/dev/a/b", "not stored");
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("x"), "x").unwrap();
    symlink(&outside, copy.at("ws/dev/link")).unwrap();
    fs::set_permissions(copy.at("ws/dev/a"), fs::Permissions::from_mode(0o000)).unwrap();
    // Nobody can look into it, so nobody can say that it is empty.
    let disk = copy.disk();
    assert!(delete_all(&disk, "ws").is_err());
    fs::set_permissions(copy.at("ws/dev/a"), fs::Permissions::from_mode(0o500)).unwrap();
    space_daemon::local_copy::place::with_open_dir(&disk, "", || {
        delete_all(&disk, "ws").unwrap();
        Ok(())
    })
    .unwrap();
    assert!(!copy.at("ws").exists() && outside.join("x").exists());
    copy.trees.clear();
}
