use super::*;
use crate::{
    crypto::{sign_snapshot_header, HybridSigningKeyPair, SnapshotContent, SnapshotRoots},
    limits::REF_COMPONENT_BYTES_MAX,
    merkle::hash_directory,
    model::{IrohEndpointId, SliceKind},
    shared::read_refs,
};
use std::collections::BTreeMap;

fn oid(first: u8) -> Oid {
    Oid::from_bytes([first; 20]).unwrap()
}

fn workspace() -> WorkspaceName {
    WorkspaceName::new("agent-1").unwrap()
}

fn directory_entry(name: String, children_blake3: Blake3Digest) -> InodeEntry {
    InodeEntry {
        name,
        mode: 0o755,
        mtime_ns: 0,
        size: 0,
        payload: InodePayload::Dir { children_blake3 },
    }
}

fn file_entry(name: &str, content: &str) -> InodeEntry {
    InodeEntry {
        name: name.into(),
        mode: 0o444,
        mtime_ns: 0,
        size: content.len() as u64,
        payload: InodePayload::Inline {
            data_b64: B64.encode(content),
        },
    }
}

type Directories = BTreeMap<Blake3Digest, Vec<InodeEntry>>;

/// The directory that contains `files`, given by path and content.
fn directory(all: &mut Directories, files: &[(&str, &str)]) -> Blake3Digest {
    let mut entries = Vec::new();
    let mut below: BTreeMap<&str, Vec<(&str, &str)>> = BTreeMap::new();
    for (path, content) in files {
        if let Some((dir, rest)) = path.split_once('/') {
            below.entry(dir).or_default().push((rest, content));
        } else {
            entries.push(file_entry(path, content));
        }
    }
    for (dir, files) in below {
        let digest = directory(all, &files);
        entries.push(directory_entry(dir.into(), digest));
    }
    entries.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    let digest = hash_directory(&entries).unwrap();
    all.insert(digest, entries);
    digest
}

/// A snapshot that was put together. Files below `worktree/` are the state of the worktree, and the
/// others are contributed.
fn bundle(files: Option<&[(&str, &str)]>) -> SnapshotBundle {
    let mut directories = Directories::new();
    let signer = HybridSigningKeyPair::from_seeds([1; 32], [2; 32]).unwrap();
    let author = IrohEndpointId::from_bytes([3; 32]);
    let (mut state, mut linked) = (Vec::new(), Vec::new());
    for (path, content) in files.unwrap_or_default() {
        match path.strip_prefix("worktree/") {
            Some(path) => state.push((path, *content)),
            None => linked.push((*path, *content)),
        }
    }
    let roots = SnapshotRoots {
        root_tree: directory(&mut directories, &[]),
        linked_tree: files.map(|_| directory(&mut directories, &linked)),
        worktree_tree: (!state.is_empty()).then(|| directory(&mut directories, &state)),
        lacks_contribution: false,
    };
    let content = SnapshotContent {
        roots,
        listed_tree: roots.linked_tree,
        files_part: Some(Blake3Digest::hash(b"files")),
        parts: Vec::new(),
        is_part: false,
    };
    let slice = SliceKind::LeasedWorkspace;
    let space = signer.space_id();
    let header = sign_snapshot_header(
        &signer,
        space,
        slice,
        Some(workspace()),
        1,
        1,
        None,
        content,
        1,
        author,
        None,
    );
    SnapshotBundle {
        header: header.unwrap(),
        directories,
        manifests: BTreeMap::new(),
    }
}

#[test]
fn only_known_files_of_a_linked_tree_are_used() {
    let (object, pack) = (oid(0xab).to_string(), "12".repeat(20));
    let head = format!("{}\n", oid(7));
    let loose = format!("repo/.git/objects/{}/{}", &object[..2], &object[2..]);
    let packed = format!("repo/.git/objects/pack/pack-{pack}");
    let lone_index = format!("repo/.git/objects/pack/pack-{}.idx", "34".repeat(20));
    let (operation, view) = ("5a".repeat(64), "6b".repeat(64));
    let files = [
        ("artifacts/plan.md", "a plan"),
        ("head", head.as_str()),
        ("worktree/HEAD", "ref: refs/heads/main"),
        (loose.as_str(), "an object"),
        (&format!("{packed}.idx"), "its index"),
        (&format!("{packed}.pack"), "a pack"),
        (&format!("{packed}.rev"), "made again here"),
        (&lone_index, "an index without a pack"),
        ("repo/.git/packed-refs", "refs"),
        (
            &format!("repo/.jj/repo/op_store/operations/{operation}"),
            "op",
        ),
        (&format!("repo/.jj/repo/op_store/views/{view}"), "view"),
        (&format!("repo/.jj/repo/op_heads/heads/{operation}"), ""),
        ("repo/.git/config", "[core] fsmonitor = run-me"),
        ("repo/.git/hooks/post-checkout", "run me"),
        ("repo/.git/refs/heads/x", "not in this file"),
        ("repo/.git/worktrees/other/HEAD", "not mine"),
        ("elsewhere/file", "unknown"),
    ];
    let bundle = bundle(Some(&files));
    let linked = bundle.linked_files().unwrap();
    assert_eq!(linked.head, Some(oid(7)));
    assert_eq!(
        linked.refs.map(|entry| entry.name.as_str()),
        Some("packed-refs")
    );
    assert_eq!(linked.objects.keys().collect::<Vec<_>>(), [&oid(0xab)]);
    assert_eq!(linked.packs.keys().collect::<Vec<_>>(), [&pack]);
    let found = linked.packs[&pack];
    assert_eq!(found.pack.name, format!("pack-{pack}.pack"));
    assert_eq!(found.index.unwrap().name, format!("pack-{pack}.idx"));
    let operations: Vec<&String> = linked.operations.keys().collect();
    let store = ".jj/repo/op_store";
    let expected = [
        format!("{store}/operations/{operation}"),
        format!("{store}/views/{view}"),
    ];
    assert_eq!(operations, expected.iter().collect::<Vec<_>>());
    assert_eq!(linked.operation_heads, BTreeSet::from([operation]));
    let names = |root: Option<Blake3Digest>| {
        let files = bundle.files_below(&root.unwrap()).unwrap();
        files.into_iter().map(|(path, _)| path).collect::<Vec<_>>()
    };
    assert_eq!(names(linked.worktree), ["HEAD"]);
    assert_eq!(names(linked.artifacts), ["plan.md"]);
}

#[test]
fn a_snapshot_without_or_with_an_unusable_linked_tree_gives_nothing() {
    assert_eq!(bundle(None).linked_files().unwrap(), LinkedFiles::default());
    let files = [("head", "main"), ("repo", "a file"), ("worktree", "a file")];
    let bundle = bundle(Some(&files));
    assert_eq!(bundle.linked_files().unwrap(), LinkedFiles::default());
}

#[test]
fn a_contribution_that_was_not_read_is_no_empty_one() {
    let mut bundle = bundle(Some(&[("head", "a commit"), ("repo/.git/packed-refs", "")]));
    assert!(bundle.linked_files().unwrap().refs.is_some());
    let root = bundle.header.linked_tree.unwrap();
    bundle.directories.remove(&root).unwrap();
    assert!(bundle.linked_files().is_err());
    assert!(bundle.linked_entries().is_err());
}

#[test]
fn a_tree_that_repeats_itself_ends_at_a_limit() {
    let nested = |levels: usize, width: usize| {
        let mut directories = Directories::new();
        let mut digest = directory(&mut directories, &[("file", "x")]);
        for _ in 1..levels {
            let entries: Vec<InodeEntry> = (0..width)
                .map(|at| directory_entry(format!("{at:04}"), digest))
                .collect();
            digest = hash_directory(&entries).unwrap();
            directories.insert(digest, entries);
        }
        let mut bundle = bundle(None);
        bundle.directories.extend(directories);
        let files = bundle.files_below(&digest).map(|files| files.len());
        files.ok()
    };
    assert_eq!(nested(LINKED_DEPTH_MAX - 1, 1), Some(1));
    assert_eq!(nested(LINKED_DEPTH_MAX, 1), Some(1));
    assert_eq!(nested(LINKED_DEPTH_MAX + 1, 1), None);
    // Directories of 706 in 706 with a file in each are 997,578 entries, and one more 1,000,405.
    assert_eq!(nested(3, 706), Some(706 * 706));
    assert_eq!(nested(3, 707), None);
}

#[test]
fn a_linked_tree_has_a_limit_of_entries() {
    const WIDTH: usize = 1_000;
    let files_with = |more: usize| {
        let file = |at: usize| file_entry(&format!("{at:04}"), "x");
        let inner: Vec<InodeEntry> = (0..WIDTH - 1).map(file).collect();
        let digest = hash_directory(&inner).unwrap();
        let dirs = (0..WIDTH - 1).map(|at| directory_entry(format!("{at:04}"), digest));
        // WIDTH - 1 directories and as many files in each, and the rest at the top.
        let rest = LINKED_FILES_MAX - (WIDTH - 1) * WIDTH + more;
        let outer: Vec<InodeEntry> = dirs.chain((WIDTH..WIDTH + rest).map(file)).collect();
        let root = hash_directory(&outer).unwrap();
        let mut bundle = bundle(None);
        bundle.directories.extend([(digest, inner), (root, outer)]);
        bundle.files_below(&root).map(|files| files.len()).ok()
    };
    assert_eq!(files_with(0), Some(LINKED_FILES_MAX - (WIDTH - 1)));
    assert_eq!(files_with(1), None);
}

/// Long names of directories count again for each file below them.
#[test]
fn a_linked_tree_has_a_limit_of_all_paths_together() {
    const NAME: usize = 250;
    let files_with = |size: usize| {
        let inner: Vec<InodeEntry> = (0..1_000)
            .map(|at| file_entry(&format!("{at:0NAME$}"), "x"))
            .collect();
        let digest = hash_directory(&inner).unwrap();
        // The name itself, and that with a slash before each of the files.
        let each = NAME + inner.len() * (NAME + 1 + NAME);
        let dirs = (0..size / each).map(|at| directory_entry(format!("{at:0NAME$}"), digest));
        let rest = size % each;
        let files = (0..rest / NAME).map(|at| file_entry(&format!("{at:x>NAME$}"), "x"));
        let last = file_entry(&"y".repeat(rest % NAME), "x");
        let outer: Vec<InodeEntry> = dirs.chain(files).chain([last]).collect();
        let root = Blake3Digest::hash(b"root");
        let directories = Directories::from([(digest, inner), (root, outer)]);
        files_below(&directories, &root).map(|files| files.len())
    };
    assert!(files_with(CONTRIBUTION_BYTES_MAX - 1).is_ok());
    assert!(files_with(CONTRIBUTION_BYTES_MAX).is_ok_and(|count| count < LINKED_FILES_MAX));
    let refused = files_with(CONTRIBUTION_BYTES_MAX + 1);
    assert!(matches!(refused, Err(SpaceError::PayloadTooLarge { .. })));
}

#[test]
fn branches_are_contributed_and_what_stays_is_named() {
    let packed = format!(
        "{} refs/heads/feat/x\n{} refs/heads/head\n{} refs/heads/head/x\n{} refs/heads/main\n\
         {} refs/jj/keep/1\n{} refs/jj/keep/{}\n{} refs/notes/a\n{} refs/remotes/origin/main\n\
         {} refs/stash\n{} refs/tags/v1\n",
        oid(1),
        oid(2),
        oid(2),
        oid(3),
        oid(4),
        oid(9),
        oid(9),
        oid(5),
        oid(6),
        oid(7),
        oid(8)
    );
    // Git itself keeps no `head/x` beside `head`, so the names come from two files.
    let packed = packed.replace(&format!("{} refs/heads/head\n", oid(2)), "");
    let links = [
        ("refs/heads/alias", &b"ref: refs/heads/main\n"[..]),
        ("refs/heads/unborn", b"ref: refs/heads/none\n"),
        (
            "refs/remotes/origin/HEAD",
            b"ref: refs/remotes/origin/main\n",
        ),
        ("refs/tags/latest", b"ref: refs/tags/v1\n"),
        ("refs/tags/nothing", b"ref: refs/tags/none\n"),
    ];
    let files = read_refs(Some(packed.as_bytes()), links).unwrap();
    let found = contributed_branches(&files);
    let names: Vec<&str> = found.branches.keys().map(RefName::as_str).collect();
    let expected = ["refs/heads/alias", "refs/heads/feat/x", "refs/heads/main"];
    assert_eq!(names, expected);
    assert_eq!(found.branches.values().next(), Some(&oid(3)));
    let left_out = [
        "refs/heads/head/x",
        "refs/heads/unborn",
        "refs/notes/a",
        "refs/stash",
        "refs/tags/nothing",
    ];
    assert_eq!(found.left_out, left_out.map(String::from).into());
    // A mark of `jj` has the name of its commit.
    let mark = RefName::new(format!("refs/jj/keep/{}", oid(9))).unwrap();
    assert_eq!(found.kept, BTreeMap::from([(mark, oid(9))]));
    // The one of the remote is not a copy of a link, which a fetch makes again.
    let passed_on = [
        ("refs/remotes/origin/main", oid(6)),
        ("refs/tags/latest", oid(8)),
        ("refs/tags/v1", oid(8)),
    ];
    let passed_on = passed_on.map(|(name, oid)| (RefName::new(name).unwrap(), oid));
    assert_eq!(found.passed_on, BTreeMap::from(passed_on));

    let mut all = found.branches.clone();
    all.extend(found.for_next_holder());
    let encoded = encode_branches(&all).unwrap();
    let read = read_refs(Some(encoded.as_bytes()), []).unwrap();
    let read = contributed_branches(&read);
    let read = (read.branches, read.kept, read.passed_on);
    let found = (found.branches, found.kept, found.passed_on);
    assert_eq!(read, found);
}

#[test]
fn what_cannot_be_contributed_is_left_out_and_only_a_tag_is_named() {
    let name = |text: &str| RefName::new(text).unwrap();
    let passed_on = BTreeMap::from([
        (name("refs/remotes/origin/gone"), oid(1)),
        (name("refs/remotes/origin/main"), oid(2)),
        (name("refs/tags/gone"), oid(1)),
        (name("refs/tags/v1"), oid(2)),
    ]);
    let mut found = ContributedBranches {
        passed_on,
        ..ContributedBranches::default()
    };
    found.leave_out_missing(&[oid(1)].into());
    let there: Vec<&str> = found.passed_on.keys().map(RefName::as_str).collect();
    assert_eq!(there, ["refs/remotes/origin/main", "refs/tags/v1"]);
    assert_eq!(found.left_out, ["refs/tags/gone".to_owned()].into());
    assert_eq!(
        found.tags().collect::<Vec<_>>(),
        [(&name("refs/tags/v1"), oid(2))]
    );
    // A name that no host could hold as a file is not contributed either.
    let long = format!("refs/tags/{}", "t".repeat(REF_COMPONENT_BYTES_MAX + 1));
    let fits = format!("refs/tags/{}", "t".repeat(REF_COMPONENT_BYTES_MAX));
    let packed = format!("{} {fits}\n{} {long}\n", oid(3), oid(3));
    let found = contributed_branches(&read_refs(Some(packed.as_bytes()), []).unwrap());
    assert_eq!(found.passed_on, BTreeMap::from([(name(&fits), oid(3))]));
    assert_eq!(found.left_out, [long].into());
}

#[test]
fn only_state_of_the_worktree_and_artifacts_get_out_of_a_linked_tree() {
    let files = [
        ("worktree/HEAD", "ref: refs/heads/main"),
        ("worktree/HEAD.lock", ""),
        ("worktree/logs/HEAD", "moves"),
        ("worktree/config.worktree", "[core] fsmonitor = run-me"),
        ("worktree/modules/lib/hooks/post-checkout", "run me"),
        ("worktree/gitdir", "elsewhere"),
        ("artifacts/plan.md", "a plan"),
        ("artifacts/.ws/agent-2/plan.md", "a plan of somebody else"),
        ("artifacts/a/.ws/plan.md", "a plan in an odd place"),
        ("artifacts/.nfs0123456789ab", "a plan that is open"),
        ("artifacts/a/.kleya-publish-1/x", "half a plan"),
    ];
    let mut bundle = bundle(Some(&files));
    let link = InodeEntry {
        name: "link".into(),
        mode: 0o777,
        mtime_ns: 0,
        size: 4,
        payload: InodePayload::Symlink {
            target: "/etc".into(),
        },
    };
    let names = |files: Result<Vec<(String, &InodeEntry)>>| {
        let files = files.unwrap().into_iter();
        files.map(|(path, _)| path).collect::<Vec<_>>()
    };
    for root in ["worktree", "artifacts"] {
        let linked = bundle.linked_files().unwrap();
        let root = match root {
            "worktree" => linked.worktree.unwrap(),
            _ => linked.artifacts.unwrap(),
        };
        // The digest no longer fits, which does not matter here.
        let entries = bundle.directories.get_mut(&root).unwrap();
        entries.push(link.clone());
        assert!(names(bundle.files_below(&root)).contains(&"link".to_owned()));
    }
    let linked = bundle.linked_files().unwrap();
    let (worktree, artifacts) = (linked.worktree.unwrap(), linked.artifacts.unwrap());
    let state = bundle.worktree_files(&workspace(), &worktree);
    assert_eq!(names(state), ["HEAD", "logs/HEAD"]);
    let artifacts = bundle.artifact_files(&artifacts);
    assert_eq!(names(artifacts), ["a/.ws/plan.md", "plan.md"]);
}

#[test]
fn bookmarks_are_added_and_no_commit_is_hidden_by_another() {
    let name = |text: &str| RefName::new(text).unwrap();
    let mut found = ContributedBranches::default();
    found.branches.insert(name("refs/heads/main"), oid(1));
    found.branches.insert(name("refs/heads/a/b"), oid(2));
    found.add_bookmarks([
        ("main", oid(1)),
        ("new", oid(3)),
        ("main", oid(4)),
        ("main", oid(4)),
        ("a", oid(5)),
        ("head", oid(6)),
        ("..", oid(7)),
    ]);
    let short = |n: u8| oid(n).to_string()[..CONFLICT_HEX_LEN].to_owned();
    let expected = BTreeMap::from([
        (name("refs/heads/main"), oid(1)),
        (name("refs/heads/a/b"), oid(2)),
        (name("refs/heads/new"), oid(3)),
        (name(&format!("refs/heads/main-{}", short(4))), oid(4)),
        (name(&format!("refs/heads/a-{}", short(5))), oid(5)),
    ]);
    assert_eq!(found.branches, expected);
    let left_out = ["refs/heads/..", "refs/heads/head"].map(String::from);
    assert_eq!(found.left_out, left_out.into());
}

#[test]
fn a_contribution_is_shown_below_the_name_of_its_workspace() {
    let name = |text: &str| RefName::new(text).unwrap();
    // It has room below `refs/heads/`, but not below the longer name of the place.
    let long = format!(
        "refs/heads/{}/{}",
        vec!["d".repeat(200); 4].join("/"),
        "d".repeat(206)
    );
    let branches = BTreeMap::from([
        (name("refs/heads/feat/x"), oid(1)),
        (name("refs/heads/head"), oid(2)),
        (name("refs/heads/main"), oid(3)),
        (name("refs/tags/v1"), oid(4)),
        (name(&long), oid(5)),
    ]);
    let (shown, left_out) = shown_refs(&workspace(), Some(oid(9)), &branches);
    let shown: Vec<(&str, Oid)> = shown
        .iter()
        .map(|(name, oid)| (name.as_str(), *oid))
        .collect();
    let dir = "refs/space/agent-1";
    let expected = [
        (format!("{dir}/feat/x"), oid(1)),
        (format!("{dir}/head"), oid(9)),
        (format!("{dir}/main"), oid(3)),
    ];
    assert_eq!(
        shown,
        expected.each_ref().map(|(name, oid)| (name.as_str(), *oid))
    );
    assert!(left_out.contains("refs/heads/head") && left_out.contains("refs/tags/v1"));
    let (shown, _) = shown_refs(&workspace(), None, &BTreeMap::new());
    assert!(shown.is_empty());
}
