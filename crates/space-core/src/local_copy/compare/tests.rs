use super::*;
use crate::{local_copy::DiskTime, slices::SpaceIgnore};

pub(crate) const fn time(seconds: i64) -> DiskTime {
    DiskTime { seconds, nanos: 0 }
}

pub(crate) const fn state(kind: DiskKind, ino: u64) -> DiskState {
    DiskState {
        ino,
        kind,
        mode: 0o644,
        size: 1,
        mtime: time(1),
        ctime: time(1),
    }
}

fn file(ino: u64) -> DiskState {
    state(DiskKind::File, ino)
}

fn dir(ino: u64) -> DiskState {
    state(DiskKind::Dir, ino)
}

fn noted(files: &[(&str, DiskState)]) -> NotedFiles {
    let note = |(path, state): &(&str, DiskState)| {
        let (state, is_settled) = (*state, true);
        ((*path).to_owned(), Noted { state, is_settled })
    };
    files.iter().map(note).collect()
}

fn listing(files: &[(&str, DiskState)]) -> Listing {
    let seen = |(path, state): &(&str, DiskState)| ((*path).to_owned(), Found::Seen(*state));
    files.iter().map(seen).collect()
}

fn hidden(ino: Option<u64>) -> Found {
    let reason = CopyProblemReason::Unreadable;
    Found::Hidden { ino, reason }
}

fn in_workspace(noted: &NotedFiles, found: &Listing, purpose: PassPurpose) -> Comparison {
    let ignore = SpaceIgnore::with_defaults();
    compare(TreeRules::Workspace(&ignore), noted, found, purpose).unwrap()
}

fn quiet(noted: &NotedFiles, found: &Listing) -> Comparison {
    in_workspace(noted, found, PassPurpose::Background)
}

fn paths(changes: &[Change]) -> Vec<&str> {
    changes.iter().map(|change| change.path.as_str()).collect()
}

#[test]
fn each_attribute_alone_makes_a_file_change() {
    type Edit = fn(&mut DiskState);
    let edits: [(&str, Edit, bool); 8] = [
        ("inode", |s| s.ino = 9, true),
        ("mode", |s| s.mode = 0o600, true),
        ("size", |s| s.size = 9, false),
        ("mtime", |s| s.mtime.seconds = 9, false),
        ("mtime in ns", |s| s.mtime.nanos = 9, false),
        ("ctime", |s| s.ctime.seconds = 9, false),
        ("ctime in ns", |s| s.ctime.nanos = 9, false),
        ("nothing", |_| {}, false),
    ];
    for (name, edit, counts_for_dir) in edits {
        for (was, counts) in [
            (file(1), name != "nothing"),
            (state(DiskKind::Symlink, 1), name != "nothing"),
            (dir(1), counts_for_dir),
        ] {
            let mut now = was;
            edit(&mut now);
            let result = quiet(&noted(&[("a", was)]), &listing(&[("a", now)]));
            assert_eq!(result.changed.len(), usize::from(counts), "{name} {was:?}");
            assert!(result.gone.is_empty() && result.turned.is_empty());
        }
    }
    // A link in the place of a file needs no exchange.
    let link = listing(&[("a", state(DiskKind::Symlink, 1))]);
    assert_eq!(
        paths(&quiet(&noted(&[("a", file(1))]), &link).changed),
        ["a"]
    );
}

#[test]
fn an_unsettled_file_is_read_again_only_if_someone_waits() {
    let mut known = noted(&[("a", file(1)), ("d", dir(2)), ("s", file(3))]);
    for path in ["a", "d"] {
        known.get_mut(path).unwrap().is_settled = false;
    }
    let found = listing(&[("a", file(1)), ("d", dir(2)), ("s", file(3))]);
    let nobody_waits = quiet(&known, &found);
    assert_eq!(paths(&nobody_waits.unsettled).len(), 0);
    assert_eq!(nobody_waits.changed.len(), 0);
    assert!(!nobody_waits.needs_second_listing());
    let awaited = in_workspace(&known, &found, PassPurpose::Awaited);
    assert_eq!(paths(&awaited.unsettled), ["a"]);
    assert!(awaited.changed.is_empty() && !awaited.needs_second_listing());
}

#[test]
fn a_name_is_gone_only_if_nothing_hides_it() {
    let known = noted(&[
        ("d", dir(1)),
        ("d/a", file(2)),
        ("d/e", dir(3)),
        ("d/e/b", file(4)),
    ]);
    assert_eq!(
        quiet(&known, &Listing::new()).gone,
        ["d", "d/a", "d/e", "d/e/b"]
    );
    for ino in [None, Some(1)] {
        let mut found = listing(&[]);
        found.insert("d".into(), hidden(ino));
        let result = quiet(&known, &found);
        assert_eq!((result.gone.len(), result.problems.len()), (0, 1));
        assert_eq!(result.unstorable.len(), usize::from(ino.is_some()));
    }
    let mut found = listing(&[("d", dir(1)), ("d/a", file(2))]);
    found.insert("d/e".into(), hidden(None));
    assert_eq!(quiet(&known, &found).gone.len(), 0);
    found.remove("d/a");
    assert_eq!(quiet(&known, &found).gone, ["d/a"]);
    // A socket in the place of a file does not keep the file.
    let socket = listing(&[("d", dir(1)), ("d/a", state(DiskKind::Special, 9))]);
    let result = quiet(&known, &socket);
    assert_eq!(result.gone, ["d/a", "d/e", "d/e/b"]);
    assert_eq!(result.problems[0].reason, CopyProblemReason::NoContent);
}

#[test]
fn a_file_over_the_limit_leaves_its_last_version_in_the_store() {
    let known = noted(&[("a", file(1))]);
    for (size, is_stored) in [
        (FILE_BYTES_MAX - 1, true),
        (FILE_BYTES_MAX, true),
        (FILE_BYTES_MAX + 1, false),
    ] {
        let mut now = file(1);
        now.size = size;
        let result = quiet(&known, &listing(&[("a", now)]));
        assert_eq!(result.changed.len(), usize::from(is_stored), "{size}");
        assert_eq!(result.problems.len(), usize::from(!is_stored));
        assert_eq!(result.gone.len(), 0);
    }
}

#[test]
fn what_a_copy_does_not_hold_is_neither_stored_nor_gone() {
    let known = noted(&[("target", dir(1)), ("target/a", file(2)), (".jj", dir(3))]);
    assert_eq!(quiet(&known, &Listing::new()), Comparison::default());
    let found = listing(&[("target", dir(1)), (".jj", dir(3)), ("a", file(4))]);
    let result = quiet(&NotedFiles::new(), &found);
    assert_eq!(paths(&result.changed), ["a"]);
    assert_eq!(result.problems.len(), 1);
    assert_eq!(result.problems[0].reason, CopyProblemReason::Jj);
}

#[test]
fn a_turned_name_holds_back_what_is_below_it() {
    let known = noted(&[("a", file(1)), ("b", dir(2)), ("b/c", file(3))]);
    let found = listing(&[
        ("a", dir(4)),
        ("a-b", file(5)),
        ("a/x", dir(6)),
        ("a/x/y", file(7)),
        ("b", file(8)),
    ]);
    let result = quiet(&known, &found);
    assert_eq!(paths(&result.turned), ["a", "b"]);
    assert_eq!(paths(&result.below_turned), ["a/x", "a/x/y"]);
    assert_eq!(paths(&result.changed), ["a-b"]);
    assert_eq!(result.gone, ["b/c"]);
}

#[test]
fn a_file_that_lost_its_name_to_another_is_looked_for_again() {
    let known = noted(&[("a", file(1)), ("b", file(2))]);
    let replaced = quiet(&known, &listing(&[("a", file(3)), ("b", file(2))]));
    assert!(replaced.gone.is_empty() && replaced.needs_second_listing());
    // It is seen at its new name, or was written in place.
    let mut written = file(1);
    written.ctime = time(2);
    for found in [
        listing(&[("a", file(3)), ("b", file(2)), ("c", file(1))]),
        listing(&[("a", written), ("b", file(2))]),
        listing(&[("a", file(2)), ("b", file(1))]),
        listing(&[("a", file(1)), ("b", file(2)), ("c", file(4))]),
    ] {
        assert!(!quiet(&known, &found).needs_second_listing(), "{found:?}");
    }
    assert!(quiet(&known, &listing(&[("a", file(1))])).needs_second_listing());
}

#[test]
fn a_name_that_was_read_as_another_file_is_recognized() {
    let (path, listed) = ("a".to_owned(), file(1));
    let change = Change {
        path,
        state: listed,
    };
    let mut written = file(1);
    written.size += 1;
    assert!(!change.was_replaced(&listed) && !change.was_replaced(&written));
    assert!(change.was_replaced(&file(2)));
}

#[test]
fn a_repository_that_is_gone_deletes_nothing() {
    let git = [
        (".git", dir(1)),
        (".git/HEAD", file(2)),
        (".git/objects", dir(3)),
        (".git/objects/aa", file(4)),
        (".git/refs", dir(5)),
        (".git/refs/heads", dir(6)),
        (".git/refs/heads/a", file(7)),
    ];
    let known = noted(&git);
    let look = |found: &Listing| {
        compare(TreeRules::Repository, &known, found, PassPurpose::Awaited).map(|c| c.gone)
    };
    assert!(look(&Listing::new()).is_err());
    assert!(look(&listing(&[(".git", file(1))])).is_err());
    let mut without = listing(&git);
    without.remove(".git/objects/aa");
    assert_eq!(look(&without).unwrap(), [".git/objects/aa"]);
    assert_eq!(look(&listing(&git)).unwrap().len(), 0);

    let state = |found: &Listing| git_state_change(&known, found, PassPurpose::Background);
    assert!(state(&Listing::new()).is_err());
    assert_eq!(state(&listing(&git)).unwrap(), GitStateChange::default());
    let left = state(&listing(&git[..5])).unwrap();
    assert_eq!(left.remove, [".git/refs/heads/a", ".git/refs/heads"]);
    assert_eq!(left.store.len(), 0);
}

#[test]
fn the_state_of_git_changes_as_one() {
    let known = noted(&[
        (".git/HEAD", file(1)),
        (".git/refs/heads/a", file(2)),
        (".git/refs/heads/b", dir(3)),
        (".git/refs/heads/b/c", file(4)),
        (".git/refs/remotes/space/x", file(5)),
    ]);
    let mut found = listing(&[
        (".git/HEAD", file(1)),
        (".git/refs/heads/a", dir(6)),
        (".git/refs/heads/a/d", file(7)),
        (".git/refs/heads/b", file(8)),
        (".git/refs/heads/c", state(DiskKind::Special, 9)),
        (".git/objects/aa", file(10)),
    ]);
    found.insert(".git/worktrees".into(), hidden(None));
    let result = git_state_change(&known, &found, PassPurpose::Background).unwrap();
    let removed = [
        ".git/refs/heads/b/c",
        ".git/refs/heads/b",
        ".git/refs/heads/a",
    ];
    assert_eq!(result.remove, removed);
    let stored = [
        ".git/refs/heads/a",
        ".git/refs/heads/a/d",
        ".git/refs/heads/b",
    ];
    assert_eq!(paths(&result.store), stored);
    let reasons: Vec<_> = result
        .problems
        .iter()
        .map(|problem| problem.reason)
        .collect();
    assert_eq!(
        reasons,
        [CopyProblemReason::NoContent, CopyProblemReason::Unreadable]
    );
}

/// What makes `.git/` a repository for Git.
fn repository() -> Vec<(&'static str, DiskState)> {
    vec![
        (".git", dir(1)),
        (".git/HEAD", file(2)),
        (".git/objects", dir(3)),
        (".git/refs", dir(4)),
    ]
}

#[test]
fn a_repository_that_was_emptied_deletes_nothing() {
    // `repo/` is read-only, so `rm -rf repo/.git` leaves an empty directory.
    let mut known = repository();
    known.push((".git/config", file(5)));
    let look = |found: &Listing| {
        compare(
            TreeRules::Repository,
            &noted(&known),
            found,
            PassPurpose::Awaited,
        )
        .map(|compared| compared.gone)
    };
    assert_eq!(look(&listing(&repository())).unwrap(), [".git/config"]);
    for missing in [".git", ".git/HEAD", ".git/objects", ".git/refs"] {
        let mut found = listing(&repository());
        found.remove(missing);
        assert!(look(&found).is_err(), "{missing}");
        // It is there, and the problem names it.
        found.insert(missing.into(), hidden(None));
        assert_eq!(look(&found).is_err(), missing == ".git", "{missing}");
    }
    let mut found = listing(&repository());
    found.insert(".git/HEAD".into(), Found::Seen(dir(2)));
    assert!(look(&found).is_err());
    let state = git_state_change(&noted(&known), &found, PassPurpose::Awaited);
    assert!(state.is_err());
}

#[test]
fn a_submodule_waits_for_its_worktree() {
    let mut now = repository();
    now.extend([
        (".git/worktrees", dir(5)),
        (".git/worktrees/w", dir(6)),
        (".git/worktrees/w/modules", dir(7)),
        (".git/worktrees/w/modules/s", file(8)),
    ]);
    let look = |known: &[(&str, DiskState)]| {
        let known = noted(known);
        compare(
            TreeRules::Repository,
            &known,
            &listing(&now),
            PassPurpose::Background,
        )
        .unwrap()
    };
    let modules = [".git/worktrees/w/modules", ".git/worktrees/w/modules/s"];
    let before = look(&now[..5]);
    assert!(before.changed.is_empty() && before.needs_second_listing());
    assert_eq!(paths(&before.below_turned), modules);
    let after = look(&now[..6]);
    assert_eq!(paths(&after.changed), modules);
    assert!(after.below_turned.is_empty() && !after.needs_second_listing());
}

#[test]
fn a_directory_of_git_goes_after_what_is_below_it() {
    let mut known = repository();
    known.extend([
        (".git/refs/remotes", dir(5)),
        (".git/refs/remotes/space", dir(6)),
        (".git/refs/remotes/space/a", file(7)),
        (".git/worktrees", dir(8)),
        (".git/worktrees/v", dir(9)),
        (".git/worktrees/v/index.lock", file(10)),
        (".git/worktrees/w", dir(11)),
        (".git/worktrees/w/HEAD", file(12)),
        (".git/worktrees/w/modules", dir(13)),
        (".git/worktrees/w/modules/s", file(14)),
    ]);
    let known = noted(&known);
    let change = |found: &Listing| git_state_change(&known, found, PassPurpose::Awaited).unwrap();
    // `git pack-refs` has removed the empty directory of the daemon's refs, and a worktree went.
    let mut found = repository();
    let quiet = change(&listing(&found));
    assert_eq!(
        quiet.remove,
        [
            ".git/worktrees/w/HEAD",
            ".git/worktrees/v/index.lock",
            ".git/worktrees/v",
        ]
    );
    let compared = compare(
        TreeRules::Repository,
        &known,
        &listing(&found),
        PassPurpose::Awaited,
    );
    // The rest of the worktree is for two listings to prove.
    assert_eq!(
        compared.unwrap().gone,
        [
            ".git/worktrees",
            ".git/worktrees/w",
            ".git/worktrees/w/modules",
            ".git/worktrees/w/modules/s",
        ]
    );
    // A file in the place of such a directory has to wait.
    found.push((".git/refs/remotes", file(15)));
    let turned = change(&listing(&found));
    assert!(!turned.remove.contains(&".git/refs/remotes".to_owned()));
    assert!(!paths(&turned.store).contains(&".git/refs/remotes"));
    let problem = &turned.problems[0];
    assert_eq!(problem.path, ".git/refs/remotes");
    assert_eq!(problem.reason, CopyProblemReason::Changing);
}

#[test]
fn what_is_in_an_ignored_directory_is_not_gone() {
    // The pattern names files by their ending, and a pass does not enter such a directory.
    let ignore = SpaceIgnore::from_patterns(["*.tmp"]);
    let known = noted(&[("a.tmp", dir(1)), ("a.tmp/b", file(2)), ("c", file(3))]);
    let found = listing(&[("a.tmp", dir(1))]);
    let rules = TreeRules::Workspace(&ignore);
    let result = compare(rules, &known, &found, PassPurpose::Awaited).unwrap();
    assert_eq!(result.gone, ["c"]);
}

#[test]
fn a_foreign_directory_is_named_once() {
    let mut found = listing(&[
        (".jj", dir(1)),
        (".jj/repo", dir(2)),
        (".jj/repo/a", file(3)),
    ]);
    found.insert("z".into(), hidden(None));
    let problems = quiet(&NotedFiles::new(), &found).problems;
    let named: Vec<&str> = problems.iter().map(|p| p.path.as_str()).collect();
    assert_eq!(named, [".jj", "z"]);
}

#[test]
fn a_directory_with_the_name_of_a_lock_is_named() {
    let mut now = repository();
    now.extend([
        (".git/index.lock", file(5)),
        (".git/modules", dir(6)),
        (".git/modules/s.lock", dir(7)),
        (".git/modules/s.lock/t.lock", dir(8)),
    ]);
    let found = listing(&now);
    let rules = TreeRules::Repository;
    let result = compare(rules, &noted(&now[..4]), &found, PassPurpose::Awaited).unwrap();
    assert_eq!(paths(&result.changed), [".git/modules"]);
    let problem = CopyProblem {
        path: ".git/modules/s.lock".into(),
        reason: CopyProblemReason::UnsupportedName,
    };
    assert_eq!(result.problems, [problem]);
    assert!(result.unstorable.contains(&7));
}
