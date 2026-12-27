use super::*;
use std::{
    cell::Cell,
    fs,
    os::unix::fs::{symlink, PermissionsExt as _},
    path::Path,
};

fn dir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

fn open(path: &Path) -> File {
    File::open(path).unwrap()
}

/// Names of the form `.aside-<n>`.
fn counted(count: &Cell<usize>) -> impl Fn() -> io::Result<CString> + '_ {
    move || {
        count.set(count.get() + 1);
        Ok(CString::new(format!(".aside-{}", count.get())).unwrap())
    }
}

fn remove_plain(top: &Path, name: &CStr) -> io::Result<()> {
    let count = Cell::new(0);
    let aside = counted(&count);
    remove(&open(top), name, &aside)
}

/// Create `depth` directories in one another below `top/d`, with a file in the last one.
fn nest(top: &Path, depth: usize) {
    let mut path = top.to_path_buf();
    for _ in 0..depth {
        path.push("d");
        fs::create_dir(&path).unwrap();
    }
    fs::write(path.join("file"), "x").unwrap();
}

#[test]
fn a_link_is_removed_and_what_it_leads_to_stays() {
    let (top, outside) = (dir(), dir());
    fs::write(outside.path().join("kept"), "kept").unwrap();
    let inside = top.path().join("ws/a");
    fs::create_dir_all(&inside).unwrap();
    let mode = || fs::metadata(outside.path().join("kept")).unwrap().mode();
    let before = mode();
    symlink(outside.path(), inside.join("dir")).unwrap();
    symlink(outside.path().join("kept"), inside.join("file")).unwrap();
    fs::hard_link(outside.path().join("kept"), inside.join("hard")).unwrap();
    symlink(outside.path(), top.path().join("link")).unwrap();
    remove_plain(top.path(), c"ws").unwrap();
    remove_plain(top.path(), c"link").unwrap();
    remove_plain(top.path(), c"missing").unwrap();
    assert_eq!(fs::read_dir(top.path()).unwrap().count(), 0);
    let kept = fs::read_to_string(outside.path().join("kept")).unwrap();
    assert_eq!(kept, "kept");
    assert_eq!(mode(), before);
}

#[test]
fn a_directory_that_becomes_a_link_is_not_followed() {
    let (top, outside) = (dir(), dir());
    fs::write(outside.path().join("kept"), "kept").unwrap();
    fs::create_dir(top.path().join("ws")).unwrap();
    let level = Level::enter(
        &open(top.path()),
        c"ws",
        open(top.path()).metadata().unwrap().dev(),
    );
    let level = level.unwrap();
    // It was a directory when it was listed.
    symlink(outside.path(), top.path().join("ws/swapped")).unwrap();
    let dev = level.dir.metadata().unwrap().dev();
    let before = fs::metadata(outside.path()).unwrap().mode();
    let below = remove_entry(&level.dir, c"swapped", Some(true), dev).unwrap();
    assert!(below.is_none() && !top.path().join("ws/swapped").is_symlink());
    assert!(outside.path().join("kept").exists());
    assert_eq!(fs::metadata(outside.path()).unwrap().mode(), before);
    remove_plain(top.path(), c"ws").unwrap();
    assert!(outside.path().join("kept").exists());
}

#[test]
fn a_directory_without_rights_is_deleted() {
    let top = dir();
    for (name, mode) in [("closed", 0o000), ("read-only", 0o500), ("search", 0o100)] {
        let path = top.path().join("ws").join(name);
        fs::create_dir_all(path.join("below")).unwrap();
        fs::write(path.join("below/file"), "x").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    }
    remove_plain(top.path(), c"ws").unwrap();
    assert!(!top.path().join("ws").exists());
}

#[test]
fn a_deep_tree_is_moved_up_and_needs_few_open_files() {
    let limit = HOST_FILES_OPEN_DIRS_MAX;
    for (depth, moved) in [(limit - 1, 0), (limit, 0), (limit + 1, 1)] {
        let top = dir();
        nest(top.path(), depth);
        let count = Cell::new(0);
        remove(&open(top.path()), c"d", &counted(&count)).unwrap();
        assert_eq!(count.get(), moved, "{depth}");
        assert_eq!(fs::read_dir(top.path()).unwrap().count(), moved, "{depth}");
        assert!(!top.path().join("d").exists());
    }
}

#[test]
fn what_cannot_be_moved_up_stays_and_is_an_error() {
    let top = dir();
    nest(top.path(), HOST_FILES_OPEN_DIRS_MAX + 1);
    fs::write(top.path().join("d/beside"), "x").unwrap();
    let full = || Err(io::Error::from(io::ErrorKind::StorageFull));
    let failed = remove(&open(top.path()), c"d", &full).unwrap_err();
    assert_eq!(failed.kind(), io::ErrorKind::StorageFull);
    assert!(top.path().join("d").exists());
    assert!(!top.path().join("d/beside").exists(), "the rest is deleted");
}

#[test]
fn a_directory_that_is_written_to_is_emptied_so_many_times() {
    let limit = HOST_FILES_DELETE_PASSES_MAX;
    for (writes, is_gone) in [(limit - 1, true), (limit, false), (limit + 1, false)] {
        let top = dir();
        let path = top.path().join("ws");
        fs::create_dir(&path).unwrap();
        let top_file = open(top.path());
        let dev = top_file.metadata().unwrap().dev();
        let mut level = Level::enter(&top_file, c"ws", dev).unwrap();
        // A program writes a file before each attempt to remove the directory.
        let mut removed = Ok(false);
        for write in 0..=writes {
            for (name, told) in std::mem::take(&mut level.waiting) {
                assert!(remove_entry(&level.dir, &name, told, dev)
                    .unwrap()
                    .is_none());
            }
            if write < writes {
                fs::write(path.join("new"), "x").unwrap();
            }
            removed = level.leave(&top_file);
            if !matches!(removed, Ok(false)) {
                break;
            }
        }
        assert_eq!(matches!(removed, Ok(true)), is_gone, "{writes}");
        assert_eq!(!path.exists(), is_gone, "{writes}");
    }
}

#[test]
fn a_file_with_two_names_counts_once_and_links_are_not_followed() {
    let (top, outside) = (dir(), dir());
    fs::write(outside.path().join("big"), vec![1; 1 << 20]).unwrap();
    let sub = top.path().join("a");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("one"), vec![1; 100_000]).unwrap();
    let mut always = || true;
    let single = measure(open(top.path()), &mut always).unwrap();
    assert!(single.complete && single.bytes >= 100_000);
    fs::hard_link(sub.join("one"), top.path().join("two")).unwrap();
    symlink(outside.path(), top.path().join("link")).unwrap();
    let linked = measure(open(top.path()), &mut always).unwrap();
    assert!(linked.complete);
    assert!(
        linked.bytes < single.bytes + 50_000,
        "{linked:?} {single:?}"
    );
}

#[test]
fn a_count_that_is_stopped_or_too_deep_is_a_lower_bound() {
    let top = dir();
    for name in ["a", "b", "c"] {
        fs::write(top.path().join(name), vec![1; 10_000]).unwrap();
    }
    let mut left = 2;
    let mut twice = || {
        left -= 1;
        left >= 0
    };
    let part = measure(open(top.path()), &mut twice).unwrap();
    let whole = measure(open(top.path()), &mut || true).unwrap();
    assert!(!part.complete && whole.complete);
    assert!(0 < part.bytes && part.bytes < whole.bytes);
    // The directory that is counted is open too.
    let limit = HOST_FILES_OPEN_DIRS_MAX;
    for (open_dirs, complete) in [(limit - 1, true), (limit, true), (limit + 1, false)] {
        let top = dir();
        nest(top.path(), open_dirs - 1);
        let size = measure(open(top.path()), &mut || true).unwrap();
        assert_eq!(size.complete, complete, "{open_dirs}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_mount_is_not_entered_either_without_the_newer_call() {
    let root = open(Path::new("/"));
    assert_eq!(open_and_compare(&root, c"proc").unwrap_err(), Errno::EXDEV);
    assert_eq!(open_same_mount(&root, c"proc").unwrap_err(), Errno::EXDEV);
    let top = dir();
    fs::create_dir(top.path().join("ws")).unwrap();
    open_and_compare(&open(top.path()), c"ws").unwrap();
}
