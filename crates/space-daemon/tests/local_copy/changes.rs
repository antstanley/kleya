//! From the disk to the store: files of a workspace.

use super::local_copy_support::{
    dev, disk_dir, problems, set_clock, workspace, Copy, DiskDir, Stored,
};
use nix::sys::stat::Mode;
use space_core::{
    limits::{COPY_UNSTEADY_SECONDS, FILE_BYTES_MAX},
    local_copy::{CopyProblemReason, PassPurpose},
    SpaceError,
};
use space_daemon::local_copy::reading::Paces;
use space_nfs::DiskTree;
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{symlink, FileExt, MetadataExt, PermissionsExt},
        net::UnixListener,
    },
    path::Path,
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};

fn copy_with(files: &[(&str, &str)]) -> (DiskDir, Copy) {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    for (path, text) in files {
        copy.write(&format!("ws/dev/{path}"), text);
    }
    copy.settled_pass();
    copy.assert_same();
    (dir, copy)
}

#[test]
fn every_kind_of_change_is_in_the_store_after_a_pass() {
    let (_dir, mut copy) = copy_with(&[
        ("same", "1"),
        ("edited", "1"),
        ("deleted", "1"),
        ("renamed", "1"),
        ("to dir", "1"),
        ("d/below", "1"),
        ("e/below", "1"),
        ("e/f/g", "1"),
        ("to link", "1"),
        ("Case", "1"),
        ("case", "2"),
    ]);
    let root = copy.at("ws/dev");
    let at = |path: &str| root.join(path);
    copy.write("ws/dev/edited", "22");
    fs::remove_file(at("deleted")).unwrap();
    fs::rename(at("renamed"), at("new name")).unwrap();
    fs::remove_file(at("to dir")).unwrap();
    copy.write("ws/dev/to dir/x/y", "3");
    fs::remove_dir_all(at("d")).unwrap();
    fs::write(at("d"), "a file now").unwrap();
    fs::remove_dir_all(at("e")).unwrap();
    symlink("same", at("e")).unwrap();
    fs::remove_file(at("to link")).unwrap();
    symlink("/etc/passwd", at("to link")).unwrap();
    fs::create_dir(at("empty")).unwrap();
    fs::set_permissions(at("same"), fs::Permissions::from_mode(0o700)).unwrap();
    fs::hard_link(at("case"), at("another name")).unwrap();
    copy.write("ws/dev/target/ignored", "x");

    let report = copy.settled_pass();
    assert!(report.edits > 10 && report.edited.contains_key(&dev()));
    fs::remove_dir_all(copy.at("ws/dev/target")).unwrap();
    copy.assert_same();
    assert_eq!(copy.settled_pass().edits, 0);
}

#[test]
fn a_background_pass_finds_the_same_and_needs_a_second_listing_only_for_removals() {
    let (_dir, mut copy) = copy_with(&[("a", "1"), ("b", "1")]);
    copy.write("ws/dev/a", "22");
    assert_eq!(copy.background().edits, 1);
    fs::rename(copy.at("ws/dev/b"), copy.at("ws/dev/c")).unwrap();
    assert_eq!(copy.background().edits, 2);
    copy.assert_same();
    assert_eq!(copy.background().edits, 0);
}

#[test]
fn a_file_with_its_old_size_and_time_is_noticed() {
    let (_dir, mut copy) = copy_with(&[("a", "old"), ("b", "old")]);
    let root = copy.at("ws/dev");
    let at = |path: &str| root.join(path);
    let times = |path: &str| {
        let time = fs::metadata(at(path)).unwrap().modified().unwrap();
        fs::FileTimes::new().set_modified(time)
    };
    // In place, and by a rename.
    let was = times("a");
    let file = OpenOptions::new().write(true).open(at("a")).unwrap();
    file.write_at(b"new", 0).unwrap();
    file.set_times(was).unwrap();
    let was = times("b");
    fs::write(at("tmp"), "new").unwrap();
    File::options()
        .write(true)
        .open(at("tmp"))
        .unwrap()
        .set_times(was)
        .unwrap();
    fs::rename(at("tmp"), at("b")).unwrap();
    assert_eq!(copy.background().edits, 2);
    copy.assert_same();
}

/// A program that writes to a file through a mapping, one byte for each line it gets.
pub struct Mapped(Child);

impl Mapped {
    pub fn new(path: &Path) -> Self {
        let program = "import mmap,sys\n\
            f=open(sys.argv[1],'r+b')\n\
            m=mmap.mmap(f.fileno(),0)\n\
            for line in sys.stdin:\n\
            \x20m[0]=ord(line[0])\n\
            \x20print('ok',flush=True)\n";
        let child = Command::new("python3")
            .args(["-c", program])
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self(child)
    }

    pub fn write(&mut self, byte: char) {
        writeln!(self.0.stdin.as_mut().unwrap(), "{byte}").unwrap();
        let mut said = [0; 3];
        let out = self.0.stdout.as_mut().unwrap();
        out.read_exact(&mut said).unwrap();
        assert_eq!(&said, b"ok\n");
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}

fn stored(copy: &Copy, path: &str) -> String {
    let Stored::File(data) = copy.stored(&dev())[path].clone() else {
        panic!("{path} is no file");
    };
    String::from_utf8(data).unwrap()
}

/// Whether writes that no time shows were found. Another write-back of the volume, such as that of
/// a test beside this one, can make them show, and then this proves nothing.
fn hidden_writes_are_found() -> bool {
    let (_dir, mut copy) = copy_with(&[("a", "0bc")]);
    let mut program = Mapped::new(&copy.at("ws/dev/a"));
    program.write('1');
    copy.background();
    assert_eq!(stored(&copy, "a"), "1bc");
    // The page is open for writes that nobody sees.
    let changed_at = |copy: &Copy| {
        let found = fs::metadata(copy.at("ws/dev/a")).unwrap();
        (found.ctime(), found.ctime_nsec())
    };
    let before = changed_at(&copy);
    program.write('2');
    copy.background();
    let in_background = stored(&copy, "a");
    if changed_at(&copy) != before {
        return false;
    }
    assert_eq!(in_background, "1bc");
    copy.settled_pass();
    assert_eq!(stored(&copy, "a"), "2bc");

    // Settling reads it as well, and then every write shows.
    program.write('3');
    let settled = copy.settle();
    if changed_at(&copy) != before {
        return false;
    }
    assert!(settled > 0);
    assert_eq!(stored(&copy, "a"), "3bc");
    for byte in ['4', '5'] {
        program.write(byte);
        // A file is not read again at once, and is named until then.
        while !problems(&copy.background()).is_empty() {
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(stored(&copy, "a"), format!("{byte}bc"));
        copy.settle();
    }
    true
}

#[test]
fn writes_through_a_mapping_are_found_by_an_awaited_pass_and_after_settling_by_any() {
    let mut attempts = 0..50;
    assert!(attempts.any(|_| hidden_writes_are_found()));
}

#[test]
fn a_settled_file_is_not_read_by_a_pass_that_waits() {
    let (_dir, mut copy) = copy_with(&[("a", "1")]);
    let unsettled = |copy: &Copy| {
        let noted = copy.vfs.noted_files(&dev()).unwrap();
        noted
            .values()
            .filter(|it| !it.is_settled && !it.state.kind.is_dir())
            .count()
    };
    assert!(unsettled(&copy) > 0);
    assert!(copy.settle() > 0);
    assert_eq!(unsettled(&copy), 0);
    assert_eq!(copy.settle(), 0);
    copy.write("ws/dev/a", "2");
    copy.settled_pass();
    assert_eq!(unsettled(&copy), 1);
}

#[test]
fn what_cannot_be_stored_is_named_and_does_not_hold_up_the_rest() {
    use CopyProblemReason as Why;
    let (_dir, mut copy) = copy_with(&[("a", "1"), ("b", "1"), ("c", "1"), ("d", "1")]);
    let root = copy.at("ws/dev");
    let at = |path: &str| root.join(path);
    // Each of these is a file that the store has under another name, which has to stay.
    let bad_name = Path::new(OsStr::from_bytes(b"ws/dev/\xff")).to_owned();
    fs::rename(at("a"), copy.record.path.join(bad_name)).unwrap();
    copy.write("ws/dev/.jj/x", "x");
    fs::rename(at("b"), at(".jj/b")).unwrap();
    fs::rename(at("c"), at("locked")).unwrap();
    fs::write(at("locked"), "more").unwrap();
    fs::set_permissions(at("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    // While it is open, no file that comes now gets its number and is taken for it.
    let _deleted = File::open(at("d")).unwrap();
    fs::remove_file(at("d")).unwrap();
    File::create(at("huge"))
        .unwrap()
        .set_len(FILE_BYTES_MAX + 1)
        .unwrap();
    let _socket = UnixListener::bind(at("socket")).unwrap();
    nix::unistd::mkfifo(&at("pipe"), Mode::S_IRWXU).unwrap();
    fs::create_dir(at("closed")).unwrap();
    fs::write(at("closed/x"), "x").unwrap();
    fs::set_permissions(at("closed"), fs::Permissions::from_mode(0o000)).unwrap();
    copy.write("ws/dev/fine", "x");

    let report = copy.pass();
    let mut found = problems(&report);
    found.sort_by_key(|(_, path)| *path);
    let expected = [
        (Why::Jj, "ws/dev/.jj"),
        (Why::Unreadable, "ws/dev/closed"),
        (Why::TooLarge, "ws/dev/huge"),
        (Why::Unreadable, "ws/dev/locked"),
        (Why::NoContent, "ws/dev/pipe"),
        (Why::NoContent, "ws/dev/socket"),
        (Why::UnsupportedName, "ws/dev/\u{fffd}"),
    ];
    assert_eq!(found, expected);
    assert!(report.problems.loses_content());
    let stored = copy.stored(&dev());
    for path in ["a", "b", "c", "fine"] {
        assert!(stored.contains_key(path), "{path} stays");
    }
    assert!(!stored.contains_key("d") && !stored.contains_key("locked"));
    for path in ["closed", "locked"] {
        fs::set_permissions(at(path), fs::Permissions::from_mode(0o700)).unwrap();
    }
}

#[test]
fn a_replaced_name_is_no_real_one() {
    let (_dir, mut copy) = copy_with(&[("\u{fffd}", "real")]);
    for name in [&b"ws/dev/\xff"[..], b"ws/dev/\xfe"] {
        let path = copy.record.path.join(OsStr::from_bytes(name));
        fs::write(path, "other").unwrap();
    }
    let report = copy.pass();
    assert_eq!(report.problems.count(), 1, "two files with one shown name");
    assert_eq!(stored(&copy, "\u{fffd}"), "real");
    fs::remove_file(copy.at("ws/dev/\u{fffd}")).unwrap();
    copy.pass();
    assert!(!copy.stored(&dev()).contains_key("\u{fffd}"));
}

#[test]
fn a_path_with_too_many_names_is_named_and_the_others_are_stored() {
    let (_dir, mut copy) = copy_with(&[]);
    // `ws/dev` are two of 128 names.
    let deepest = ["d"; 125].join("/");
    copy.write(&format!("ws/dev/{deepest}/fits"), "x");
    copy.settled_pass();
    copy.write(&format!("ws/dev/{deepest}/e/does not"), "x");
    let report = copy.pass();
    let too_deep = format!("ws/dev/{deepest}/e/does not");
    assert_eq!(
        problems(&report),
        [(CopyProblemReason::UnsupportedName, too_deep.as_str())]
    );
    assert!(copy.stored(&dev()).contains_key(&format!("{deepest}/fits")));
}

#[test]
fn a_tree_a_copy_or_a_disk_that_is_gone_deletes_nothing() {
    let (dir, mut copy) = copy_with(&[("a", "1")]);
    let before = (copy.stored(&dev()), copy.stored(&DiskTree::Repository));
    let away = dir.path().join("away");
    for path in ["ws/dev", "repo", "repo/.git", ".kleya/copy-id", ""] {
        let from = copy.at(path);
        let above = if path.is_empty() {
            dir.path().to_owned()
        } else {
            from.parent().unwrap().to_owned()
        };
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions();
        let (was, own) = (mode(&above), mode(&from));
        fs::set_permissions(&above, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&from, fs::Permissions::from_mode(0o700)).unwrap();
        fs::rename(&from, &away).unwrap();
        for with_empty in [false, true] {
            if with_empty {
                fs::create_dir_all(&from).unwrap();
            }
            for purpose in [PassPurpose::Awaited, PassPurpose::Background] {
                let failed = copy.try_pass(purpose);
                // An empty directory of a workspace is one that a program has emptied.
                if path == "ws/dev" && with_empty {
                    continue;
                }
                let failed = failed.map(|_| ()).unwrap_err();
                assert!(
                    matches!(failed, SpaceError::Validation { .. }),
                    "{path}: {failed}"
                );
            }
        }
        fs::remove_dir_all(&from).unwrap();
        fs::rename(&away, &from).unwrap();
        fs::set_permissions(&from, own).unwrap();
        fs::set_permissions(&above, was).unwrap();
        copy.settled_pass();
        assert_eq!(
            (copy.stored(&dev()), copy.stored(&DiskTree::Repository)),
            before
        );
    }
}

/// While a program moves files between directories, and between workspaces, every pass has each of
/// them under a name that it had.
#[test]
fn a_file_that_is_renamed_during_a_pass_is_never_lost() {
    const FILES: usize = 60;
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    let other = workspace("other");
    copy.place(&other).unwrap();
    let places = ["ws/dev/a", "ws/other/z", "ws/dev/m"];
    for place in places {
        fs::create_dir_all(copy.at(place)).unwrap();
    }
    for file in 0..FILES {
        copy.write(&format!("ws/dev/a/{file}"), file.to_string());
    }
    copy.pass();
    let is_done = Arc::new(AtomicBool::new(false));
    let mover = thread::spawn({
        let (is_done, dirs) = (Arc::clone(&is_done), places.map(|place| copy.at(place)));
        move || {
            let mut round = 0;
            while !is_done.load(Ordering::SeqCst) {
                for file in 0..FILES {
                    let name = file.to_string();
                    let (from, to) = (&dirs[round % 3], &dirs[(round + 1) % 3]);
                    fs::rename(from.join(&name), to.join(&name)).unwrap();
                    thread::sleep(Duration::from_micros(300));
                }
                round += 1;
            }
        }
    });
    for pass in 0..60 {
        let report = copy.pass();
        let named: Vec<String> = problems(&report)
            .iter()
            .map(|(_, path)| path.rsplit('/').next().unwrap().to_owned())
            .collect();
        let mut stored = copy.stored(&dev());
        stored.extend(copy.stored(&other));
        for file in 0..FILES {
            let name = file.to_string();
            let mut files = stored.iter();
            let has = files.any(|(path, _)| path.rsplit('/').next() == Some(name.as_str()));
            assert!(has, "pass {pass} has lost {name}, and names {named:?}");
        }
    }
    is_done.store(true, Ordering::SeqCst);
    mover.join().unwrap();
    copy.settled_pass();
    copy.assert_same();
}

/// The directory can be away when it is to be stored, and back when the file in it is.
#[test]
fn a_directory_that_comes_and_goes_in_the_place_of_a_file_fails_no_pass() {
    let (_dir, mut copy) = copy_with(&[("d/a", "below")]);
    let (name, dir) = (copy.at("ws/dev/c"), copy.at("ws/dev/d"));
    for round in 0..150 {
        fs::write(&name, "file").unwrap();
        copy.pass();
        fs::remove_file(&name).unwrap();
        let is_done = Arc::new(AtomicBool::new(false));
        let program = thread::spawn({
            let (is_done, name, dir) = (Arc::clone(&is_done), name.clone(), dir.clone());
            move || {
                // A pause of the system would be longer than the time between two files.
                let wait = |micros| {
                    let begin = std::time::Instant::now();
                    while begin.elapsed() < Duration::from_micros(micros) {
                        std::hint::spin_loop();
                    }
                };
                while !is_done.load(Ordering::SeqCst) {
                    fs::rename(&dir, &name).unwrap();
                    wait(80);
                    fs::rename(&name, &dir).unwrap();
                    wait(15);
                }
            }
        });
        let passed = copy.try_pass(PassPurpose::Awaited);
        is_done.store(true, Ordering::SeqCst);
        program.join().unwrap();
        assert!(passed.is_ok(), "{round}: {passed:?}");
        copy.settled_pass();
    }
    copy.assert_same();
}

/// A file that changes on every reading keeps its last version until it was unsteady for long
/// enough, and is then stored as it was read.
#[test]
fn a_file_that_never_keeps_still_is_stored_after_a_while() {
    let (_dir, mut copy) = copy_with(&[("log", "begin\n"), ("gone", "x")]);
    let (clock, now) = set_clock();
    copy.paces = Paces::new(Arc::clone(&clock));
    let path = copy.at("ws/dev/log");
    let is_done = Arc::new(AtomicBool::new(false));
    // So large that no reading ends between two writes.
    copy.write("ws/dev/log", vec![b'x'; 20_000_000]);
    let writer = thread::spawn({
        let is_done = Arc::clone(&is_done);
        move || {
            let mut log = OpenOptions::new().append(true).open(path).unwrap();
            while !is_done.load(Ordering::SeqCst) {
                log.write_all(b"line\n").unwrap();
                thread::sleep(Duration::from_micros(100));
            }
        }
    });
    let log = [(CopyProblemReason::Changing, "ws/dev/log")];
    let limit = Duration::from_secs(COPY_UNSTEADY_SECONDS);
    for (time, is_stored) in [
        (Duration::ZERO, false),
        (limit.checked_sub(Duration::from_nanos(1)).unwrap(), false),
        (limit, true),
    ] {
        *now.lock().unwrap() = time;
        fs::write(copy.at("ws/dev/gone"), time.as_nanos().to_string()).unwrap();
        let report = copy.pass();
        assert_eq!(problems(&report), log, "{time:?}");
        let stored = copy.stored(&dev());
        let Stored::File(data) = &stored["log"] else {
            panic!("it is a file");
        };
        assert_eq!(data.len() > 10, is_stored, "{time:?}");
        // It holds up nothing.
        assert_eq!(stored["gone"], Stored::text(&time.as_nanos().to_string()));
    }
    is_done.store(true, Ordering::SeqCst);
    writer.join().unwrap();
    copy.settled_pass();
    copy.assert_same();
}

#[test]
fn a_new_file_that_keeps_changing_holds_up_removals_until_it_is_stored() {
    let (_dir, mut copy) = copy_with(&[("a", "1")]);
    let path = copy.at("ws/dev/new");
    fs::write(&path, vec![b'x'; 20_000_000]).unwrap();
    fs::remove_file(copy.at("ws/dev/a")).unwrap();
    let is_done = Arc::new(AtomicBool::new(false));
    let writer = thread::spawn({
        let is_done = Arc::clone(&is_done);
        move || {
            let file = OpenOptions::new().write(true).open(path).unwrap();
            while !is_done.load(Ordering::SeqCst) {
                file.write_at(b"y", 0).unwrap();
                thread::sleep(Duration::from_micros(100));
            }
        }
    });
    thread::sleep(Duration::from_millis(5));
    let report = copy.pass();
    assert_eq!(
        problems(&report),
        [(CopyProblemReason::Changing, "ws/dev/new")]
    );
    assert!(
        copy.stored(&dev()).contains_key("a"),
        "it may be the new file"
    );
    is_done.store(true, Ordering::SeqCst);
    writer.join().unwrap();
    copy.settled_pass();
    copy.assert_same();
}

#[test]
fn a_pass_ends_at_its_deadline_and_no_flush_may_follow() {
    let (_dir, mut copy) = copy_with(&[("a", "1")]);
    let (clock, now) = set_clock();
    copy.paces = Paces::new(clock);
    copy.write("ws/dev/b", "2");
    let limit = Duration::from_secs(45);
    copy.stop.deadline = Some(limit);
    for (time, ends) in [
        (limit.checked_sub(Duration::from_nanos(1)).unwrap(), false),
        (limit, true),
        (limit + Duration::from_nanos(1), true),
    ] {
        *now.lock().unwrap() = time;
        let ended = copy.try_pass(PassPurpose::Awaited);
        assert_eq!(ended.is_err(), ends, "{time:?}");
        assert_eq!(copy.gate.may_flush(), !ends);
        if let Err(err) = ended {
            assert!(matches!(err, SpaceError::Io(_)), "{err}");
        }
    }
}

/// A large file takes long, so a pass also ends in the middle of one.
#[test]
fn a_pass_ends_while_it_reads_a_file() {
    let (_dir, mut copy) = copy_with(&[("a", "1")]);
    // Each look at this clock takes a millisecond, and the file is read in many pieces.
    let ticks = std::sync::atomic::AtomicU64::new(0);
    copy.paces = Paces::new(Arc::new(move || {
        Duration::from_millis(ticks.fetch_add(1, Ordering::SeqCst))
    }));
    copy.stop.deadline = Some(Duration::from_millis(400));
    copy.try_pass(PassPurpose::Awaited).unwrap();
    copy.write("ws/dev/large", vec![b'x'; 100_000_000]);
    let ended = copy.try_pass(PassPurpose::Awaited).unwrap_err();
    let SpaceError::Io(err) = ended else {
        panic!("{ended}");
    };
    assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    assert!(!copy.stored(&dev()).contains_key("large"));
    copy.stop.deadline = None;
    copy.settled_pass();
    copy.assert_same();
}

/// A program that holds a lease on a file keeps others from opening it, and no time shows that.
#[test]
fn a_file_that_looks_as_it_was_and_cannot_be_read_is_named() {
    let (_dir, mut copy) = copy_with(&[("a", "1")]);
    let program = "import fcntl,signal,sys\n\
        signal.signal(signal.SIGIO,signal.SIG_IGN)\n\
        f=open(sys.argv[1],'r+b')\n\
        fcntl.fcntl(f,fcntl.F_SETLEASE,fcntl.F_WRLCK)\n\
        print('ok',flush=True)\n\
        sys.stdin.read()\n";
    let mut child = Command::new("python3")
        .args(["-c", program])
        .arg(copy.at("ws/dev/a"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = [0; 3];
    child
        .stdout
        .as_mut()
        .unwrap()
        .read_exact(&mut said)
        .unwrap();
    let report = copy.pass();
    drop(child.stdin.take());
    child.wait().unwrap();
    assert_eq!(
        problems(&report),
        [(CopyProblemReason::Unreadable, "ws/dev/a")]
    );
    copy.settled_pass();
}

/// A file system gives the number of a deleted file to the next new one. If that is in `.jj/`, the
/// deleted file must not stay in the store because of it.
#[test]
fn a_deleted_file_goes_although_its_inode_number_is_used_where_nothing_is_stored() {
    let (_dir, mut copy) = copy_with(&[("a", "1"), ("b", "1")]);
    fs::create_dir(copy.at("ws/dev/.jj")).unwrap();
    let ino = |path: &str| fs::metadata(copy.at(path)).unwrap().ino();
    let was = ino("ws/dev/a");
    fs::remove_file(copy.at("ws/dev/a")).unwrap();
    // XFS looks for a free number near the directory, and `.jj/` can be far away.
    let got_it = (0..1_000).any(|i| {
        copy.write("ws/dev/new", "op");
        let path = format!("ws/dev/.jj/op{i}");
        fs::rename(copy.at("ws/dev/new"), copy.at(&path)).unwrap();
        ino(&path) == was
    });
    println!("the number was used again: {got_it}");
    fs::rename(copy.at("ws/dev/b"), copy.at("ws/dev/.jj/b")).unwrap();
    copy.pass();
    let stored = copy.stored(&dev());
    assert!(!stored.contains_key("a") && stored.contains_key("b"));
}
