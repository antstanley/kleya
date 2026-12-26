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

struct Proof {
    dirs: Vec<String>,
    files: Vec<(String, Vec<String>)>,
    remove: Vec<String>,
    deferred: Vec<String>,
}

/// What two listings prove about `known`, if the files `unstored` could not be stored.
fn prove(known: Files<'_>, first: Files<'_>, second: Files<'_>, unstored: &[u64]) -> Proof {
    let (known, ignore) = (noted(known), SpaceIgnore::with_defaults());
    let rules = TreeRules::Workspace(&ignore);
    let compared = |files| compare(rules, &known, &listing(files), PassPurpose::Awaited).unwrap();
    let (first, second) = (compared(first), compared(second));
    let mut unstored: BTreeSet<u64> = unstored.iter().copied().collect();
    let dirs = confirm_dirs(&known, &first, &second, &unstored);
    unstored.extend(dirs.deferred.iter().map(|change| change.state.ino));
    let rest = confirm_removals(rules, &known, (&first, &second), &unstored, true);
    let path = |change: &Change| change.path.clone();
    let files = rest
        .into_files
        .iter()
        .map(|e| (path(&e.change), e.removed.clone()));
    Proof {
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
fn the_old_name_of_a_file_that_could_not_be_stored_stays() {
    let known: Files<'_> = &[("d", 'd', 1), ("d/a", 'f', 2), ("d/b", 'f', 3)];
    // `d/a` was renamed to `x`, which could not be read. So `d` stays as well.
    let now: Files<'_> = &[("x", 'f', 2)];
    assert_eq!(prove(known, now, now, &[2]).remove, ["d/b"]);
    assert_eq!(prove(known, now, now, &[]).remove, ["d/b", "d/a", "d"]);
    let hidden: Files<'_> = &[("x", 'h', 2)];
    assert_eq!(prove(known, hidden, &[], &[]).remove, ["d/b"]);
    assert_eq!(prove(known, &[], hidden, &[]).remove, ["d/b"]);
}

#[test]
fn a_directory_that_cannot_be_read_keeps_what_was_below_its_old_name() {
    let known: Files<'_> = &[
        ("d", 'd', 1),
        ("d/a", 'f', 2),
        ("d/e", 'd', 3),
        ("d/e/b", 'f', 4),
    ];
    let now: Files<'_> = &[("x", 'h', 1)];
    assert_eq!(prove(known, now, now, &[]).remove, [""; 0]);
}

#[test]
fn a_file_becomes_a_directory_in_both_listings() {
    let known: Files<'_> = &[("a", 'f', 1), ("b", 'f', 2)];
    let now: Files<'_> = &[("a", 'd', 3), ("a/b", 'f', 2)];
    let proof = prove(known, now, now, &[]);
    assert_eq!(
        (proof.dirs, proof.remove),
        (vec!["a".into(), "a/b".into()], vec!["b".into()])
    );
    assert_eq!(proof.deferred.len(), 0);
    // With one listing only, `a/b` has to wait, and so has the removal of `b`.
    let proof = prove(known, &known[..1], now, &[]);
    assert_eq!(proof.deferred, ["a", "a/b"]);
    assert!(proof.dirs.is_empty() && proof.remove.is_empty());
    // The file that was `a` is elsewhere and could not be stored.
    let proof = prove(known, now, now, &[1]);
    assert_eq!(proof.deferred, ["a", "a/b"]);
    assert!(proof.dirs.is_empty() && proof.remove.is_empty());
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
    assert_eq!(
        proof.files,
        [("d".into(), vec!["d/e".into(), "d/a".into()])]
    );
    assert_eq!(proof.remove, ["x"]);
    // While anything below it is kept, the file that it is now waits, and keeps its old name.
    for (first, unstored) in [(known, &[][..]), (now, &[2][..]), (now, &[4][..])] {
        let proof = prove(known, first, now, unstored);
        assert_eq!(proof.files.len(), 0);
        assert_eq!(proof.deferred, ["d"]);
        assert!(!proof.remove.contains(&"x".to_owned()));
    }
}

#[test]
fn one_file_that_waits_can_hold_up_the_next() {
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
    assert_eq!(proof.files.len(), 3);
    assert!(proof.remove.is_empty() && proof.deferred.is_empty());
    let proof = prove(known, now, now, &[2]);
    assert_eq!(proof.deferred, ["a", "b", "c"]);
    assert_eq!(proof.files.len(), 0);
}

#[test]
fn objects_go_last_and_only_after_the_refs() {
    let known: Files<'_> = &[
        (".git", 'd', 1),
        (".git/hooks", 'd', 2),
        (".git/objects", 'd', 3),
        (".git/objects/aa", 'f', 4),
        (".git/z", 'f', 5),
    ];
    let known = noted(known);
    let found = listing(&[(".git", 'd', 1), (".git/objects", 'd', 3)]);
    let rules = TreeRules::Repository;
    let compared = compare(rules, &known, &found, PassPurpose::Awaited).unwrap();
    let removed = |git_is_stored| {
        let both = (&compared, &compared);
        confirm_removals(rules, &known, both, &BTreeSet::new(), git_is_stored).remove
    };
    assert_eq!(removed(true), [".git/z", ".git/hooks", ".git/objects/aa"]);
    assert_eq!(removed(false), [".git/z", ".git/hooks"]);
}
