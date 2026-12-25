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
