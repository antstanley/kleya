use super::*;
use crate::model::Blake3Digest;

const HOST: [u8; 32] = [0xA1; 32];
const COPY: &str = ".conflict-a1a1a1a1";

fn file_at(content: &str, mtime_ns: u64) -> SharedEntry {
    let payload = InodePayload::Inline {
        data_b64: content.to_owned(),
    };
    SharedEntry::File {
        payload,
        mode: 0o644,
        size: 1,
        mtime_ns,
    }
}

/// Paths with their contents. A path that ends with `/` is a directory.
fn tree(entries: &[(&str, &str)]) -> Tree {
    let entry = |(path, content): &(&str, &str)| match path.strip_suffix('/') {
        Some(dir) => (dir.to_owned(), SharedEntry::Dir { mode: 0o755 }),
        None => ((*path).to_owned(), file_at(content, 1)),
    };
    entries.iter().map(entry).collect()
}

fn known(tree: &Tree) -> Bases<String, SharedEntry> {
    let mut bases = Bases::default();
    for (path, entry) in tree {
        bases.applied(path, Some(entry));
    }
    bases
}

fn merge(base: &Tree, local: &Tree, stored: &Tree) -> PathMerge {
    let merge = merge_paths(&PathMergeInput {
        endpoint: &IrohEndpointId::from_bytes(HOST),
        bases: &known(base),
        local,
        stored,
    });
    assert_eq!(merge.publishes(), merge.stored != *stored);
    let mut changed = local.clone();
    for change in &merge.changes {
        assert_eq!(changed.get(&change.path), change.from.as_ref());
        assert_eq!(
            change.is_stored,
            stored.get(&change.path) == change.to.as_ref()
        );
        match &change.to {
            Some(to) => changed.insert(change.path.clone(), to.clone()),
            None => changed.remove(&change.path),
        };
        assert!(is_tree(&changed), "{} comes too early", change.path);
    }
    assert_eq!(changed, merge.stored);
    merge
}

fn copies(merge: &PathMerge) -> Vec<(&str, &str)> {
    let conflicts = merge.conflicts.iter();
    conflicts
        .map(|(path, copy)| (path.as_str(), copy.as_str()))
        .collect()
}

#[test]
fn a_change_of_one_side_stands_without_a_copy() {
    let base = tree(&[("d/", ""), ("d/a", "1"), ("d/b", "1"), ("d/c", "1")]);
    let local = tree(&[("d/", ""), ("d/a", "2"), ("d/b", "1"), ("d/new", "1")]);
    let stored = tree(&[("d/", ""), ("d/a", "1"), ("d/c", "1")]);
    let merged = merge(&base, &local, &stored);
    assert_eq!(
        merged.stored,
        tree(&[("d/", ""), ("d/a", "2"), ("d/new", "1")])
    );
    assert!(merged.conflicts.is_empty());
    // The other host gets the same.
    assert_eq!(merge(&base, &stored, &local).stored, merged.stored);
}

#[test]
fn a_deletion_wins_over_another_time_or_mode() {
    let base = tree(&[("a", "1"), ("d/", ""), ("d/b", "1")]);
    let mut local = base.clone();
    local.insert("a".into(), file_at("1", 9));
    local.insert("d".into(), SharedEntry::Dir { mode: 0o700 });
    assert_eq!(merge(&base, &local, &Tree::new()).stored, Tree::new());
    // The directory stays for what is new in it.
    local.insert("d/new".into(), file_at("2", 9));
    let merged = merge(&base, &local, &Tree::new());
    let left: Vec<&String> = merged.stored.keys().collect();
    assert_eq!(left, ["d", "d/new"]);
}

#[test]
fn a_file_in_place_of_a_directory_leaves_it_to_new_files() {
    let base = tree(&[("d/", ""), ("d/a", "1")]);
    let local = tree(&[("d", "2")]);
    let stored = tree(&[("d/", ""), ("d/a", "1"), ("d/b", "3")]);
    let merged = merge(&base, &local, &stored);
    let copy = format!("d{COPY}");
    let expected = tree(&[("d/", ""), ("d/b", "3"), (&copy, "2")]);
    assert_eq!(merged.stored, expected);
    assert_eq!(copies(&merged), [("d", copy.as_str())]);
}

#[test]
fn a_directory_with_files_gets_another_mode() {
    let base = tree(&[("d/", ""), ("d/a", "1")]);
    let mut local = base.clone();
    local.insert("d".into(), SharedEntry::Dir { mode: 0o700 });
    assert_eq!(merge(&base, &local, &base).stored, local);
    assert_eq!(merge(&base, &base, &local).stored, local);
}

#[test]
fn a_deletion_never_wins_over_new_content() {
    let (base, changed) = (tree(&[("a", "1")]), tree(&[("a", "2")]));
    for merged in [
        merge(&base, &changed, &Tree::new()),
        merge(&base, &Tree::new(), &changed),
    ] {
        assert_eq!(merged.stored, changed);
        assert!(merged.conflicts.is_empty());
    }
}

#[test]
fn the_stored_file_keeps_its_path_and_the_local_one_is_copied_first() {
    let base = tree(&[("a", "1")]);
    let merged = merge(&base, &tree(&[("a", "2")]), &tree(&[("a", "3")]));
    let copy = format!("a{COPY}");
    assert_eq!(merged.stored, tree(&[("a", "3"), (&copy, "2")]));
    assert_eq!(copies(&merged), [("a", copy.as_str())]);
    let order: Vec<&str> = merged.changes.iter().map(|it| it.path.as_str()).collect();
    assert_eq!(order, [copy.as_str(), "a"]);
}

#[test]
fn equal_content_needs_no_copy() {
    let local = Tree::from([("a".to_owned(), file_at("2", 5))]);
    let stored = Tree::from([("a".to_owned(), file_at("2", 6))]);
    let merged = merge(&tree(&[("a", "1")]), &local, &stored);
    assert_eq!(merged.stored, stored);
    assert!(merged.conflicts.is_empty() && !merged.publishes());
}

#[test]
fn a_file_and_a_directory_of_one_name_are_both_kept() {
    let (file, dir) = (tree(&[("a", "1")]), tree(&[("a/", ""), ("a/b", "2")]));
    let copy = format!("a{COPY}");
    let merged = merge(&Tree::new(), &file, &dir);
    assert_eq!(
        merged.stored,
        tree(&[("a/", ""), ("a/b", "2"), (&copy, "1")])
    );
    // Here the directory gives way, and its files stay together.
    let merged = merge(&Tree::new(), &dir, &file);
    let moved = [(format!("{copy}/"), ""), (format!("{copy}/b"), "2")];
    let mut expected = file;
    expected.extend(tree(
        &moved.each_ref().map(|(path, it)| (path.as_str(), *it)),
    ));
    assert_eq!(merged.stored, expected);
    assert_eq!(copies(&merged), [("a/b", format!("{copy}/b").as_str())]);
}

#[test]
fn a_directory_comes_back_for_what_another_host_put_into_it() {
    let base = tree(&[("d/", "")]);
    let filled = tree(&[("d/", ""), ("d/a", "1")]);
    assert_eq!(merge(&base, &Tree::new(), &filled).stored, filled);
    assert_eq!(merge(&base, &filled, &Tree::new()).stored, filled);
}

#[test]
fn a_copy_hides_no_other_file() {
    let (first, second) = (format!("a{COPY}"), format!("a{COPY}-2"));
    let (third, fourth) = (format!("a{COPY}-3"), format!("a{COPY}-4"));
    let taken = [(first.as_str(), "x"), (&second, "y"), (&third, "z")];
    let with = |content| tree(&[&[("a", content)][..], &taken].concat());
    let merged = merge(&with("1"), &with("2"), &with("3"));
    assert_eq!(copies(&merged), [("a", fourth.as_str())]);
    // A copy with the same content is there already.
    let merged = merge(&with("1"), &with("y"), &with("3"));
    assert_eq!(copies(&merged), [("a", second.as_str())]);
    assert!(!merged.publishes());
    // A copy that conflicts itself gets a number and not another suffix.
    for name in [&first, &second] {
        let of = |content| tree(&[(name, content)]);
        let merged = merge(&of("1"), &of("2"), &of("3"));
        let expected = if *name == first { &second } else { &first };
        assert_eq!(copies(&merged), [(name.as_str(), expected.as_str())]);
    }
    // This only looks like one.
    let name = format!("a{COPY}-x");
    let of = |content| tree(&[(&name, content)]);
    let merged = merge(&of("1"), &of("2"), &of("3"));
    assert_eq!(
        copies(&merged),
        [(name.as_str(), format!("{name}{COPY}").as_str())]
    );
}

#[test]
fn the_name_of_a_copy_fits_the_limit() {
    let name = "n".repeat(FILE_NAME_BYTES_MAX);
    let path = format!("d/{name}");
    let of = |content| tree(&[("d/", ""), (&path, content)]);
    let merged = merge(&of("1"), &of("2"), &of("3"));
    let copy = &merged.conflicts[&path];
    assert_eq!(copy.len(), "d/".len() + FILE_NAME_BYTES_MAX);
    assert!(copy.ends_with(COPY));
}

#[test]
fn only_what_both_sides_have_becomes_a_base() {
    let (base, stored) = (tree(&[("a", "1")]), tree(&[("a", "1"), ("theirs", "1")]));
    let local = tree(&[("a", "2")]);
    let merged = merge(&base, &local, &stored);
    let names: Vec<&String> = merged.agreed.keys().collect();
    assert_eq!(names, ["a"]);
    assert!(!merged.agreed["a"].1, "it is not stored yet");
    let mut bases = known(&base);
    bases.sending(Blake3Digest::hash(b"root"), &merged.agreed);
    bases.record(&merged.agreed, true);
    // The host stopped before it made its own change, which must not look like a deletion.
    let again = merge_paths(&PathMergeInput {
        endpoint: &IrohEndpointId::from_bytes(HOST),
        bases: &bases,
        local: &local,
        stored: &merged.stored,
    });
    assert!(!again.publishes());
    assert_eq!(again.changes.len(), 1);
    assert_eq!(again.changes[0].path, "theirs");
}
