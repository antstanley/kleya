//! The files of a shared slice, as a snapshot lists them.
//!
//! The tree of such a snapshot has the paths of the mount. Of `repo/` it lists files only: their
//! directories mean nothing. Directories in `artifacts/` and `shared/` have entries of their own,
//! because users create and remove them.

use super::{classify_repo_path, PackPart, RepoPath, SharedEntry};
use crate::{
    artifacts::{is_removed, is_transient, RESERVED_ARTIFACTS_DIR},
    crypto::hybrid::canonical_cbor,
    error::{Result, SpaceError},
    limits::{LISTED_FILES_MAX, LISTING_PART_BYTES, SHARED_DEPTH_MAX},
    merkle::{hash_directory, SnapshotBundle},
    model::{Blake3Digest, ChunkRef, InodeEntry, InodePayload, SharedSlice},
};
use std::collections::{BTreeMap, BTreeSet};

/// Mode of a directory that has no entry of its own.
const PLAIN_DIR_MODE: u32 = 0o755;
/// Directory in `shared/` whose files are records of their own.
const CLAIMS_DIR: &str = "claims";

/// Everything that one snapshot of a shared slice lists.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Listing {
    /// Files by their path below `repo/`.
    pub repo: BTreeMap<String, SharedEntry>,
    /// Entries by their path below the area of the slice: `artifacts/` or `shared/`.
    pub area: BTreeMap<String, SharedEntry>,
    /// Chunks of the files that have more than one. There may be some that no file needs.
    pub manifests: BTreeMap<Blake3Digest, Vec<ChunkRef>>,
}

/// The directories of a snapshot that lists something.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListingTree {
    /// Digest of the root directory.
    pub root: Blake3Digest,
    /// Every directory by its digest.
    pub directories: BTreeMap<Blake3Digest, Vec<InodeEntry>>,
    /// Every manifest that a file needs.
    pub manifests: BTreeMap<Blake3Digest, Vec<ChunkRef>>,
}

impl SharedSlice {
    /// Directory of the mount that the slice holds as users left it.
    #[must_use]
    pub const fn area(self) -> &'static str {
        match self {
            Self::UnionCas => "artifacts",
            Self::Coord => "shared",
        }
    }

    /// Whether the slice never holds what is at `path`, relative to its area: the directories that
    /// belong to `kleya-spaced`, artifacts that are not complete yet, and files that were removed
    /// while a client had them open. It gives them another name until they are closed.
    #[must_use]
    pub fn leaves_out(self, path: &str) -> bool {
        let first = path.split('/').next();
        match self {
            Self::UnionCas => {
                first == Some(RESERVED_ARTIFACTS_DIR) || path.split('/').any(is_transient)
            }
            Self::Coord => first == Some(CLAIMS_DIR) || path.split('/').any(is_removed),
        }
    }

    /// Whether the slice holds the file at `path` below `repo/`.
    #[must_use]
    pub fn holds_repo_path(self, path: &str) -> bool {
        let slice = match classify_repo_path(path) {
            RepoPath::GitObject(_) | RepoPath::GitPack { .. } | RepoPath::JjObject => {
                Self::UnionCas
            }
            RepoPath::GitRef(_)
            | RepoPath::PackedRefs
            | RepoPath::GitConfig
            | RepoPath::JjTableHead(_) => Self::Coord,
            RepoPath::JjOperationHead(_)
            | RepoPath::Worktree { .. }
            | RepoPath::Pointer
            | RepoPath::HostLocal => return false,
        };
        slice == self
    }
}

impl Listing {
    /// Read what `bundle`, a snapshot of `slice`, lists itself. Whatever does not belong into the
    /// slice is left out.
    pub fn read(slice: SharedSlice, bundle: &SnapshotBundle) -> Result<Self> {
        let mut listing = Self::default();
        let area = slice.area();
        for (path, entry) in all_entries(bundle)? {
            let is_dir = matches!(entry.payload, InodePayload::Dir { .. });
            if let Some(path) = path.strip_prefix("repo/") {
                let is_link = matches!(entry.payload, InodePayload::Symlink { .. });
                if !is_dir && !is_link && slice.holds_repo_path(path) {
                    listing.repo.insert(path.to_owned(), entry.into());
                }
            } else if let Some((first, path)) = path.split_once('/') {
                // No host would find it among its own files, which looks like a deletion.
                if first == area && !slice.leaves_out(path) {
                    listing.area.insert(path.to_owned(), entry.into());
                }
            }
        }
        listing.manifests.clone_from(&bundle.manifests);
        Ok(listing)
    }

    /// Digests of the chunks of `entry`.
    pub fn chunks_of(&self, entry: &SharedEntry) -> Result<Vec<Blake3Digest>> {
        let SharedEntry::File { payload, .. } = entry else {
            return Ok(Vec::new());
        };
        Ok(match payload {
            InodePayload::SingleChunk { blake3 } => vec![*blake3],
            InodePayload::Chunked { manifest_blake3 } => {
                let manifest = self.manifest(manifest_blake3)?;
                manifest.iter().map(|chunk| chunk.blake3).collect()
            }
            _ => Vec::new(),
        })
    }

    fn manifest(&self, digest: &Blake3Digest) -> Result<&Vec<ChunkRef>> {
        let found = self.manifests.get(digest);
        found.ok_or_else(|| SpaceError::Validation {
            reason: format!("a listing lacks the manifest {digest}"),
        })
    }

    /// Digests of all chunks that the listed files need.
    pub fn chunks(&self) -> Result<BTreeSet<Blake3Digest>> {
        let mut chunks = BTreeSet::new();
        for entry in self.repo.values().chain(self.area.values()) {
            chunks.extend(self.chunks_of(entry)?);
        }
        Ok(chunks)
    }

    /// Encoded size of the entries below `repo/`.
    pub fn repo_bytes(&self) -> Result<usize> {
        let sizes = self.repo.iter().map(|(path, entry)| {
            let manifest = manifest_of(entry).map_or(Ok(0), |digest| {
                self.manifest(&digest)
                    .and_then(|chunks| Ok(canonical_cbor(chunks)?.len()))
            });
            Ok(entry_bytes(path, entry)? + manifest?)
        });
        sizes.sum()
    }

    /// Take the files below `repo/` out, as listings of `LISTING_PART_BYTES` each at most, if all
    /// of them together have reached that size.
    ///
    /// The files of one pack are never divided: whoever reads one part alone would find half a
    /// pack in it. A pack whose files are larger together has a part of its own.
    pub fn take_parts(&mut self) -> Result<Vec<Self>> {
        if self.repo_bytes()? < LISTING_PART_BYTES {
            return Ok(Vec::new());
        }
        let count = self.repo.len();
        let (mut parts, mut size) = (vec![Self::default()], 0_usize);
        for unit in self.take_units()? {
            let more = unit.repo_bytes()?;
            if size > 0 && size + more > LISTING_PART_BYTES {
                parts.push(Self::default());
                size = 0;
            }
            size += more;
            if let Some(part) = parts.last_mut() {
                part.repo.extend(unit.repo);
                part.manifests.extend(unit.manifests);
            }
        }
        assert!(self.repo.is_empty() && !parts.is_empty());
        assert_eq!(
            parts.iter().map(|part| part.repo.len()).sum::<usize>(),
            count
        );
        Ok(parts)
    }

    /// Take the files below `repo/` out in their order, those of one pack together and every other
    /// one alone, each time with their manifests.
    fn take_units(&mut self) -> Result<Vec<Self>> {
        let mut units: Vec<Self> = Vec::new();
        let mut last_pack = None;
        // The paths of the files of a pack differ in their ends only, so they are neighbours.
        for (path, entry) in std::mem::take(&mut self.repo) {
            let pack = pack_of(&path);
            if pack.is_none() || pack != last_pack {
                units.push(Self::default());
            }
            last_pack = pack;
            let manifest = match manifest_of(&entry) {
                Some(digest) => Some((digest, self.manifest(&digest)?.clone())),
                None => None,
            };
            if let Some(unit) = units.last_mut() {
                unit.manifests.extend(manifest);
                unit.repo.insert(path, entry);
            }
        }
        Ok(units)
    }

    /// The directories of a snapshot of `slice` with this listing.
    pub fn tree(&self, slice: SharedSlice) -> Result<ListingTree> {
        let mut root = Node::default();
        let repo = self.repo.iter();
        let repo = repo.map(|(path, entry)| (format!("repo/{path}"), entry));
        let area = self.area.iter();
        let area = area.map(|(path, entry)| (format!("{}/{path}", slice.area()), entry));
        let mut manifests = BTreeMap::new();
        for (path, entry) in repo.chain(area) {
            if let Some(digest) = manifest_of(entry) {
                manifests.insert(digest, self.manifest(&digest)?.clone());
            }
            root.put(&path, entry)?;
        }
        let mut directories = BTreeMap::new();
        let root = root.store(&mut directories)?;
        assert!(directories.contains_key(&root));
        Ok(ListingTree {
            root,
            directories,
            manifests,
        })
    }

    /// Remove the manifests that no listed file needs.
    pub fn retain_needed_manifests(&mut self) {
        let entries = self.repo.values().chain(self.area.values());
        let needed: BTreeSet<Blake3Digest> = entries.filter_map(manifest_of).collect();
        self.manifests.retain(|digest, _| needed.contains(digest));
    }

    /// Remove the files of packs that lack their pack or index, which Git cannot use. Returns
    /// them with their manifests, because another listing of the same snapshot may have the rest.
    #[must_use]
    pub fn take_half_packs(&mut self) -> Self {
        let whole = self.whole_packs();
        let is_half = |path: &str| pack_of(path).is_some_and(|id| !whole.contains(&id));
        let (half, rest) = std::mem::take(&mut self.repo)
            .into_iter()
            .partition(|(path, _)| is_half(path));
        self.repo = rest;
        let mut halves = Self {
            repo: half,
            area: BTreeMap::new(),
            manifests: BTreeMap::new(),
        };
        let needed = halves.repo.values().filter_map(manifest_of);
        halves.manifests = needed
            .filter_map(|digest| Some((digest, self.manifests.get(&digest)?.clone())))
            .collect();
        halves
    }

    /// The packs that are whole only if the files of all `halves` are taken together. These are
    /// from [`Listing::take_half_packs`] of the listings of one snapshot.
    #[must_use]
    pub fn join_half_packs<'a>(halves: impl IntoIterator<Item = &'a Self>) -> Self {
        let mut joined = Self::default();
        for half in halves {
            let repo = half.repo.iter();
            joined
                .repo
                .extend(repo.map(|(path, it)| (path.clone(), it.clone())));
            let manifests = half.manifests.iter();
            joined
                .manifests
                .extend(manifests.map(|(digest, chunks)| (*digest, chunks.clone())));
        }
        drop(joined.take_half_packs());
        joined.retain_needed_manifests();
        joined
    }

    /// Names of the packs that have both their pack and their index here.
    fn whole_packs(&self) -> BTreeSet<String> {
        let mut parts: BTreeMap<String, BTreeSet<PackPart>> = BTreeMap::new();
        for path in self.repo.keys() {
            if let RepoPath::GitPack { id, part } = classify_repo_path(path) {
                parts.entry(id).or_default().insert(part);
            }
        }
        parts.retain(|_, it| it.contains(&PackPart::Pack) && it.contains(&PackPart::Index));
        parts.into_keys().collect()
    }
}

/// Name of the pack that the file at `path` below `repo/` is of.
fn pack_of(path: &str) -> Option<String> {
    match classify_repo_path(path) {
        RepoPath::GitPack { id, .. } => Some(id),
        _ => None,
    }
}

pub(super) const fn manifest_of(entry: &SharedEntry) -> Option<Blake3Digest> {
    match entry {
        SharedEntry::File {
            payload: InodePayload::Chunked { manifest_blake3 },
            ..
        } => Some(*manifest_blake3),
        _ => None,
    }
}

fn entry_of(name: &str, entry: &SharedEntry, dir: Blake3Digest) -> InodeEntry {
    match entry {
        SharedEntry::Dir { mode } => InodeEntry {
            name: name.to_owned(),
            mode: *mode,
            size: 0,
            mtime_ns: 0,
            payload: InodePayload::Dir {
                children_blake3: dir,
            },
        },
        SharedEntry::File {
            payload,
            mode,
            size,
            mtime_ns,
        } => InodeEntry {
            name: name.to_owned(),
            mode: *mode,
            size: *size,
            mtime_ns: *mtime_ns,
            payload: payload.clone(),
        },
    }
}

fn entry_bytes(path: &str, entry: &SharedEntry) -> Result<usize> {
    let name = path.rsplit_once('/').map_or(path, |(_, name)| name);
    let entry = entry_of(name, entry, Blake3Digest::hash(b""));
    Ok(canonical_cbor(&entry)?.len())
}

/// Every entry below the root of `bundle` with its path.
fn all_entries(bundle: &SnapshotBundle) -> Result<Vec<(String, &InodeEntry)>> {
    let too_large = || SpaceError::Validation {
        reason: format!(
            "a shared slice has more than {LISTED_FILES_MAX} entries in a listing, or \
             {SHARED_DEPTH_MAX} levels"
        ),
    };
    let mut entries = Vec::new();
    let mut open = vec![(bundle.header.root_tree, String::new(), 1)];
    while let Some((digest, prefix, depth)) = open.pop() {
        let found = bundle.directories.get(&digest);
        let found = found.ok_or_else(|| SpaceError::Validation {
            reason: format!("snapshot missing directory {digest}"),
        })?;
        // One directory can be at many places, so a small snapshot can list any number of files.
        if entries.len().saturating_add(found.len()) > LISTED_FILES_MAX || depth > SHARED_DEPTH_MAX
        {
            return Err(too_large());
        }
        for entry in found {
            let path = format!("{prefix}{}", entry.name);
            if let InodePayload::Dir { children_blake3 } = &entry.payload {
                open.push((*children_blake3, format!("{path}/"), depth + 1));
            }
            entries.push((path, entry));
        }
    }
    assert!(entries.len() <= LISTED_FILES_MAX);
    Ok(entries)
}

/// A directory that is being put together.
#[derive(Default)]
pub(super) struct Node<'a> {
    /// `None` for a directory that has no entry of its own.
    entry: Option<&'a SharedEntry>,
    children: BTreeMap<String, Node<'a>>,
}

impl<'a> Node<'a> {
    pub(super) fn put(&mut self, path: &str, entry: &'a SharedEntry) -> Result<()> {
        let in_file = || SpaceError::Validation {
            reason: format!("a listing has '{path}' in a file"),
        };
        let mut node = self;
        for name in path.split('/') {
            if matches!(node.entry, Some(SharedEntry::File { .. })) {
                return Err(in_file());
            }
            node = node.children.entry(name.to_owned()).or_default();
        }
        if node.entry.is_some()
            || (matches!(entry, SharedEntry::File { .. }) && !node.children.is_empty())
        {
            return Err(in_file());
        }
        node.entry = Some(entry);
        Ok(())
    }

    /// Add this directory after those in it, and return its digest.
    pub(super) fn store(
        self,
        directories: &mut BTreeMap<Blake3Digest, Vec<InodeEntry>>,
    ) -> Result<Blake3Digest> {
        const PLAIN: SharedEntry = SharedEntry::Dir {
            mode: PLAIN_DIR_MODE,
        };
        let mut entries = Vec::with_capacity(self.children.len());
        for (name, child) in self.children {
            let entry = child.entry.unwrap_or(&PLAIN);
            let dir = match entry {
                SharedEntry::Dir { .. } => child.store(directories)?,
                SharedEntry::File { .. } => Blake3Digest::hash(b""),
            };
            entries.push(entry_of(&name, entry, dir));
        }
        let digest = hash_directory(&entries)?;
        directories.insert(digest, entries);
        Ok(digest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        crypto::{sign_snapshot_header, HybridSigningKeyPair},
        merkle::build_file_entry,
        model::IrohEndpointId,
    };

    fn file(content: &[u8]) -> (SharedEntry, Option<(Blake3Digest, Vec<ChunkRef>)>) {
        let built = build_file_entry("f", 0o644, 5, content).unwrap();
        ((&built.entry).into(), built.manifest)
    }

    fn bundle(slice: SharedSlice, tree: ListingTree) -> SnapshotBundle {
        let key = HybridSigningKeyPair::generate().unwrap();
        let by = IrohEndpointId::from_bytes([1; 32]);
        let (id, root) = (key.space_id(), tree.root);
        let header =
            sign_snapshot_header(&key, id, slice.kind(), None, 0, 1, None, root, 1, by, None);
        SnapshotBundle {
            header: header.unwrap(),
            directories: tree.directories,
            manifests: tree.manifests,
        }
    }

    fn object(n: usize) -> String {
        let name = Blake3Digest::hash(&n.to_be_bytes()).to_hex();
        format!(".git/objects/{}/{}", &name[..2], &name[2..40])
    }

    fn sample() -> Listing {
        let mut listing = Listing::default();
        let (large, manifest) = file(&vec![7; 300_000]);
        listing.manifests.extend(manifest);
        listing.repo.insert(object(1), file(b"one").0);
        listing.repo.insert(object(2), large.clone());
        listing
            .area
            .insert("dir".into(), SharedEntry::Dir { mode: 0o700 });
        listing
            .area
            .insert("empty".into(), SharedEntry::Dir { mode: 0o755 });
        listing.area.insert("dir/file".into(), large);
        listing
    }

    #[test]
    fn a_listing_survives_its_snapshot() {
        let slice = SharedSlice::UnionCas;
        let listing = sample();
        let stored = bundle(slice, listing.tree(slice).unwrap());
        stored.validate_merkle().unwrap();
        assert_eq!(Listing::read(slice, &stored).unwrap(), listing);
        assert_eq!(listing.chunks().unwrap(), stored.chunk_digests());
        // Nothing of it belongs into the other slice.
        let other = Listing::read(SharedSlice::Coord, &stored).unwrap();
        assert!(other.repo.is_empty() && other.area.is_empty());

        let empty = Listing::default();
        let stored = bundle(slice, empty.tree(slice).unwrap());
        stored.validate_merkle().unwrap();
        assert_eq!(Listing::read(slice, &stored).unwrap(), empty);
    }

    #[test]
    fn what_no_host_shares_is_not_read_from_a_listing() {
        let removed = ".nfs000000000000001200000003";
        let cases = [
            (SharedSlice::UnionCas, ".ws", true),
            (SharedSlice::UnionCas, ".ws/agent-1/log", true),
            (SharedSlice::UnionCas, ".kleya-publish-1", true),
            (SharedSlice::UnionCas, "ci/.kleya-publish-1", true),
            (SharedSlice::UnionCas, "ci/.ws", false),
            (SharedSlice::UnionCas, "claims/a", false),
            (SharedSlice::Coord, "claims", true),
            (SharedSlice::Coord, "claims/deploy", true),
            (SharedSlice::Coord, "a/claims", false),
            (SharedSlice::Coord, "claims2", false),
            (SharedSlice::Coord, ".ws/a", false),
            (SharedSlice::Coord, ".kleya-publish-1", false),
        ];
        let removed = [SharedSlice::UnionCas, SharedSlice::Coord]
            .into_iter()
            .flat_map(|slice| [removed.to_owned(), format!("a/{removed}")].map(|it| (slice, it)))
            .map(|(slice, path)| (slice, path, true));
        let cases = cases.map(|(slice, path, is_out)| (slice, path.to_owned(), is_out));
        for (slice, path, is_out) in cases.into_iter().chain(removed) {
            assert_eq!(slice.leaves_out(&path), is_out, "{path}");
            let mut listing = Listing::default();
            listing.area.insert(path.clone(), file(b"x").0);
            let stored = bundle(slice, listing.tree(slice).unwrap());
            let read = Listing::read(slice, &stored).unwrap();
            assert_eq!(!read.area.contains_key(&path), is_out, "{path}");
        }
    }

    #[test]
    fn a_listing_without_a_manifest_or_with_a_file_in_a_file_is_refused() {
        let slice = SharedSlice::UnionCas;
        let mut listing = sample();
        listing.manifests.clear();
        assert!(listing.tree(slice).is_err());
        assert!(listing.chunks().is_err());
        assert!(listing.repo_bytes().is_err());
        let mut listing = sample();
        let small = file(b"x").0;
        listing.area.insert("dir/file/x".into(), small);
        assert!(listing.tree(slice).is_err());
    }

    #[test]
    fn a_large_listing_becomes_parts_of_a_bounded_size() {
        let mut listing = sample();
        let before = listing.clone();
        assert_eq!(listing.take_parts().unwrap(), []);
        assert_eq!(listing, before);

        let entry = file(&[9; 500]).0;
        let one = entry_bytes(&object(3), &entry).unwrap();
        let count = 2 * LISTING_PART_BYTES / one + 1;
        listing
            .repo
            .extend((3..count).map(|n| (object(n), entry.clone())));
        let mut all = listing.repo.clone();
        let parts = listing.take_parts().unwrap();
        assert!((2..=3).contains(&parts.len()), "{}", parts.len());
        assert!(listing.repo.is_empty());
        assert_eq!(listing.area, before.area);
        for part in &parts {
            assert!(part.repo_bytes().unwrap() <= LISTING_PART_BYTES);
            assert!(part.area.is_empty());
            for (path, entry) in &part.repo {
                assert_eq!(all.remove(path).as_ref(), Some(entry));
            }
        }
        assert!(all.is_empty());
    }

    #[test]
    fn parts_begin_at_the_limit_and_are_full_at_it() {
        let filled = |bytes: usize| {
            let link = |len: usize| SharedEntry::File {
                payload: InodePayload::Symlink {
                    target: "x".repeat(len),
                },
                mode: 0o777,
                size: 1,
                mtime_ns: 1,
            };
            let mut listing = Listing::default();
            listing.repo.insert(object(1), link(1));
            listing.repo.insert(object(2), link(LISTING_PART_BYTES / 2));
            let rest = bytes - listing.repo_bytes().unwrap();
            let filler = LISTING_PART_BYTES / 2;
            listing.repo.insert(object(2), link(filler + rest));
            assert_eq!(listing.repo_bytes().unwrap(), bytes);
            listing
        };
        for (bytes, parts) in [
            (LISTING_PART_BYTES - 1, 0),
            (LISTING_PART_BYTES, 1),
            (LISTING_PART_BYTES + 1, 2),
        ] {
            let taken = filled(bytes).take_parts().unwrap();
            assert_eq!(taken.len(), parts, "{bytes}");
        }

        // An entry that is larger than a part has one of its own, and none is empty.
        let mut listing = filled(2 * LISTING_PART_BYTES);
        listing.repo.remove(&object(1));
        assert!(listing.repo_bytes().unwrap() > LISTING_PART_BYTES);
        assert_eq!(listing.take_parts().unwrap().len(), 1);
    }

    #[test]
    fn a_snapshot_lists_no_deeper_than_its_limit() {
        let slice = SharedSlice::UnionCas;
        // The root and `artifacts/` are levels as well.
        for (names, is_read) in [
            (SHARED_DEPTH_MAX - 3, true),
            (SHARED_DEPTH_MAX - 2, true),
            (SHARED_DEPTH_MAX - 1, false),
        ] {
            let path = vec!["d"; names].join("/");
            let mut listing = Listing::default();
            listing.area.insert(path, SharedEntry::Dir { mode: 0o755 });
            let stored = bundle(slice, listing.tree(slice).unwrap());
            assert_eq!(Listing::read(slice, &stored).is_ok(), is_read, "{names}");
        }
    }

    #[test]
    fn a_small_snapshot_cannot_list_more_files_than_the_limit() {
        let entries = |count: usize, entry: &SharedEntry, dir: Blake3Digest| -> Vec<InodeEntry> {
            let kind = if entry.is_dir() { "d" } else { "f" };
            let names = (0..count).map(|n| format!("{kind}{n:04}"));
            names.map(|name| entry_of(&name, entry, dir)).collect()
        };
        let small = file(b"x").0;
        let below = entries(999, &small, Blake3Digest::hash(b""));
        let dir = hash_directory(&below).unwrap();
        for (dirs, files) in [(999, 999), (1_000, 0), (1_000, 1)] {
            let mut root = entries(dirs, &SharedEntry::Dir { mode: 0o755 }, dir);
            root.extend(entries(files, &small, dir));
            let digest = hash_directory(&root).unwrap();
            let tree = ListingTree {
                root: digest,
                directories: [(digest, root), (dir, below.clone())].into(),
                manifests: BTreeMap::new(),
            };
            let total = dirs * (1 + below.len()) + files;
            let stored = bundle(SharedSlice::Coord, tree);
            let listed = all_entries(&stored).map(|entries| entries.len());
            assert_eq!(listed.ok(), (total <= LISTED_FILES_MAX).then_some(total));
            assert!(total.abs_diff(LISTED_FILES_MAX) <= 1);
        }
    }

    /// Path of the file of a pack whose name is made of the digit `id`.
    fn pack(id: char, end: &str) -> String {
        let id = id.to_string().repeat(40);
        format!(".git/objects/pack/pack-{id}.{end}")
    }

    fn link(len: usize) -> SharedEntry {
        SharedEntry::File {
            payload: InodePayload::Symlink {
                target: "x".repeat(len),
            },
            mode: 0o777,
            size: 1,
            mtime_ns: 1,
        }
    }

    /// This is what once hid the history of a Space: the index was the last file of one part, and
    /// the pack the first of the next, so whoever read them found neither.
    #[test]
    fn no_pack_is_divided_between_two_parts() {
        const FILE_BYTES: usize = 100_000;
        let files = ["idx", "pack"].map(|end| (pack('a', end), link(FILE_BYTES)));
        let whole = Listing {
            repo: files.into(),
            ..Listing::default()
        };
        let whole = whole.repo_bytes().unwrap();
        // Room that is left for the pack: not even for the index, for that, and for all.
        for (room, together) in [
            (FILE_BYTES / 2, 1),
            (3 * FILE_BYTES / 2, 1),
            (whole - 1, 1),
            (whole, 0),
            (whole + 1, 0),
        ] {
            let mut listing = Listing::default();
            // The length of a long name takes more bytes itself.
            let large = LISTING_PART_BYTES / 2;
            listing.repo.insert(object(1), link(large));
            let rest = LISTING_PART_BYTES - room - listing.repo_bytes().unwrap();
            listing.repo.insert(object(1), link(large + rest));
            assert_eq!(listing.repo_bytes().unwrap(), LISTING_PART_BYTES - room);
            for end in ["idx", "pack"] {
                listing.repo.insert(pack('a', end), link(FILE_BYTES));
            }
            // Something else makes it a listing that has to be divided.
            listing.repo.insert(pack('b', "idx"), link(FILE_BYTES));
            listing.repo.insert(pack('b', "pack"), link(FILE_BYTES));
            let before = listing.repo.clone();
            let parts = listing.take_parts().unwrap();
            assert_eq!(parts.len(), 2, "{room}");
            for end in ["idx", "pack"] {
                assert!(parts[together].repo.contains_key(&pack('a', end)), "{room}");
            }
            for part in &parts {
                assert!(part.repo_bytes().unwrap() <= LISTING_PART_BYTES);
                assert_eq!(part.clone().take_half_packs(), Listing::default());
            }
            let all = parts.into_iter().flat_map(|part| part.repo);
            assert_eq!(all.collect::<BTreeMap<_, _>>(), before);
        }

        // Together they are larger than a part, and still are in one.
        let mut listing = Listing::default();
        for end in ["idx", "pack"] {
            listing
                .repo
                .insert(pack('a', end), link(LISTING_PART_BYTES / 2));
        }
        listing.repo.insert(object(1), link(1));
        let parts = listing.take_parts().unwrap();
        let counts = parts.iter().map(|part| part.repo.len());
        assert_eq!(counts.collect::<Vec<_>>(), [1, 2]);
    }

    #[test]
    fn only_whole_packs_are_kept() {
        let mut listing = Listing::default();
        for (id, end) in [
            ('a', "pack"),
            ('a', "idx"),
            ('a', "rev"),
            ('b', "pack"),
            ('b', "rev"),
            ('c', "idx"),
        ] {
            listing.repo.insert(pack(id, end), file(b"x").0);
        }
        listing.repo.insert(object(1), file(b"x").0);
        let halves = listing.take_half_packs();
        let left: Vec<_> = listing.repo.into_keys().collect();
        let mut expected = vec![
            pack('a', "pack"),
            pack('a', "idx"),
            pack('a', "rev"),
            object(1),
        ];
        expected.sort();
        assert_eq!(left, expected);
        let halves: Vec<_> = halves.repo.into_keys().collect();
        assert_eq!(
            halves,
            [pack('b', "pack"), pack('b', "rev"), pack('c', "idx")]
        );
    }

    #[test]
    fn halves_of_a_pack_in_two_listings_make_a_whole_one() {
        let (large, manifest) = file(&vec![7; 300_000]);
        let half = |files: &[(char, &str)]| {
            let mut listing = Listing::default();
            for (id, end) in files {
                listing.repo.insert(pack(*id, end), large.clone());
            }
            listing.manifests.extend(manifest.clone());
            listing.repo.insert(object(1), file(b"one").0);
            let halves = listing.take_half_packs();
            assert_eq!(listing.repo.len(), 1);
            assert_eq!(halves.repo.len(), files.len());
            assert_eq!(halves.manifests.len(), 1);
            halves
        };
        let first = half(&[('a', "idx"), ('b', "idx"), ('b', "rev")]);
        let second = half(&[('a', "pack"), ('c', "pack")]);
        let joined = Listing::join_half_packs([&first, &second]);
        let paths: Vec<_> = joined.repo.keys().cloned().collect();
        assert_eq!(paths, [pack('a', "idx"), pack('a', "pack")]);
        assert!(!joined.chunks().unwrap().is_empty());
        for alone in [&[&first][..], &[&second], &[]] {
            let joined = Listing::join_half_packs(alone.iter().copied());
            assert_eq!(joined, Listing::default());
        }
    }
}
