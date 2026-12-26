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
        noted,
        first,
        second,
        unstored: &unstored,
    };
    let dirs = proof.confirm_dirs();
    let waiting = [&unstored[..], &dirs.deferred].concat();
    let unstored = waiting.as_slice();
    let rest = Proof { unstored, ..proof }.confirm_removals(rules, true);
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
            noted,
            first,
            second,
            unstored,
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
    };
    assert_eq!(proof.confirm_removals(rules, true).remove, ["d/b"]);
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
        (".git/hooks", 'd', 2),
        (".git/objects", 'd', 3),
        (".git/objects/aa", 'f', 4),
        (".git/z", 'f', 5),
    ]);
    let found = listing(&[(".git", 'd', 1), (".git/objects", 'd', 3)]);
    let rules = TreeRules::Repository;
    let both = compare(rules, &known, &found, PassPurpose::Awaited).unwrap();
    let proof = Proof {
        noted: &known,
        first: &both,
        second: &both,
        unstored: &[],
    };
    let removed = |refs_are_stored| proof.confirm_removals(rules, refs_are_stored).remove;
    assert_eq!(removed(true), [".git/z", ".git/hooks", ".git/objects/aa"]);
    assert_eq!(removed(false), [".git/z", ".git/hooks"]);
}
