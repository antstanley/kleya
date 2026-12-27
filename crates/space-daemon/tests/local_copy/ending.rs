//! The end of a copy, and of one workspace of it.

use super::{
    disk_support::Mapped,
    local_copy_support::{dev, disk_dir, Copy, Stored},
};
use space_core::local_copy::TreeState;
use space_daemon::local_copy::end::delete_all;
use space_nfs::DiskTree;
use std::{
    ffi::OsStr,
    fs::{self, File},
    os::unix::{
        ffi::OsStrExt,
        fs::{symlink, MetadataExt, PermissionsExt},
        io::AsRawFd,
        net::UnixListener,
    },
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    thread,
};

#[test]
fn only_files_that_the_store_has_are_deleted() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    copy.write("ws/dev/kept/stored", "stored");
    copy.write("ws/dev/gone/stored", "stored");
    copy.settled_pass();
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
    let disk = copy.disk();
    space_daemon::local_copy::place::with_open_dir(&disk, "", || {
        delete_all(&disk, "ws").unwrap();
        Ok(())
    })
    .unwrap();
    assert!(!copy.at("ws").exists() && outside.join("x").exists());
    copy.trees.clear();
}

/// Whether a write after the last pass that no time shows kept the file from being deleted. If
/// another write-back has made it show, this proves nothing.
fn a_hidden_write_keeps_its_file() -> bool {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    copy.write("ws/dev/a", "0bc");
    copy.write("ws/dev/b", "same");
    let mut program = Mapped::new(&copy.at("ws/dev/a"));
    program.write('1');
    copy.settled_pass();
    let changed_at = |path: &str| {
        let found = fs::metadata(copy.at(path)).unwrap();
        (found.ctime(), found.ctime_nsec())
    };
    let before = changed_at("ws/dev/a");
    program.write('2');
    let is_hidden = changed_at("ws/dev/a") == before;
    let place = ".kleya/ended/ws/dev/a";
    assert_eq!(copy.end(&dev()), [place]);
    assert_eq!(fs::read(copy.at(place)).unwrap(), b"2bc");
    is_hidden
}

#[test]
fn a_write_after_the_last_pass_that_no_time_shows_keeps_its_file() {
    let mut attempts = 0..50;
    assert!(attempts.any(|_| a_hidden_write_keeps_its_file()));
}

#[test]
fn an_end_that_had_only_its_state_left_to_remove_can_be_repeated() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    copy.settled_pass();
    copy.write("ws/dev/a", "not stored");
    let kept = ".kleya/ended/ws/dev/a";
    assert_eq!(copy.end(&dev()), [kept]);
    // As after a crash between the last file and the state.
    fs::remove_dir_all(copy.at(".kleya/ended/ws/dev")).unwrap();
    copy.trees.insert(dev(), "ws/dev".into());
    assert_eq!(copy.end(&dev()), [""; 0]);
    assert_eq!(copy.state(&dev()), None);
    copy.place(&dev()).unwrap();
}

#[test]
fn a_name_that_is_not_utf_8_stays() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    let name = OsStr::from_bytes(b"\xff");
    fs::write(copy.at("ws/dev").join(name), "x").unwrap();
    assert_eq!(copy.end(&dev()), [".kleya/ended/ws/dev/\u{fffd}"]);
    let left = copy.at(".kleya/ended/ws/dev").join(name);
    assert_eq!(fs::read(left).unwrap(), b"x");
}

/// A program can have the directory open, so that hiding it does not stop the program.
#[test]
fn an_end_beside_a_program_that_goes_on_writing_deletes_nothing_that_is_not_stored() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    for i in 0..300 {
        copy.write(&format!("ws/dev/d{}/old{i}", i % 10), "old");
    }
    copy.settled_pass();
    let open = File::open(copy.at("ws/dev")).unwrap();
    let is_done = Arc::new(AtomicBool::new(false));
    let count = Arc::new(AtomicUsize::new(0));
    let program = thread::spawn({
        let (is_done, count) = (Arc::clone(&is_done), Arc::clone(&count));
        move || {
            let root = std::path::PathBuf::from(format!("/proc/self/fd/{}", open.as_raw_fd()));
            let mut written = Vec::new();
            for i in 0.. {
                if is_done.load(Ordering::SeqCst) {
                    break;
                }
                let path = format!("d{}/new{i}", i % 10);
                // Its directory can be gone already.
                if fs::write(root.join(&path), i.to_string()).is_ok() {
                    written.push((path, i.to_string()));
                    count.store(written.len(), Ordering::SeqCst);
                }
                thread::sleep(std::time::Duration::from_micros(500));
            }
            written
        }
    });
    while !copy.at("ws/dev/d5/new5").exists() {
        thread::yield_now();
    }
    copy.pass();
    // The first of these can have been begun before the pass had ended, the second was not.
    let before = count.load(Ordering::SeqCst);
    while count.load(Ordering::SeqCst) < before + 2 {
        thread::yield_now();
    }
    let kept = copy.end(&dev());
    is_done.store(true, Ordering::SeqCst);
    let written = program.join().unwrap();
    let stored = copy.stored(&dev());
    let place = copy.at(".kleya/ended/ws/dev");
    let mut only_on_disk = 0;
    for (path, text) in &written {
        let is_stored = stored.get(path) == Some(&Stored::text(text));
        let is_on_disk = fs::read(place.join(path)).is_ok_and(|data| data == text.as_bytes());
        assert!(is_stored || is_on_disk, "{path}");
        only_on_disk += usize::from(!is_stored);
    }
    for i in 0..300 {
        let path = format!("d{}/old{i}", i % 10);
        assert_eq!(stored[&path], Stored::text("old"));
    }
    assert!(only_on_disk > 0, "it wrote nothing after the last pass");
    assert_ne!(kept, [""; 0]);
}
