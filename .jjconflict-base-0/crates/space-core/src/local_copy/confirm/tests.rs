use super::*;
use crate::{
    local_copy::{
        compare, CopyProblemReason, DiskKind, DiskState, DiskTime, Found, Listing, Noted,
        PassPurpose,
    },
    slices::SpaceIgnore,
};

type Files<'a> = &'a [(&'a str, char, u64)];

fn state(kind: char, ino: u64) -> DiskState {
    let time = DiskTime {
        seconds: 1,
        nanos: 0,
    };
    let kind = if kind == 'd' {
        DiskKind::Dir
    } else {
        DiskKind::File
    };
    DiskState {
        ino,
        kind,
        mode: 0o644,
        size: 1,
        mtime: time,
        ctime: time,
    }
}

/// Files by path, `d` or `f`, or `h` for one that cannot be looked at, and inode number.
fn listing(files: Files<'_>) -> Listing {
    let found = |(path, kind, ino): &(&str, char, u64)| {
        let found = if *kind == 'h' {
            let reason = CopyProblemReason::Unreadable;
            Found::Hidden {
                ino: Some(*ino),
                reason,
            }
        } else {
            Found::Seen(state(*kind, *ino))
        };
        ((*path).to_owned(), found)
    };
    files.iter().map(found).collect()
}

fn noted(files: Files<'_>) -> NotedFiles {
    let note = |(path, kind, ino): &(&str, char, u64)| {
        let (state, is_settled) = (state(*kind, *ino), true);
        ((*path).to_owned(), Noted { state, is_settled })
    };
    files.iter().map(note).collect()
}

struct Proven {
    dirs: Vec<String>,
    files: Vec<(String, Vec<String>)>,
    remove: Vec<String>,
    deferred: Vec<String>,
}

/// What two listings prove about `known`, if the files `unstored` of the second could not be
/// stored.
fn prove(known: Files<'_>, first: Files<'_>, second: Files<'_>, unstored: &[&str]) -> Proven {
    let (known, ignore) = (noted(known), SpaceIgnore::with_defaults());
    let rules = TreeRules::Workspace(&ignore);
    let compared = |files| compare(rules, &known, &listing(files), PassPurpose::Awaited).unwrap();
    let (first, second) = (compared(first), compared(second));
    let seen = second
        .changed
        .iter()
        .chain(&second.turned)
        .chain(&second.below_turned);
    let unstored: Vec<Change> = seen
        .filter(|change| unstored.contains(&change.path.as_str()))
        .cloned()
        .collect();
    let (noted, first, second) = (&known, &first, &second);
    let proof = Proof {
        rules,
        noted,
        first,
        second,
        unstored: &unstored,
        others: &[],
    };
    let dirs = proof.confirm_dirs();
    let waiting = [&unstored[..], &dirs.deferred].concat();
    let unstored = waiting.as_slice();
    let rest = Proof { unstored, ..proof }.confirm_removals(true);
    let path = |change: &Change| change.path.clone();
    let files = rest
        .into_files
        .iter()
        .map(|e| (path(&e.change), e.removed.clone()));
    Proven {
        dirs: dirs.into_dirs.iter().chain(&dirs.below).map(path).collect(),
        files: files.collect(),
        remove: rest.remove,
        deferred: dirs
            .deferred
            .iter()
            .chain(&rest.deferred)
            .map(path)
            .collect(),
    }
}

#[test]
fn only_a_name_that_both_listings_lack_is_removed() {
    let known: Files<'_> = &[("a", 'f', 1), ("d", 'd', 2), ("d/b", 'f', 3)];
    assert_eq!(prove(known, &[], &[], &[]).remove, ["d/b", "d", "a"]);
    assert_eq!(prove(known, known, &[], &[]).remove, [""; 0]);
    assert_eq!(prove(known, &[], known, &[]).remove, [""; 0]);
    assert_eq!(prove(known, &known[..1], &known[1..], &[]).remove, [""; 0]);
    assert_eq!(prove(known, &known[1..2], &known[..2], &[]).remove, ["d/b"]);
}

#[test]
fn a_new_file_takes_no_name_that_the_second_listing_cannot_give_away() {
    let known: Files<'_> = &[("a", 'f', 1)];
    let taken: Files<'_> = &[("a", 'f', 2), ("n", 'f', 3)];
    let moved: Files<'_> = &[("a", 'f', 2), ("b", 'f', 1), ("n", 'f', 3)];
    // Only the third may be a file that was renamed while the disk was listed again.
    for (first, second, waits) in [
        (taken, taken, false),
        (known, moved, false),
        (known, taken, true),
    ] {
        let known = noted(known);
        let ignore = SpaceIgnore::with_defaults();
        let rules = TreeRules::Workspace(&ignore);
        let compared =
            |files| compare(rules, &known, &listing(files), PassPurpose::Awaited).unwrap();
        let (first, second) = (&compared(first), &compared(second));
        let (noted, unstored) = (&known, &[][..]);
        let proof = Proof {
            rules,
            noted,
            first,
            second,
            unstored,
            others: &[],
        };
        let changes = proof.confirm_changes();
        assert!(changes.store.iter().any(|change| change.path == "n"));
        assert_eq!(changes.deferred.len(), usize::from(waits));
        assert!(changes.deferred.iter().all(|change| change.path == "a"));
    }
}

#[test]
fn no_name_goes_while_a_new_file_waits() {
    let known: Files<'_> = &[("d", 'd', 1), ("d/a", 'f', 2), ("d/b", 'f', 3)];
    // `x` may be a copy of any of them, or have the name of one that was renamed.
    let now: Files<'_> = &[("x", 'f', 9)];
    assert_eq!(prove(known, now, now, &["x"]).remove, [""; 0]);
    assert_eq!(prove(known, now, now, &[]).remove, ["d/b", "d/a", "d"]);
    let replaced: Files<'_> = &[("d", 'd', 1), ("d/a", 'f', 9)];
    assert_eq!(prove(known, replaced, replaced, &["d/a"]).remove, [""; 0]);
    // A file that changes in its place is only out of date in the store.
    let mut changed = noted(known);
    changed.get_mut("d/a").unwrap().state.size = 7;
    let seen = listing(&[("d", 'd', 1), ("d/a", 'f', 2)]);
    let ignore = SpaceIgnore::with_defaults();
    let rules = TreeRules::Workspace(&ignore);
    let both = compare(rules, &changed, &seen, PassPurpose::Awaited).unwrap();
    assert_eq!(both.changed.len(), 1);
    let proof = Proof {
        noted: &changed,
        first: &both,
        second: &both,
        unstored: &both.changed,
        rules,
        others: &[],
    };
    assert_eq!(proof.confirm_removals(true).remove, ["d/b"]);
}

#[test]
fn a_file_that_can_never_be_stored_keeps_only_its_former_name() {
    let known: Files<'_> = &[
        ("d", 'd', 1),
        ("d/a", 'f', 2),
        ("d/b", 'f', 3),
        ("e", 'f', 4),
    ];
    let hidden: Files<'_> = &[("x", 'h', 2)];
    assert_eq!(prove(known, hidden, hidden, &[]).remove, ["e", "d/b"]);
    assert_eq!(prove(known, hidden, &[], &[]).remove, ["e", "d/b"]);
    assert_eq!(prove(known, &[], hidden, &[]).remove, ["e", "d/b"]);
    // A directory that cannot be read hides what has moved with it.
    let dir: Files<'_> = &[("x", 'h', 1)];
    assert_eq!(prove(known, dir, dir, &[]).remove, ["e"]);
}

#[test]
fn a_file_becomes_a_directory_in_both_listings() {
    let known: Files<'_> = &[("a", 'f', 1), ("b", 'f', 2)];
    let now: Files<'_> = &[("a", 'd', 3), ("a/b", 'f', 2)];
    let proof = prove(known, now, now, &[]);
    assert_eq!((proof.dirs.len(), proof.remove), (2, vec!["b".to_owned()]));
    assert_eq!(proof.deferred, [""; 0]);
    // With one listing only, `a/b` has to wait, and so has the removal of `b`. The same if the
    // file that was `a` is elsewhere and cannot be stored, or if anything else waits.
    let moved: Files<'_> = &[("a", 'd', 3), ("a/b", 'f', 2), ("c", 'h', 1)];
    let other: Files<'_> = &[("a", 'd', 3), ("a/b", 'f', 2), ("c", 'f', 9)];
    for (first, second, unstored) in [
        (&known[..1], now, &[][..]),
        (moved, moved, &[][..]),
        (other, other, &["c"][..]),
    ] {
        let proof = prove(known, first, second, unstored);
        assert_eq!(proof.deferred, ["a", "a/b"]);
        assert!(proof.dirs.is_empty() && proof.remove.is_empty());
    }
}

#[test]
fn a_directory_becomes_a_file_in_both_listings() {
    let known: Files<'_> = &[
        ("d", 'd', 1),
        ("d/a", 'f', 2),
        ("d/e", 'd', 3),
        ("x", 'f', 4),
    ];
    let now: Files<'_> = &[("d", 'f', 4)];
    let proof = prove(known, now, now, &[]);
    let below = vec!["d/e".to_owned(), "d/a".to_owned()];
    assert_eq!(proof.files, [("d".to_owned(), below)]);
    assert_eq!(proof.remove, ["x"]);
    assert_eq!(proof.deferred, [""; 0]);
    // While it waits, for whatever reason, the name that it had before stays too.
    let moved: Files<'_> = &[("d", 'f', 4), ("y", 'h', 2)];
    for (first, second, unstored) in [
        (known, now, &[][..]),
        (moved, moved, &[][..]),
        (now, now, &["d"][..]),
    ] {
        let proof = prove(known, first, second, unstored);
        assert_eq!(proof.deferred, ["d"]);
        assert!(proof.files.is_empty() && proof.remove.is_empty());
    }
}

#[test]
fn an_empty_directory_becomes_a_file_in_both_listings() {
    let known: Files<'_> = &[("d", 'd', 1)];
    let now: Files<'_> = &[("d", 'f', 2)];
    assert_eq!(prove(known, now, now, &[]).files.len(), 1);
    // It has nothing below it whose absence would have to be proven too.
    let once = prove(known, known, now, &[]);
    assert_eq!((once.files.len(), once.deferred), (0, vec!["d".to_owned()]));
}

#[test]
fn one_exchange_that_waits_holds_up_the_others() {
    let known: Files<'_> = &[
        ("a", 'd', 1),
        ("a/x", 'f', 2),
        ("b", 'd', 3),
        ("b/y", 'f', 4),
        ("c", 'd', 5),
        ("c/z", 'f', 6),
    ];
    // Each directory is now the file from the next one.
    let now: Files<'_> = &[("a", 'f', 4), ("b", 'f', 6), ("c", 'f', 7)];
    let proof = prove(known, now, now, &[]);
    assert_eq!((proof.files.len(), proof.deferred.len()), (3, 0));
    let moved: Files<'_> = &[("a", 'f', 4), ("b", 'f', 6), ("c", 'f', 7), ("m", 'h', 6)];
    let proof = prove(known, moved, moved, &[]);
    assert_eq!((proof.files.len(), proof.deferred.len()), (0, 3));
}

#[test]
fn objects_go_last_and_only_after_the_refs() {
    let known = noted(&[
        (".git", 'd', 1),
        (".git/HEAD", 'f', 6),
        (".git/hooks", 'd', 2),
        (".git/objects", 'd', 3),
        (".git/objects/aa", 'f', 4),
        (".git/refs", 'd', 7),
        (".git/z", 'f', 5),
    ]);
    let found = listing(&[
        (".git", 'd', 1),
        (".git/HEAD", 'f', 6),
        (".git/objects", 'd', 3),
        (".git/refs", 'd', 7),
    ]);
    let rules = TreeRules::Repository;
    let both = compare(rules, &known, &found, PassPurpose::Awaited).unwrap();
    let proof = Proof {
        noted: &known,
        first: &both,
        second: &both,
        unstored: &[],
        rules,
        others: &[],
    };
    let removed = |refs_are_stored| proof.confirm_removals(refs_are_stored).remove;
    assert_eq!(removed(true), [".git/z", ".git/hooks", ".git/objects/aa"]);
    assert_eq!(removed(false), [".git/z", ".git/hooks"]);
}

/// A repository with one pack.
const REPOSITORY: Files<'_> = &[
    (".git", 'd', 1),
    (".git/HEAD", 'f', 2),
    (".git/objects", 'd', 3),
    (".git/objects/pack", 'd', 4),
    (".git/objects/pack/1.pack", 'f', 5),
    (".git/refs", 'd', 6),
];

#[test]
fn no_object_goes_while_another_one_cannot_be_stored() {
    let known = noted(REPOSITORY);
    // `git repack -ad` has put everything into a pack that is too large.
    let mut found = listing(REPOSITORY);
    found.remove(".git/objects/pack/1.pack");
    let whole = found.clone();
    let mut large = state('f', 9);
    large.size = crate::limits::FILE_BYTES_MAX + 1;
    found.insert(".git/objects/pack/2.pack".into(), Found::Seen(large));
    let rules = TreeRules::Repository;
    let compared = |found| compare(rules, &known, found, PassPurpose::Awaited).unwrap();
    let old = vec![".git/objects/pack/1.pack".to_owned()];
    for (first, second, removed) in [
        (&whole, &whole, old),
        (&found, &found, vec![]),
        (&whole, &found, vec![]),
        (&found, &whole, vec![]),
    ] {
        let (first, second) = (&compared(first), &compared(second));
        let (noted, unstored) = (&known, &[][..]);
        let proof = Proof {
            rules,
            noted,
            first,
            second,
            unstored,
            others: &[],
        };
        assert_eq!(proof.confirm_removals(true).remove, removed);
    }
}

#[test]
fn ignored_names_go_with_their_directory() {
    // A mount has stored them, or they were not ignored then.
    let known: Files<'_> = &[
        ("d", 'd', 1),
        ("d/target", 'd', 2),
        ("d/target/a", 'f', 3),
        ("x", 'f', 4),
    ];
    let gone = prove(known, &[], &[], &[]);
    assert_eq!(gone.remove, ["x", "d/target/a", "d/target", "d"]);
    let file: Files<'_> = &[("d", 'f', 5)];
    let exchanged = prove(known, file, file, &[]);
    let below = vec!["d/target/a".to_owned(), "d/target".to_owned()];
    assert_eq!(exchanged.files, [("d".to_owned(), below)]);
    assert_eq!(
        (exchanged.remove, exchanged.deferred.len()),
        (vec!["x".to_owned()], 0)
    );
    // As long as it is there, nothing is known of them.
    let left: Files<'_> = &[("d", 'd', 1), ("x", 'f', 4)];
    assert_eq!(prove(known, left, left, &[]).remove, [""; 0]);
}

#[test]
fn a_file_that_was_moved_to_where_nothing_is_stored_keeps_its_former_name() {
    let known: Files<'_> = &[("a", 'f', 1), ("b", 'f', 2)];
    let moved: Files<'_> = &[(".jj", 'd', 3), (".jj/a", 'f', 1)];
    assert_eq!(prove(known, moved, moved, &[]).remove, ["b"]);
}

#[test]
fn nothing_goes_from_one_tree_while_something_waits_in_another() {
    let ignore = SpaceIgnore::with_defaults();
    let rules = TreeRules::Workspace(&ignore);
    // `a` was moved to the other workspace, as `b`. There it is new, or has taken the place of a
    // directory, or cannot be read.
    let (here, there) = (
        noted(&[("a", 'f', 1), ("c", 'f', 2)]),
        noted(&[("b", 'd', 3)]),
    );
    let compared = |known: &NotedFiles, files: Files<'_>| {
        compare(rules, known, &listing(files), PassPurpose::Awaited).unwrap()
    };
    let now: Files<'_> = &[("a", 'd', 4)];
    let gone = &compared(&here, now);
    let new: Files<'_> = &[("b", 'd', 3), ("n", 'f', 1)];
    let turned: Files<'_> = &[("b", 'f', 1)];
    let hidden: Files<'_> = &[("b", 'd', 3), ("n", 'h', 1)];
    let before: Files<'_> = &[("b", 'd', 3)];
    for (first, second, is_stored, dirs, removed) in [
        (new, new, true, 1, 1),
        (new, new, false, 0, 0),
        (turned, turned, true, 1, 1),
        (before, turned, true, 1, 0),
        (hidden, hidden, true, 0, 1),
    ] {
        let (first, second) = (&compared(&there, first), &compared(&there, second));
        let unstored = if is_stored { &[][..] } else { &second.changed };
        let other = Proof {
            rules,
            noted: &there,
            first,
            second,
            unstored,
            others: &[],
        };
        let proof = Proof {
            rules,
            noted: &here,
            first: gone,
            second: gone,
            unstored: &[],
            others: &[other],
        };
        assert_eq!(proof.confirm_dirs().into_dirs.len(), dirs, "{second:?}");
        assert_eq!(
            proof.confirm_removals(true).remove.len(),
            removed,
            "{second:?}"
        );
    }
}

/// What `forget` leaves of a store with `known`, whose files the disk has lost to elsewhere.
fn removed_after(known: Files<'_>, found: Files<'_>, keep: impl Fn(&mut Comparison)) -> Removals {
    let known = noted(known);
    let rules = TreeRules::Repository;
    let compared = || {
        let found = listing(found);
        let mut result = compare(rules, &known, &found, PassPurpose::Awaited).unwrap();
        keep(&mut result);
        result
    };
    let (first, second) = (&compared(), &compared());
    let proof = Proof {
        rules,
        noted: &known,
        first,
        second,
        unstored: &[],
        others: &[],
    };
    proof.confirm_removals(true)
}

const EMPTY_REPOSITORY: [(&str, char, u64); 4] = [
    (".git", 'd', 1),
    (".git/HEAD", 'f', 2),
    (".git/objects", 'd', 3),
    (".git/refs", 'd', 4),
];

#[test]
fn a_file_moved_to_where_the_daemon_writes_keeps_its_former_name() {
    let repository = EMPTY_REPOSITORY;
    let known = [&repository[..], &[(".git/a", 'f', 5), (".git/b", 'f', 6)]].concat();
    for moved in [
        (".git/kleya-space/a", 'f', 5),
        (".git/refs/remotes/space/a", 'f', 5),
        (".git/refs/a", 'h', 5),
    ] {
        let found = [&repository[..], &[moved]].concat();
        assert_eq!(removed_after(&known, &found, |_| ()).remove, [".git/b"]);
    }
}

#[test]
fn a_file_of_the_daemon_with_the_number_of_a_deleted_one_keeps_nothing() {
    let repository = EMPTY_REPOSITORY;
    let known = [&repository[..], &[(".git/a", 'f', 5)]].concat();
    let found = [&repository[..], &[(".git/kleya-space/a", 'f', 5)]].concat();
    let changes: [fn(&mut DiskState); 3] = [
        |now| now.size += 1,
        |now| now.mtime.nanos += 1,
        |now| now.kind = DiskKind::Symlink,
    ];
    for change in changes {
        let removed = removed_after(&known, &found, |result| {
            change(result.elsewhere.get_mut(&5).unwrap());
        });
        assert_eq!(removed.remove, [".git/a"]);
    }
    // An empty directory of the daemon, with the number of a deleted one.
    let known = [&repository[..], &[(".git/a", 'd', 5)]].concat();
    let found_dir = [&repository[..], &[(".git/kleya-space", 'd', 5)]].concat();
    assert_eq!(removed_after(&known, &found_dir, |_| ()).remove, [".git/a"]);
    // A rename changes nothing of this, and the mode and the change time say nothing.
    let known = [&repository[..], &[(".git/a", 'f', 5)]].concat();
    let removed = removed_after(&known, &found, |result| {
        let now = result.elsewhere.get_mut(&5).unwrap();
        now.ctime.nanos += 1;
        now.mode ^= 0o100;
    });
    assert_eq!(removed.remove, [""; 0]);
}

#[test]
fn a_file_left_out_of_a_listing_keeps_its_former_name() {
    let repository = EMPTY_REPOSITORY;
    let known = [&repository[..], &[(".git/a", 'f', 5), (".git/b", 'f', 6)]].concat();
    let left_out = |result: &mut Comparison| {
        result.keep_elsewhere([Found::Seen(state('f', 5)), Found::Seen(state('f', 7))]);
        assert!(result.has_seen(5) && !result.lacks_object());
    };
    let removed = removed_after(&known, &repository, left_out);
    assert_eq!(removed.remove, [".git/b"]);
    let hidden = |result: &mut Comparison| {
        let reason = CopyProblemReason::Unreadable;
        result.keep_elsewhere([Found::Hidden {
            ino: Some(6),
            reason,
        }]);
    };
    let removed = removed_after(&known, &repository, hidden);
    assert_eq!(removed.remove, [".git/a"]);
    let removed = removed_after(&known, &repository, |_| ());
    assert_eq!(removed.remove, [".git/b", ".git/a"]);
}

#[test]
fn an_object_that_could_not_be_opened_keeps_all_objects() {
    let repository = EMPTY_REPOSITORY;
    let known = [&repository[..], &[(".git/objects/ab", 'd', 5)]].concat();
    let pack = Change {
        path: ".git/objects/pack-1".into(),
        state: state('f', 9),
    };
    let unreadable = |result: &mut Comparison| {
        result.keep(TreeRules::Repository, &pack, CopyProblemReason::Unreadable);
        assert!(result.lacks_object());
        assert_eq!(result.problems.len(), 1);
    };
    let removed = removed_after(&known, &repository, unreadable);
    assert_eq!(removed.remove, [""; 0]);
    let removed = removed_after(&known, &repository, |_| ());
    assert_eq!(removed.remove, [".git/objects/ab"]);
}
