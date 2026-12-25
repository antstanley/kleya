use super::*;
use crate::{
    crypto::{sign_snapshot_header, HybridSigningKeyPair},
    limits::CONTRIBUTION_TAIL_BYTES,
    merkle::{build_file_entry, decode_snapshot, hash_directory},
    model::{IrohEndpointId, KeyId, SliceKind, SpaceId, WorkspaceName},
};

/// The objects of a snapshot, before anything is made of them.
#[derive(Clone)]
struct Objects {
    top: SnapshotBundle,
    parts: BTreeMap<Blake3Digest, SnapshotBundle>,
}

impl Objects {
    /// Read the snapshot with those of its parts that are what it says.
    fn read(&self) -> StoredSnapshot {
        let mut stored = StoredSnapshot::new(self.top.clone()).unwrap();
        for (digest, part) in &self.parts {
            let _ = stored.add(*digest, part.clone());
        }
        stored
    }

    fn contribution(&self) -> Result<SnapshotBundle> {
        self.read().contribution()
    }

    fn whole(&self) -> Result<SnapshotBundle> {
        self.read().whole()
    }

    fn rest(&self) -> Result<(SnapshotBundle, u64)> {
        self.read().rest()
    }

    fn part(&self, digest: &Blake3Digest) -> ContributionListing {
        self.read().into_parts().remove(digest).unwrap()
    }
}

struct Writer {
    keys: SpaceDomainKeys,
    signer: HybridSigningKeyPair,
    space: SpaceId,
    workspace: &'static str,
    epoch: u64,
}

impl Writer {
    fn new() -> Self {
        let signer = HybridSigningKeyPair::from_seeds([1; 32], [2; 32]).unwrap();
        Self {
            keys: SpaceDomainKeys::derive_from_master(&[4; 32], KeyId::FIRST),
            space: signer.space_id(),
            signer,
            workspace: "agent-1",
            epoch: 3,
        }
    }

    fn sign(&self, content: SnapshotContent) -> Result<SnapshotHeader> {
        let author = IrohEndpointId::from_bytes([3; 32]);
        let workspace = Some(WorkspaceName::new(self.workspace)?);
        let (space, slice) = (self.space, SliceKind::LeasedWorkspace);
        let signer = &self.signer;
        sign_snapshot_header(
            signer, space, slice, workspace, self.epoch, 1, None, content, 1, author, None,
        )
    }

    fn store(&self, tree: &SnapshotTree) -> Objects {
        let sealed = seal_snapshot(&self.keys, tree, |content| self.sign(content)).unwrap();
        let open = |bytes: &[u8]| decode_snapshot(&self.keys, bytes).unwrap();
        assert_eq!(Blake3Digest::hash(&sealed.top), sealed.digest);
        Objects {
            top: open(&sealed.top),
            parts: sealed.parts.iter().map(|(d, it)| (*d, open(it))).collect(),
        }
    }

    /// Replace the part `digest` by one with the content of `bundle` that this writer signs.
    fn replace(&self, stored: &mut Objects, digest: Blake3Digest, bundle: &SnapshotBundle) {
        let content = files_content(SnapshotRoots::from(&bundle.header));
        let header = self.sign(content).unwrap();
        let part = SnapshotBundle {
            header,
            ..bundle.clone()
        };
        stored.parts.insert(digest, part).unwrap();
    }
}

/// Tables that files are added to.
#[derive(Default)]
struct Tables(SnapshotTables);

impl Tables {
    fn file(&mut self, name: &str, content: &[u8]) -> InodeEntry {
        let file = build_file_entry(name, 0o644, 9, content).unwrap();
        self.0.manifests.extend(file.manifest);
        file.entry
    }

    fn dir(&mut self, entries: Vec<InodeEntry>) -> Blake3Digest {
        let digest = hash_directory(&entries).unwrap();
        self.0.directories.insert(digest, entries);
        digest
    }

    fn named_dir(&mut self, name: &str, entries: Vec<InodeEntry>) -> InodeEntry {
        InodeEntry {
            name: name.into(),
            mode: 0o755,
            size: 0,
            mtime_ns: 7,
            payload: InodePayload::Dir {
                children_blake3: self.dir(entries),
            },
        }
    }
}

/// Files, a worktree and a contribution of `artifacts` files, which need parts if they are many.
fn tree(artifacts: usize) -> SnapshotTree {
    tree_with(artifacts, 0)
}

/// The same with `objects` objects of Git, which are in other parts.
fn tree_with(artifacts: usize, objects: usize) -> SnapshotTree {
    let mut tables = Tables::default();
    let large: Vec<u8> = (0..60_000_u32).flat_map(u32::to_le_bytes).collect();
    let file = tables.file("main.rs", &large);
    let readme = tables.file("readme", b"read me");
    let source = tables.named_dir("src", vec![file]);
    let root_tree = tables.dir(vec![readme, source]);
    let index = tables.file("index", b"index");
    let worktree_tree = Some(tables.dir(vec![index]));
    let names = (0..artifacts).map(|n| format!("{n:05}"));
    let files = names.map(|name| tables.file(&name, name.repeat(300).as_bytes()));
    let mut files: Vec<InodeEntry> = files.collect();
    files.push(tables.file("large", &large[4..]));
    let artifacts = tables.named_dir("artifacts", files);
    let head = tables.file("head", b"a commit");
    let mut linked = vec![artifacts, head];
    if objects > 0 {
        let names = (0..objects).map(|n| format!("{n:038x}"));
        let files = names.map(|name| tables.file(&name, name.repeat(40).as_bytes()));
        let files = files.collect();
        let mut dir = tables.named_dir("ab", files);
        for name in ["objects", ".git", "repo"] {
            dir = tables.named_dir(name, vec![dir]);
        }
        linked.push(dir);
    }
    let linked_tree = Some(tables.dir(linked));
    SnapshotTree {
        roots: SnapshotRoots {
            root_tree,
            linked_tree,
            worktree_tree,
            lacks_contribution: false,
        },
        directories: tables.0.directories,
        manifests: tables.0.manifests,
    }
}

fn paths_below(bundle: &SnapshotBundle, root: &Blake3Digest) -> Vec<(String, InodeEntry)> {
    let files = bundle.files_below(root).unwrap().into_iter();
    files.map(|(path, entry)| (path, entry.clone())).collect()
}

fn paths(bundle: &SnapshotBundle) -> Vec<String> {
    let linked = bundle.header.linked_tree.as_ref();
    let files = linked.map(|root| bundle.files_below(root).unwrap());
    files.into_iter().flatten().map(|(path, _)| path).collect()
}

#[test]
fn what_was_stored_in_parts_is_put_together_again() {
    let writer = Writer::new();
    for artifacts in [0, 1, 200] {
        let tree = tree(artifacts);
        let stored = writer.store(&tree);
        let header = &stored.top.header;
        assert_eq!(stored.parts.len(), header.all_parts().count());
        assert_eq!(header.parts.is_empty(), artifacts < 200, "{artifacts}");
        let whole = stored.whole().unwrap();
        assert_eq!(whole.header, *header);
        assert_eq!(paths(&whole).len(), artifacts + 2);
        let chunks = |bundle: &SnapshotBundle| bundle.chunk_digests();
        let mut each = chunks(&stored.top);
        each.extend(stored.parts.values().flat_map(chunks));
        assert_eq!(chunks(&whole), each);
        let before = SnapshotBundle {
            header: header.clone(),
            directories: tree.directories.clone(),
            manifests: tree.manifests.clone(),
        };
        assert_eq!(chunks(&whole), chunks(&before));
        let tables = SnapshotTables {
            directories: tree.directories.clone(),
            manifests: tree.manifests.clone(),
        };
        assert_eq!(tables.chunk_digests(), chunks(&before));
        assert!(!tables.chunk_digests().is_empty());
        for root in [header.root_tree, header.worktree_tree.unwrap()] {
            let below = |it: &SnapshotBundle| paths_below(it, &root);
            assert_eq!(below(&whole), below(&before));
        }
        // The contribution alone needs no list of the files.
        let mut without_files = stored.clone();
        without_files.parts.remove(&header.files_part.unwrap());
        let contribution = without_files.contribution().unwrap();
        assert_eq!(paths(&contribution), paths(&whole));
        assert!(!contribution.directories.contains_key(&header.root_tree));
        assert!(without_files.whole().is_err());
        assert!(without_files.rest().is_err());
        assert_eq!(stored.rest().unwrap(), (whole, 0));
    }
}

#[test]
fn a_snapshot_without_a_contribution_has_none() {
    let writer = Writer::new();
    let mut tree = tree(0);
    tree.roots.linked_tree = None;
    let stored = writer.store(&tree);
    let header = &stored.top.header;
    assert_eq!((header.linked_tree, header.listed_tree), (None, None));
    assert!(stored.top.directories.is_empty());
    let whole = stored.whole().unwrap();
    assert_eq!(paths(&whole), [""; 0]);
    assert!(whole.linked_files().unwrap().worktree.is_some());
}

/// Nobody takes a snapshot that lacks its contribution for one without branches and artifacts.
#[test]
fn a_snapshot_says_that_it_lacks_a_contribution() {
    let writer = Writer::new();
    let mut tree = tree(0);
    tree.roots = SnapshotRoots {
        linked_tree: None,
        worktree_tree: None,
        lacks_contribution: true,
        ..tree.roots
    };
    assert!(!files_content(tree.roots).roots.lacks_contribution);
    let stored = writer.store(&tree);
    assert!(stored.top.header.lacks_contribution);
    assert!(stored.whole().unwrap().header.lacks_contribution);
    let files = stored.top.header.files_part.unwrap();
    assert!(!stored.parts[&files].header.lacks_contribution);
}

/// For each part in turn: a contribution without it is an error, and what a repair can keep says
/// that something is lost.
#[test]
fn a_part_that_is_not_there_is_never_taken_for_removed_files() {
    let writer = Writer::new();
    let stored = writer.store(&tree_with(200, 200));
    let parts = stored.top.header.parts.clone();
    assert_eq!(parts.len(), 2);
    let all = paths(&stored.whole().unwrap());
    for part in &parts {
        let mut damaged = stored.clone();
        damaged.parts.remove(part).unwrap();
        let missing = damaged.contribution().unwrap_err();
        assert!(matches!(missing, SpaceError::NotFound { .. }), "{missing}");
        assert!(damaged.whole().is_err());
        let (rest, lost) = damaged.rest().unwrap();
        assert_eq!(lost, 1);
        assert_ne!(rest.header.linked_tree, stored.top.header.linked_tree);
        let left = paths(&rest);
        assert!(left.len() < all.len() && left.iter().all(|path| all.contains(path)));
        assert!(left.contains(&"head".to_owned()));
        // What is left is a snapshot of its own again.
        let roots = SnapshotRoots::from(&rest.header);
        let again = SnapshotTree {
            roots,
            directories: rest.directories,
            manifests: rest.manifests,
        };
        assert_eq!(paths(&writer.store(&again).whole().unwrap()), left);
    }
    let mut damaged = stored;
    damaged.parts.retain(|digest, _| !parts.contains(digest));
    assert_eq!(damaged.rest().unwrap().1, 2);
}

/// The digests of the parts are signed, and beside them that of all files. So a writer whose
/// listing lacks something is found out as well.
#[test]
fn a_contribution_that_is_not_what_was_signed_is_refused() {
    let writer = Writer::new();
    let mut stored = writer.store(&tree(200));
    let part = stored.top.header.parts[0];
    let listing = stored.part(&part);
    let first = listing.paths().next().unwrap().to_owned();
    let fewer = ContributionListing::read(
        (
            &stored.parts[&part].directories,
            &stored.parts[&part].manifests,
        ),
        &stored.parts[&part].header.root_tree,
    );
    let mut fewer = fewer.unwrap().tree().unwrap();
    for entries in fewer.directories.values_mut() {
        entries.retain(|entry| !first.ends_with(&entry.name));
    }
    let entries: Vec<InodeEntry> = {
        let files = fewer.directories.values();
        files.max_by_key(|entries| entries.len()).unwrap().clone()
    };
    let mut tables = Tables::default();
    tables.0.manifests = fewer.manifests;
    let dir = tables.named_dir("artifacts", entries);
    let root = tables.dir(vec![dir]);
    let forged = SnapshotBundle {
        header: writer.sign(files_content(root.into())).unwrap(),
        directories: tables.0.directories,
        manifests: tables.0.manifests,
    };
    writer.replace(&mut stored, part, &forged);
    assert_eq!(
        stored.part(&part).paths().count(),
        listing.paths().count() - 1
    );
    let refused = stored.contribution().unwrap_err();
    assert!(
        matches!(refused, SpaceError::IntegrityMismatch { .. }),
        "{refused}"
    );
    assert_eq!(stored.rest().unwrap().1, 1, "something is lost");
}

#[test]
fn a_part_belongs_to_the_workspace_of_the_snapshot() {
    let writer = Writer::new();
    let stored = writer.store(&tree(200));
    let part = stored.top.header.parts[0];
    let bundle = stored.parts[&part].clone();
    let files = stored.top.header.files_part.unwrap();
    let other_space = Blake3Digest::hash(b"another space");
    let is_accepted = |writer: &Writer| {
        let mut changed = stored.clone();
        writer.replace(&mut changed, part, &bundle);
        let is_part = changed.contribution().is_ok();
        let mut changed = stored.clone();
        writer.replace(&mut changed, files, &stored.parts[&files]);
        assert_eq!(changed.whole().is_ok(), is_part);
        is_part
    };
    let with = |change: &dyn Fn(&mut Writer)| {
        let mut writer = Writer::new();
        change(&mut writer);
        writer
    };
    assert!(is_accepted(&writer));
    assert!(
        is_accepted(&with(&|it| it.epoch = 2)),
        "of an earlier holder"
    );
    assert!(!is_accepted(&with(&|it| it.epoch = 4)));
    assert!(!is_accepted(&with(&|it| it.workspace = "agent-2")));
    let space = SpaceId::from_digest(other_space);
    assert!(!is_accepted(&with(&|it| it.space = space)));

    // A snapshot that is no part, and one part in the place of the other.
    let mut changed = stored.clone();
    changed.parts.insert(part, stored.top.clone());
    assert!(changed.contribution().is_err());
    let mut changed = stored.clone();
    changed.parts.insert(files, bundle);
    assert!(changed.whole().is_err() && changed.rest().is_err());
    let mut changed = stored.clone();
    changed.parts.insert(part, stored.parts[&files].clone());
    assert!(changed.contribution().is_err());
}

#[test]
fn a_large_contribution_does_not_make_the_snapshot_large() {
    let writer = Writer::new();
    let tree = tree(3_000);
    let sealed = seal_snapshot(&writer.keys, &tree, |content| writer.sign(content)).unwrap();
    // The header with its signatures and grants, and what changes all the time.
    assert!(
        sealed.top.len() < CONTRIBUTION_TAIL_BYTES,
        "{}",
        sealed.top.len()
    );
    let missing = Blake3Digest::hash(b"missing");
    assert!(subtree((&tree.directories, &tree.manifests), [missing]).is_err());
    assert!(subtree(
        (&tree.directories, &BTreeMap::new()),
        [tree.roots.root_tree]
    )
    .is_err());
}

/// A writer can name parts that together have more than anybody may store, or a few directories
/// again and again below long names. Nobody reads more than the limit of that.
#[test]
fn a_reader_stops_at_the_limit_of_a_contribution() {
    let writer = Writer::new();
    let mut tables = Tables::default();
    // Each level names the one below it several times.
    let mut dir = tables.dir(vec![tables_file("x")]);
    for _ in 0..16 {
        let entries = (0..3).map(|n| dir_entry(&format!("{n}{}", "n".repeat(249)), dir));
        dir = tables.dir(entries.collect());
    }
    let read = ContributionListing::read((&tables.0.directories, &tables.0.manifests), &dir);
    let refused = read.unwrap_err();
    assert!(
        matches!(refused, SpaceError::PayloadTooLarge { .. }),
        "{refused}"
    );

    // Parts of a legal size, one more than fit.
    let large = InodeEntry {
        payload: InodePayload::Symlink {
            target: "t".repeat(4_000),
        },
        ..tables_file("link")
    };
    let mut objects = writer.store(&tree(0));
    let mut parts = Vec::new();
    let each = 1_000 * (192 + "artifacts/000-0000".len() + 4_000);
    for n in 0..=CONTRIBUTION_BYTES_MAX / each {
        let mut tables = Tables::default();
        let links = (0..1_000).map(|at| InodeEntry {
            name: format!("{n:03}-{at:04}"),
            ..large.clone()
        });
        let artifacts = tables.named_dir("artifacts", links.collect());
        let root = tables.dir(vec![artifacts]);
        let part = SnapshotBundle {
            header: writer.sign(files_content(root.into())).unwrap(),
            directories: tables.0.directories,
            manifests: tables.0.manifests,
        };
        parts.push((Blake3Digest::hash(&n.to_be_bytes()), part));
    }
    parts.sort_by_key(|(digest, _)| *digest);
    objects.top.header.parts = parts.iter().map(|(digest, _)| *digest).collect();
    let mut stored = StoredSnapshot::new(objects.top).unwrap();
    let mut is_full = false;
    for (digest, part) in parts {
        assert!(!is_full, "only the last one is too much");
        match stored.add(digest, part) {
            Ok(()) => {}
            Err(SpaceError::PayloadTooLarge { .. }) => is_full = true,
            Err(error) => panic!("{error}"),
        }
    }
    assert!(is_full);
}

/// What two parts have, or what lies in a file of another one, is lost for a repair. It is an error
/// for everybody else.
#[test]
fn a_repair_leaves_out_parts_that_do_not_fit_together() {
    let writer = Writer::new();
    for name in ["00000", "00000/x"] {
        let mut stored = writer.store(&tree(200));
        let mut listing = Tables::default();
        let (first, rest) = name.split_once('/').unwrap_or((name, ""));
        let file = tables_file(if rest.is_empty() { first } else { rest });
        let entry = if rest.is_empty() {
            file
        } else {
            listing.named_dir(first, vec![file])
        };
        let artifacts = listing.named_dir("artifacts", vec![entry]);
        let root = listing.dir(vec![artifacts]);
        let part = SnapshotBundle {
            header: writer.sign(files_content(root.into())).unwrap(),
            directories: listing.0.directories,
            manifests: listing.0.manifests,
        };
        let digest = Blake3Digest::hash(name.as_bytes());
        stored.top.header.parts.push(digest);
        stored.top.header.parts.sort_unstable();
        stored.parts.insert(digest, part);
        assert!(stored.whole().is_err(), "{name}");
        let (rest, lost) = stored.rest().unwrap();
        assert_eq!(lost, 1, "{name}");
        assert_ne!(paths(&rest).len(), 0, "{name}");
    }
}

fn tables_file(name: &str) -> InodeEntry {
    build_file_entry(name, 0o644, 0, b"small").unwrap().entry
}

fn dir_entry(name: &str, children_blake3: Blake3Digest) -> InodeEntry {
    InodeEntry {
        name: name.into(),
        mode: 0o755,
        size: 0,
        mtime_ns: 0,
        payload: InodePayload::Dir { children_blake3 },
    }
}

/// Readers accept exactly what writers may store.
#[test]
fn the_limit_of_a_contribution_is_the_same_for_readers() {
    let mut tables = Tables::default();
    let artifacts = tables.named_dir("artifacts", vec![tables_file("a")]);
    let root = tables.dir(vec![artifacts]);
    let listing = ContributionListing::read((&tables.0.directories, &tables.0.manifests), &root);
    let listing = listing.unwrap();
    let most = CONTRIBUTION_BYTES_MAX - listing.size();
    for (before, fits) in [(most - 1, true), (most, true), (most + 1, false)] {
        let size = size_with(before, &listing);
        assert_eq!(size.ok(), fits.then_some(before + listing.size()));
    }
    assert!(size_with(usize::MAX, &listing).is_err());
}
