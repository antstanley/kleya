use super::*;

#[test]
fn a_path_is_taken_by_files_at_above_and_below_it() {
    let mut taken = Taken::default();
    taken.0.extend(["a/b".to_owned(), "a/b.c".to_owned()]);
    for path in ["a", "a/b", "a/b/c", "a/b/c/d", "a/b.c", "a/b.c/d"] {
        assert!(taken.is_taken(path), "{path}");
    }
    for path in ["a/c", "a/b.", "a/b.cd", "a/bb/c", "aa", "b", "a.b"] {
        assert!(!taken.is_taken(path), "{path}");
    }
    assert!(!Taken::default().is_taken("a/b"));
}

#[test]
fn all_files_together_ask_for_so_many_chunks_ahead() {
    const EACH: usize = 2 * RESTORE_CHUNKS_AHEAD;
    let digest = |at: usize| Blake3Digest::hash(&at.to_le_bytes());
    let digests: Vec<_> = (0..3 * EACH).map(digest).collect();
    let mut ahead = Ahead::new(&digests);
    // The first file takes all, and gives one back with each chunk that it comes to.
    assert_eq!(ahead.need(0), digests[1..=RESTORE_CHUNKS_AHEAD]);
    assert!(ahead.need(EACH).is_empty() && ahead.need(2 * EACH).is_empty());
    assert_eq!(ahead.need(1), [digest(RESTORE_CHUNKS_AHEAD + 1)]);
    // One that is given up leaves its share to the others.
    ahead.settle(0..EACH);
    assert_eq!(ahead.count, 0);
    let expected = EACH + 2..EACH + 2 + RESTORE_CHUNKS_AHEAD;
    assert_eq!(ahead.need(EACH + 1), digests[expected]);
    // What nobody has asked for ahead takes no share, and nothing is behind the last one.
    ahead.settle(EACH..2 * EACH);
    assert!(ahead.need(3 * EACH - 1).is_empty() && ahead.count == 0);
}
