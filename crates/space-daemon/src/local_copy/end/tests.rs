#![allow(clippy::unwrap_used)]

use super::*;
use std::{
    cell::{Cell, RefCell},
    fs,
    os::unix::fs::{symlink, FileExt, PermissionsExt},
    path::{Path, PathBuf},
};

/// A copy with one tree that is about to be deleted.
struct Ending {
    dir: tempfile::TempDir,
}

impl Ending {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".kleya/ended/ws/dev/sub")).unwrap();
        let ending = Self { dir };
        fs::write(ending.at("sub/a"), "old").unwrap();
        ending
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn at(&self, path: &str) -> PathBuf {
        self.root().join(".kleya/ended/ws/dev").join(path)
    }

    fn disk(&self) -> Disk {
        Disk::open_root(self.root()).unwrap()
    }

    /// Delete the tree. A program does `at_look` when `sub/a` was looked at, and `at_compare` when
    /// it has left its path. Returns what stays.
    fn delete(&self, fate: Fate, at_look: impl Fn(), at_compare: impl Fn()) -> Vec<String> {
        let judge = |path: &str, _: &Seen| {
            if path != "sub/a" {
                return Fate::Delete;
            }
            at_look();
            fate
        };
        let compare = |_: &str, _: &Seen, file: File| {
            at_compare();
            let mut found = [0; 3];
            file.read_exact_at(&mut found, 0).unwrap();
            found == *b"old"
        };
        let disk = self.disk();
        let mut deleting = Deleting {
            disk: &disk,
            judge: &judge,
            is_stored: &compare,
            kept: Vec::new(),
            aside: Vec::new(),
        };
        let dir = disk.dir(".kleya/ended/ws/dev").unwrap();
        deleting.run(dir, "").unwrap();
        assert!(!self.root().join(LEAVING).exists());
        let kept = deleting.problems("tree").into_iter();
        kept.map(|problem| problem.path).collect()
    }
}

#[test]
fn a_file_that_is_replaced_just_after_the_last_look_stays() {
    type Program = fn(&Ending);
    let programs: [(Program, &str); 5] = [
        (|on| fs::write(on.at("sub/a"), "newer").unwrap(), "newer"),
        (|on| fs::write(on.at("sub/a"), "new").unwrap(), "new"),
        (
            |on| {
                fs::write(on.at("sub/tmp"), "new").unwrap();
                fs::rename(on.at("sub/tmp"), on.at("sub/a")).unwrap();
            },
            "new",
        ),
        (
            // The system may give the number of a deleted file to the next one, and this program
            // sets the old time.
            |on| {
                let was = fs::metadata(on.at("sub/a")).unwrap().modified().unwrap();
                fs::remove_file(on.at("sub/a")).unwrap();
                fs::write(on.at("sub/a"), "new").unwrap();
                let open = File::options().write(true).open(on.at("sub/a"));
                open.unwrap().set_modified(was).unwrap();
            },
            "new",
        ),
        (
            |on| {
                fs::remove_file(on.at("sub/a")).unwrap();
                fs::create_dir(on.at("sub/a")).unwrap();
                fs::write(on.at("sub/a/b"), "new").unwrap();
            },
            "",
        ),
    ];
    for fate in [Fate::Delete, Fate::Compare] {
        for (number, (program, text)) in programs.iter().enumerate() {
            let ending = Ending::new();
            let kept = ending.delete(fate, || program(&ending), || {});
            assert_eq!(kept, ["tree/sub/a"], "{number}");
            if text.is_empty() {
                assert_eq!(fs::read(ending.at("sub/a/b")).unwrap(), b"new");
            } else {
                let found = fs::read(ending.at("sub/a")).unwrap();
                assert_eq!(found, text.as_bytes(), "{number}");
            }
        }
    }
}

#[test]
fn a_file_that_is_as_it_was_seen_goes() {
    for fate in [Fate::Delete, Fate::Compare] {
        let ending = Ending::new();
        assert_eq!(ending.delete(fate, || {}, || {}), [""; 0]);
        assert!(!ending.at("sub").exists());
        let ending = Ending::new();
        let delete = || fs::remove_file(ending.at("sub/a")).unwrap();
        assert_eq!(ending.delete(fate, delete, || {}), [""; 0]);
        assert!(!ending.at("sub").exists());
    }
}

#[test]
fn a_file_that_comes_while_the_old_one_is_compared_stays() {
    let ending = Ending::new();
    let create = || fs::write(ending.at("sub/a"), "new").unwrap();
    let kept = ending.delete(Fate::Compare, || {}, create);
    assert_eq!(kept, ["tree/sub"]);
    assert_eq!(fs::read(ending.at("sub/a")).unwrap(), b"new");
}

/// It wrote to the old file, and then put another one there.
#[test]
fn two_versions_that_the_store_lacks_both_stay() {
    let ending = Ending::new();
    let has_written = Cell::new(false);
    let write = || {
        fs::write(ending.at("sub/a"), "1st").unwrap();
        has_written.set(true);
    };
    let old = RefCell::new(None);
    let look = || *old.borrow_mut() = Some(File::options().write(true).open(ending.at("sub/a")));
    let replace = || {
        let old = old.borrow_mut().take().unwrap().unwrap();
        old.write_all_at(b"1st", 0).unwrap();
        write();
        fs::write(ending.at("sub/a"), "2nd").unwrap();
    };
    let kept = ending.delete(Fate::Compare, look, replace);
    assert!(has_written.get());
    assert_eq!(kept, ["tree/sub/a", ".kleya/ended/kept-1"]);
    assert_eq!(fs::read(ending.at("sub/a")).unwrap(), b"2nd");
    let aside = ending.root().join(".kleya/ended/kept-1");
    assert_eq!(fs::read(aside).unwrap(), b"1st");
}

#[test]
fn a_file_that_nothing_is_known_of_is_set_aside_beside_others() {
    let ending = Ending::new();
    for number in 1..=3 {
        fs::write(ending.root().join(LEAVING), number.to_string()).unwrap();
        keep_leaving(&ending.disk()).unwrap();
        let aside = ending.root().join(format!(".kleya/ended/kept-{number}"));
        assert_eq!(fs::read(aside).unwrap(), number.to_string().as_bytes());
    }
    keep_leaving(&ending.disk()).unwrap();
    assert!(!ending.root().join(".kleya/ended/kept-4").exists());
}

#[test]
fn no_more_files_are_set_aside_than_there_are_names() {
    for (there, is_allowed) in [
        (COPY_KEPT_ASIDE_MAX - 2, true),
        (COPY_KEPT_ASIDE_MAX - 1, true),
        (COPY_KEPT_ASIDE_MAX, false),
    ] {
        let ending = Ending::new();
        for number in 1..=there {
            let aside = ending.root().join(format!(".kleya/ended/kept-{number}"));
            symlink("x", aside).unwrap();
        }
        fs::write(ending.root().join(LEAVING), "x").unwrap();
        assert_eq!(keep_leaving(&ending.disk()).is_ok(), is_allowed, "{there}");
        // What cannot be kept elsewhere stays.
        assert_eq!(ending.root().join(LEAVING).exists(), !is_allowed);
    }
}

#[test]
fn a_link_and_a_file_that_its_owner_may_not_write_go_as_well() {
    let ending = Ending::new();
    symlink("a", ending.at("sub/link")).unwrap();
    fs::set_permissions(ending.at("sub/a"), fs::Permissions::from_mode(0o0)).unwrap();
    assert_eq!(ending.delete(Fate::Delete, || {}, || {}), [""; 0]);
    assert!(!ending.at("sub").exists());
}

#[test]
fn a_directory_is_set_aside_with_what_is_left_in_it() {
    let ending = Ending::new();
    let kept = |disk: &Disk| -> Vec<String> {
        let problems = kept_aside(disk).unwrap();
        let named = problems.named().iter();
        named.map(|problem| problem.path.clone()).collect()
    };
    assert_eq!(kept(&ending.disk()), [""; 0]);
    let place = ".kleya/ended/ws/dev";
    set_dir_aside(&ending.disk(), place).unwrap();
    assert!(!ending.root().join(place).exists());
    assert_eq!(kept(&ending.disk()), [".kleya/ended/kept-1/sub/a"]);
    // It is no error if nothing is there.
    set_dir_aside(&ending.disk(), place).unwrap();
    assert!(!ending.root().join(".kleya/ended/kept-2").exists());

    // Its directories go once the user has taken the last file out of them.
    fs::remove_file(ending.root().join(".kleya/ended/kept-1/sub/a")).unwrap();
    assert_eq!(kept(&ending.disk()), [""; 0]);
    assert!(!ending.root().join(".kleya/ended/kept-1").exists());
    fs::remove_dir_all(ending.root().join(".kleya/ended")).unwrap();
    assert_eq!(kept(&ending.disk()), [""; 0]);
}

#[test]
fn a_directory_that_finds_no_free_name_stays_where_it_is() {
    let ending = Ending::new();
    for number in 1..=COPY_KEPT_ASIDE_MAX {
        let aside = ending.root().join(format!(".kleya/ended/kept-{number}"));
        symlink("x", aside).unwrap();
    }
    assert!(set_dir_aside(&ending.disk(), ".kleya/ended/ws/dev").is_err());
    assert_eq!(fs::read(ending.at("sub/a")).unwrap(), b"old");
    let last = format!(".kleya/ended/kept-{COPY_KEPT_ASIDE_MAX}");
    fs::remove_file(ending.root().join(last)).unwrap();
    set_dir_aside(&ending.disk(), ".kleya/ended/ws/dev").unwrap();
    assert!(!ending.at("sub").exists());
}

/// A program that is still in a kept directory can create a file there at any time.
#[test]
fn a_kept_directory_is_deleted_only_while_nothing_is_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let at = |path: &str| dir.path().join(".kleya/ended").join(path);
    fs::create_dir_all(at("kept-1/empty/below")).unwrap();
    fs::create_dir_all(at("kept-2/empty")).unwrap();
    fs::write(at("kept-2/new"), "new").unwrap();
    symlink("elsewhere", at("kept-2/link")).unwrap();
    let disk = Disk::open_root(dir.path()).unwrap();
    let left = |path: &str| delete_empty(&disk, &format!(".kleya/ended/{path}")).unwrap();
    assert_eq!(left("kept-1"), Vec::<String>::new());
    assert!(!at("kept-1").exists());
    let mut kept = left("kept-2");
    kept.sort_unstable();
    let wanted = [".kleya/ended/kept-2/link", ".kleya/ended/kept-2/new"];
    assert_eq!(kept, wanted);
    assert_eq!(fs::read(at("kept-2/new")).unwrap(), b"new");
    assert!(at("kept-2/link").is_symlink());
    assert!(!at("kept-2/empty").exists());
}
