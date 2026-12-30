//! From the disk to the store: the repository, while Git works in it.

use super::{
    disk_support::Mapped,
    local_copy_support::{dev, disk_dir, git_in, problems, slow_clock, Copy, Stored},
};
use space_core::local_copy::{CopyProblemReason, PassPurpose};
use space_daemon::local_copy::reading::{Clock, Paces};
use space_nfs::DiskTree;
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

const REPOSITORY: DiskTree = DiskTree::Repository;

#[test]
fn commits_branches_stashes_and_submodules_are_stored() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    copy.write("ws/dev/a", "1");
    copy.git("ws/dev", &["add", "a"]);
    copy.git("ws/dev", &["commit", "-qm", "a"]);
    for text in ["stash 1", "stash 2"] {
        copy.write("ws/dev/a", text);
        copy.git("ws/dev", &["stash"]);
    }
    copy.git("ws/dev", &["tag", "v1"]);
    copy.git("ws/dev", &["config", "extensions.worktreeConfig", "true"]);
    copy.git("ws/dev", &["config", "--worktree", "core.abbrev", "9"]);
    let module = dir.path().join("module");
    fs::create_dir(&module).unwrap();
    for args in [
        &["init", "-q"][..],
        &["commit", "-q", "--allow-empty", "-m", "m"],
    ] {
        assert!(git_in(&module, args).status.success());
    }
    let module = module.display().to_string();
    let add = [
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        "-q",
        &module,
        "sub",
    ];
    copy.git("ws/dev", &add);
    copy.git(
        "ws/dev/sub",
        &["commit", "-q", "--allow-empty", "-m", "own"],
    );
    let own = copy.git("ws/dev/sub", &["rev-parse", "HEAD"]);

    copy.settled_pass();
    copy.assert_same();
    let export = dir.path().join("export");
    copy.check_stored_repository(&export);

    // All of it is there in the next copy.
    for tree in [dev(), REPOSITORY] {
        assert_eq!(copy.end(&tree), [""; 0]);
    }
    copy.place(&REPOSITORY).unwrap();
    copy.place(&dev()).unwrap();
    assert_eq!(copy.git("ws/dev", &["stash", "list"]).lines().count(), 2);
    assert_eq!(copy.git("ws/dev", &["tag"]), "v1");
    assert_eq!(copy.git("ws/dev", &["config", "core.abbrev"]), "9");
    assert_eq!(copy.git("ws/dev/sub", &["rev-parse", "HEAD"]), own);
    assert_eq!(
        copy.git("ws/dev", &["status", "--short"]),
        "A  .gitmodules\nAM sub"
    );
}

#[test]
fn a_deleted_branch_goes_with_its_objects_and_a_worktree_with_its_submodule() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    copy.git("repo", &["branch", "old"]);
    copy.write("ws/dev/a", "1");
    copy.git("ws/dev", &["add", "a"]);
    copy.git("ws/dev", &["commit", "-qm", "a"]);
    copy.settled_pass();
    copy.git("ws/dev", &["reset", "-q", "--hard", "HEAD~"]);
    copy.git("repo", &["branch", "-D", "old"]);
    copy.git("repo", &["reflog", "expire", "--expire=now", "--all"]);
    copy.git("repo", &["pack-refs", "--all"]);
    copy.git("repo", &["gc", "-q", "--prune=now"]);
    copy.settled_pass();
    copy.assert_same();
    copy.check_stored_repository(&dir.path().join("export"));
}

#[test]
fn an_object_that_cannot_be_read_holds_back_the_refs_and_the_removals() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    let before = copy.stored(&REPOSITORY);
    copy.write("ws/dev/a", "1");
    copy.git("ws/dev", &["add", "a"]);
    copy.git("ws/dev", &["commit", "-qm", "a"]);
    copy.git("repo", &["repack", "-qad"]);
    let packs = fs::read_dir(copy.at("repo/.git/objects/pack")).unwrap();
    let pack: PathBuf = packs
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|it| it == "pack"))
        .unwrap();
    let was = fs::metadata(&pack).unwrap().permissions();
    fs::set_permissions(&pack, fs::Permissions::from_mode(0o000)).unwrap();
    let report = copy.pass();
    assert!(!report.has_git_state);
    assert_eq!(problems(&report)[0].0, CopyProblemReason::Unreadable);
    let after = copy.stored(&REPOSITORY);
    for path in before.keys() {
        assert!(after.contains_key(path), "{path}");
    }
    assert_eq!(after[".git/refs/heads/dev"], before[".git/refs/heads/dev"]);

    fs::set_permissions(&pack, was).unwrap();
    copy.settled_pass();
    copy.assert_same();
}

#[test]
fn what_programs_change_in_places_of_the_daemon_is_not_stored() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    let head = copy.git("repo", &["rev-parse", "HEAD"]);
    for shown in ["refs/space/x/main", "refs/remotes/space/x/main"] {
        copy.git("repo", &["update-ref", shown, &head]);
    }
    copy.write("repo/.git/kleya-space/allowed_signers", "forged");
    copy.write("repo/.git/HEAD.lock", "");
    let outside = dir.path().join("outside").display().to_string();
    copy.git("repo", &["worktree", "add", "-q", &outside, "-b", "out"]);
    let report = copy.pass();
    let foreign = (
        CopyProblemReason::NotStoredHere,
        "repo/.git/worktrees/outside",
    );
    assert_eq!(problems(&report), [foreign]);
    assert!(report.has_git_state && !report.problems.loses_content());
    let stored = copy.stored(&REPOSITORY);
    for path in [
        "refs/space",
        "refs/remotes/space",
        "kleya-space/allowed_signers",
        "HEAD.lock",
        "worktrees/outside",
    ] {
        let path = format!(".git/{path}");
        let mut names = stored.keys();
        assert!(!names.any(|name| name.starts_with(&path)), "{path}");
    }
    assert!(stored.contains_key(".git/refs/heads/out"));
}

/// Whether a write to the state of Git that no time shows came to the store without a pass that
/// somebody waits for. If another write-back has made it show, this proves nothing.
fn a_hidden_write_to_the_state_is_found() -> bool {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    let path = "repo/.git/worktrees/dev/rebase-merge/done";
    copy.write(path, "0bc");
    let mut program = Mapped::new(&copy.at(path));
    program.write('1');
    copy.settled_pass();
    let changed_at = |copy: &Copy| {
        let found = fs::metadata(copy.at(path)).unwrap();
        (found.ctime(), found.ctime_nsec())
    };
    let before = changed_at(&copy);
    program.write('2');
    copy.settle();
    if changed_at(&copy) != before {
        return false;
    }
    let stored = |copy: &Copy| copy.stored(&REPOSITORY)[&path[5..]].clone();
    assert_eq!(stored(&copy), Stored::text("1bc"), "it goes with the rest");
    assert!(copy.background().has_git_state);
    assert_eq!(stored(&copy), Stored::text("2bc"));
    copy.settle();
    let edits = copy.background().edits;
    assert_eq!(edits, 0);
    true
}

#[test]
fn a_write_to_the_state_that_no_time_shows_is_stored_after_settling() {
    let mut attempts = 0..50;
    assert!(attempts.any(|_| a_hidden_write_to_the_state_is_found()));
}

/// Settling has just read a file of the state, slowly. The state waits for no other reading of it,
/// because one file that is left out holds up all of it. A file of a workspace waits.
#[test]
fn the_state_is_stored_although_a_file_of_it_was_read_a_moment_ago() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    let state = "repo/.git/worktrees/dev/rebase-merge/done";
    let texts = |copy: &Copy| {
        let state = copy.stored(&REPOSITORY)[&state[5..]].clone();
        (state, copy.stored(&dev())["a"].clone())
    };
    let pair = |state, file| (Stored::text(state), Stored::text(file));
    copy.write(state, "1");
    copy.write("ws/dev/a", "1");
    copy.settled_pass();
    copy.paces = Paces::new(slow_clock());
    assert!(copy.settle() > 0);
    copy.write(state, "22");
    copy.write("ws/dev/a", "22");
    let report = copy.background();
    assert!(report.has_git_state);
    assert_eq!(
        problems(&report),
        [(CopyProblemReason::Changing, "ws/dev/a")]
    );
    assert_eq!(texts(&copy), pair("22", "1"));
    // Each pass takes some looks at the clock, so its time comes.
    assert!((0..100).any(|_| problems(&copy.background()).is_empty()));
    assert_eq!(texts(&copy), pair("22", "22"));
}

/// If the state changes during a pass that nobody waits for, that pass reads it again itself.
#[test]
fn a_background_pass_beside_a_change_of_the_state_does_not_leave_it_to_the_next() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    let path = "repo/.git/worktrees/dev/rebase-merge/done";
    copy.write(path, "0");
    copy.settled_pass();
    let mut looks = 0;
    // Each has another length, because two writes can get the same time.
    let mut texts = (2..).map(|length| "x".repeat(length));
    for change_at in 1.. {
        copy.write(path, texts.next().unwrap());
        let (clock, look) = (slow_clock(), Arc::new(AtomicUsize::new(0)));
        let (file, text) = (copy.at(path), texts.next().unwrap());
        copy.paces = Paces::new(Arc::new({
            let look = Arc::clone(&look);
            move || {
                if look.fetch_add(1, Ordering::SeqCst) + 1 == change_at {
                    fs::write(&file, &text).unwrap();
                }
                clock()
            }
        }));
        let report = copy.background();
        assert!(report.has_git_state, "changed at look {change_at}");
        looks = look.load(Ordering::SeqCst);
        if looks < change_at {
            break;
        }
    }
    assert!(looks > 5, "{looks}");
    copy.settled_pass();
    copy.assert_same();
}

/// Git changes two files of its state between any two steps of a pass, also with no new time. The
/// store has both as they were before, or both as they are after it.
#[test]
fn a_change_of_the_state_between_any_two_steps_is_stored_whole_or_not_at_all() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    let paths = ["done", "git-rebase-todo"]
        .map(|name| format!("repo/.git/worktrees/dev/rebase-merge/{name}"));
    let programs = paths.each_ref().map(|path| {
        copy.write(path, "0bc");
        let mut program = Mapped::new(&copy.at(path));
        program.write('0');
        program
    });
    let programs = Arc::new(Mutex::new(programs));
    copy.settled_pass();
    let mut looks = 0;
    let mut has_waited = false;
    for change_at in 1.. {
        let byte = if change_at % 2 == 0 { '0' } else { '1' };
        let look = Arc::new(AtomicUsize::new(0));
        // A pass looks at the clock before each step and around each file.
        let clock: Clock = Arc::new({
            let (look, programs) = (Arc::clone(&look), Arc::clone(&programs));
            move || {
                if look.fetch_add(1, Ordering::SeqCst) + 1 == change_at {
                    for program in programs.lock().unwrap().iter_mut() {
                        program.write(byte);
                    }
                }
                Duration::ZERO
            }
        });
        copy.paces = Paces::new(clock);
        assert!(copy.pass().has_git_state);
        let files = copy.stored(&REPOSITORY);
        let stored = paths.each_ref().map(|path| files[&path[5..]].clone());
        assert_eq!(stored[0], stored[1], "changed at look {change_at}");
        has_waited |= stored[0] != Stored::text(&format!("{byte}bc"));
        looks = look.load(Ordering::SeqCst);
        if looks < change_at {
            break;
        }
    }
    assert!(looks > 10 && has_waited, "{looks}");
    copy.settled_pass();
    copy.assert_same();
}

/// The state of Git that a pass stores belongs together: every ref has its objects, whatever Git
/// does meanwhile.
#[test]
fn every_pass_beside_a_busy_git_stores_a_whole_repository() {
    let dir = disk_dir();
    let mut copy = Copy::with_repository(dir.path());
    let is_done = Arc::new(AtomicBool::new(false));
    let (ws, repo) = (copy.at("ws/dev"), copy.at("repo"));
    let worktree = dir.path().join("elsewhere").display().to_string();
    let program = thread::spawn({
        let is_done = Arc::clone(&is_done);
        move || {
            let run = |dir: &PathBuf, args: &[&str]| {
                let output = git_in(dir, args);
                let said = String::from_utf8_lossy(&output.stderr).into_owned();
                assert!(output.status.success(), "git {args:?}: {said}");
            };
            let mut round = 0;
            while !is_done.load(Ordering::SeqCst) {
                round += 1;
                fs::write(ws.join("f"), round.to_string()).unwrap();
                run(&ws, &["add", "f"]);
                run(&ws, &["commit", "-qm", "next"]);
                let topic = format!("topic{round}");
                run(&ws, &["switch", "-qc", &topic, "HEAD~1"]);
                run(&ws, &["commit", "-q", "--allow-empty", "-m", "topic"]);
                run(&ws, &["rebase", "-q", "dev"]);
                run(&ws, &["switch", "-q", "dev"]);
                run(&ws, &["branch", "-qD", &topic]);
                run(&repo, &["worktree", "add", "-q", "--detach", &worktree]);
                run(&repo, &["worktree", "remove", &worktree]);
                run(&repo, &["reflog", "expire", "--expire=now", "--all"]);
                if round % 2 == 0 {
                    run(&repo, &["repack", "-qad"]);
                } else {
                    run(&repo, &["gc", "-q", "--prune=now"]);
                }
            }
            round
        }
    });
    let mut with_state = 0;
    for pass in 0..40 {
        let purpose = if pass % 2 == 0 {
            PassPurpose::Awaited
        } else {
            PassPurpose::Background
        };
        let (report, _) = copy.try_pass(purpose).unwrap();
        with_state += usize::from(report.has_git_state);
        let export = dir.path().join(format!("export{pass}"));
        copy.check_stored_repository(&export);
        fs::remove_dir_all(export).unwrap();
    }
    is_done.store(true, Ordering::SeqCst);
    let rounds = program.join().unwrap();
    println!("{with_state} of 40 passes took the state of Git over, beside {rounds} rounds");
    copy.settled_pass();
    copy.assert_same();
}
