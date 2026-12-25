//! How a contribution is divided into listings, so that who has read an earlier one only reads what
//! is new.
//!
//! The snapshot itself lists what changes all the time, and the newest files. Once these take
//! [`CONTRIBUTION_TAIL_BYTES`], they become a part, which the following snapshots name for as long
//! as they need every file in it as it is. Small parts are put together from time to time.

use super::{
    classify_repo_path,
    contribution::files_below,
    listing::{manifest_of, Node},
    ListingTree, RepoPath, SharedEntry, LINKED_ARTIFACTS, LINKED_HEAD, LINKED_REPO,
};
use crate::{
    error::{Result, SpaceError},
    limits::{
        CONTRIBUTION_BYTES_MAX, CONTRIBUTION_PARTS_MERGE, CONTRIBUTION_PART_LARGE_BYTES,
        CONTRIBUTION_PART_MIDDLE_BYTES, CONTRIBUTION_TAIL_BYTES, LISTING_PARTS_MAX,
        LISTING_PART_BYTES,
    },
    model::{Blake3Digest, ChunkRef, InodeEntry, InodePayload},
};
use std::collections::{BTreeMap, BTreeSet};

/// Encoded size of an entry without its path and content, at most.
const ENTRY_BYTES: usize = 192;
/// Encoded size of a chunk in a manifest, at most.
const CHUNK_BYTES: usize = 112;

/// Files of a contribution, or of a part of one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContributionListing {
    /// Files and symbolic links by their path in the linked tree. Its directories mean nothing.
    files: BTreeMap<String, SharedEntry>,
    /// Chunks of the files that have more than one.
    manifests: BTreeMap<Blake3Digest, Vec<ChunkRef>>,
}

/// A contribution that is divided into listings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DividedContribution {
    /// What the snapshot lists itself.
    pub listed: ContributionListing,
    /// Known parts that stay as they are.
    pub kept: BTreeSet<Blake3Digest>,
    /// Parts that have to be stored.
    pub new: Vec<ContributionListing>,
}

/// Directories of a snapshot and manifests of their files.
type Tables<'a> = (
    &'a BTreeMap<Blake3Digest, Vec<InodeEntry>>,
    &'a BTreeMap<Blake3Digest, Vec<ChunkRef>>,
);

impl ContributionListing {
    /// Read the files below `root`. Whatever they need has to be in the tables.
    pub fn read((directories, manifests): Tables<'_>, root: &Blake3Digest) -> Result<Self> {
        let mut listing = Self::default();
        for (path, entry) in files_below(directories, root)? {
            let entry = SharedEntry::from(entry);
            if let Some(digest) = manifest_of(&entry) {
                let manifest = manifests.get(&digest).ok_or_else(|| lacks(&digest))?;
                listing.manifests.insert(digest, manifest.clone());
            }
            listing.files.insert(path, entry);
        }
        Ok(listing)
    }

    /// Whether it has no files.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    /// Paths of its files.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    /// Size of its entries, as [`CONTRIBUTION_BYTES_MAX`] limits it. That of a contribution is the
    /// sum over its listings, however it is divided.
    #[must_use]
    pub fn size(&self) -> usize {
        let files = self.files.iter();
        let sizes = files.map(|(path, entry)| encoded_bytes(path, entry, &self.manifests));
        sizes.sum()
    }

    /// Whether the files of `other` can be added: no path is in both, and none is below a file.
    #[must_use]
    pub fn has_room_for(&self, other: &Self) -> bool {
        let is_in_file = |path: &str, of: &Self| {
            let mut ends = path.match_indices('/');
            ends.any(|(end, _)| of.files.contains_key(&path[..end]))
        };
        let is_free = |path: &str| !self.files.contains_key(path) && !is_in_file(path, self);
        other.paths().all(is_free) && !self.paths().any(|path| is_in_file(path, other))
    }

    /// Forget when its files were changed. No reader uses that, and Git renews the time of an
    /// object that it would write again.
    #[must_use]
    pub fn without_times(mut self) -> Self {
        for entry in self.files.values_mut() {
            if let SharedEntry::File { mtime_ns, .. } = entry {
                *mtime_ns = 0;
            }
        }
        self
    }

    /// The same without what is below the directory `dir`.
    #[must_use]
    pub fn without_dir(mut self, dir: &str) -> Self {
        let is_below = |path: &str| {
            let rest = path.strip_prefix(dir);
            rest.is_some_and(|rest| rest.starts_with('/'))
        };
        self.files.retain(|path, _| !is_below(path));
        let needed: BTreeSet<Blake3Digest> = self.files.values().filter_map(manifest_of).collect();
        self.manifests.retain(|digest, _| needed.contains(digest));
        self
    }

    /// Add the files of `other`. A path that both have is an error, because no writer divides a
    /// contribution like that.
    pub fn add(&mut self, other: Self) -> Result<()> {
        if let Some(path) = other.files.keys().find(|it| self.files.contains_key(*it)) {
            return Err(SpaceError::Validation {
                reason: format!("two parts of a contribution have '{path}'"),
            });
        }
        self.files.extend(other.files);
        self.manifests.extend(other.manifests);
        Ok(())
    }

    /// Digests of all chunks that the files need, each with the path of one of them.
    #[must_use]
    pub fn chunks(&self) -> BTreeMap<Blake3Digest, String> {
        let mut chunks = BTreeMap::new();
        for (path, entry) in &self.files {
            let SharedEntry::File { payload, .. } = entry else {
                continue;
            };
            match payload {
                InodePayload::SingleChunk { blake3 } => {
                    chunks.insert(*blake3, path.clone());
                }
                InodePayload::Chunked { manifest_blake3 } => {
                    let manifest = self.manifests.get(manifest_blake3).into_iter().flatten();
                    chunks.extend(manifest.map(|chunk| (chunk.blake3, path.clone())));
                }
                _ => {}
            }
        }
        chunks
    }

    /// Its directories. The digest of the root says which files there are, however they were
    /// divided.
    pub fn tree(&self) -> Result<ListingTree> {
        let mut root = Node::default();
        for (path, entry) in &self.files {
            root.put(path, entry)?;
        }
        let mut directories = BTreeMap::new();
        let root = root.store(&mut directories)?;
        assert!(directories.contains_key(&root));
        Ok(ListingTree {
            root,
            directories,
            manifests: self.manifests.clone(),
        })
    }

    /// Divide the contribution. `known` are the parts of the snapshot that the lease names. Garbage
    /// collection keeps those until this contribution has taken its place, and no others.
    ///
    /// One that is larger than [`CONTRIBUTION_BYTES_MAX`] is an error, because nobody reads it.
    pub fn divide(&self, known: &BTreeMap<Blake3Digest, Self>) -> Result<DividedContribution> {
        let size = self.size();
        if size > CONTRIBUTION_BYTES_MAX {
            return Err(SpaceError::PayloadTooLarge {
                kind: "list of a contribution",
                bytes: size,
                max: CONTRIBUTION_BYTES_MAX,
            });
        }
        let mut rest: Files<'_> = self.files.iter().map(|(p, e)| (p.as_str(), e)).collect();
        let mut parts = Vec::new();
        for (digest, part) in known {
            let is_needed = |(path, entry): (&String, &SharedEntry)| {
                !stays_listed(path) && rest.get(path.as_str()) == Some(&entry)
            };
            if part.is_empty() || !part.files.iter().all(is_needed) {
                continue;
            }
            let taken = part.files.keys();
            let taken = taken.filter_map(|path| rest.remove_entry(path.as_str()));
            parts.push(Part::of(Some(*digest), taken.collect(), &self.manifests));
        }
        let (listed, movable): (Files<'_>, Files<'_>) =
            rest.into_iter().partition(|(path, _)| stays_listed(path));
        let size: usize = sizes(&movable, &self.manifests).sum();
        let listed = if size < CONTRIBUTION_TAIL_BYTES {
            listed.into_iter().chain(movable).collect()
        } else {
            for area in Area::ALL {
                let of_area = movable.iter().filter(|(path, _)| Area::of(path) == area);
                let of_area = of_area.map(|(path, entry)| (*path, *entry)).collect();
                parts.extend(pack(of_area, &self.manifests));
            }
            listed
        };
        merge_small(&mut parts, &self.manifests);
        // There are few small ones, and the size of all limits the number of the others.
        assert!(parts.len() <= LISTING_PARTS_MAX);
        let (kept, new): (Vec<_>, Vec<_>) = parts.into_iter().partition(|it| it.digest.is_some());
        let divided = DividedContribution {
            listed: self.only(&listed),
            kept: kept.into_iter().filter_map(|part| part.digest).collect(),
            new: new.iter().map(|part| self.only(&part.files)).collect(),
        };
        assert!(divided.new.iter().all(|part| !part.is_empty()));
        Ok(divided)
    }

    /// The listing of these files of it.
    fn only(&self, files: &Files<'_>) -> Self {
        let manifests = files.values().filter_map(|entry| manifest_of(entry));
        let manifests = manifests.filter_map(|digest| {
            let manifest = self.manifests.get(&digest)?;
            Some((digest, manifest.clone()))
        });
        Self {
            manifests: manifests.collect(),
            files: files
                .iter()
                .map(|(path, entry)| ((*path).to_owned(), (*entry).clone()))
                .collect(),
        }
    }
}

fn lacks(digest: &Blake3Digest) -> SpaceError {
    SpaceError::Validation {
        reason: format!("snapshot missing manifest {digest}"),
    }
}

/// Files by their path.
type Files<'a> = BTreeMap<&'a str, &'a SharedEntry>;
type Manifests = BTreeMap<Blake3Digest, Vec<ChunkRef>>;

/// What the parts of a contribution are apart for. Objects never change, but artifacts may.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Area {
    Repo,
    Artifacts,
}

impl Area {
    const ALL: [Self; 2] = [Self::Repo, Self::Artifacts];

    fn of(path: &str) -> Self {
        if path.split('/').next() == Some(LINKED_ARTIFACTS) {
            Self::Artifacts
        } else {
            Self::Repo
        }
    }
}

/// Whether the file at `path` is never in a part, because it changes with nearly each commit: the
/// current commit, the branches and the heads of `jj`.
fn stays_listed(path: &str) -> bool {
    let in_repo = path
        .strip_prefix(LINKED_REPO)
        .and_then(|rest| rest.strip_prefix('/'));
    match in_repo.map(classify_repo_path) {
        Some(RepoPath::GitObject(_) | RepoPath::GitPack { .. } | RepoPath::JjObject) => false,
        Some(_) => true,
        None => path == LINKED_HEAD,
    }
}

/// Encoded size of an entry in a listing, which may be somewhat less.
fn encoded_bytes(path: &str, entry: &SharedEntry, manifests: &Manifests) -> usize {
    let content = match entry {
        SharedEntry::Dir { .. } => 0,
        SharedEntry::File { payload, .. } => match payload {
            InodePayload::Inline { data_b64 } => data_b64.len(),
            InodePayload::Symlink { target } => target.len(),
            InodePayload::Chunked { manifest_blake3 } => {
                let chunks = manifests.get(manifest_blake3).map_or(0, Vec::len);
                chunks * CHUNK_BYTES
            }
            InodePayload::SingleChunk { .. } | InodePayload::Dir { .. } => 0,
        },
    };
    ENTRY_BYTES + path.len() + content
}

fn sizes<'a>(files: &'a Files<'_>, manifests: &'a Manifests) -> impl Iterator<Item = usize> + 'a {
    let files = files.iter();
    files.map(|(path, entry)| encoded_bytes(path, entry, manifests))
}

struct Part<'a> {
    /// `None` if it has to be stored.
    digest: Option<Blake3Digest>,
    files: Files<'a>,
    size: usize,
}

impl<'a> Part<'a> {
    fn of(digest: Option<Blake3Digest>, files: Files<'a>, manifests: &Manifests) -> Self {
        let size = sizes(&files, manifests).sum();
        Self {
            digest,
            files,
            size,
        }
    }

    fn area(&self) -> Area {
        let first = self.files.keys().next();
        first.map_or(Area::Repo, |path| Area::of(path))
    }
}

/// Divide `files` into new parts of [`LISTING_PART_BYTES`] each at most. A file whose manifest is
/// larger has a part of its own.
fn pack<'a>(files: Files<'a>, manifests: &Manifests) -> Vec<Part<'a>> {
    let mut parts: Vec<Part<'a>> = Vec::new();
    for (path, entry) in files {
        let more = encoded_bytes(path, entry, manifests);
        let has_room = |part: &&mut Part<'a>| part.size + more <= LISTING_PART_BYTES;
        if let Some(part) = parts.last_mut().filter(has_room) {
            part.files.insert(path, entry);
            part.size += more;
        } else {
            parts.push(Part {
                digest: None,
                files: BTreeMap::from([(path, entry)]),
                size: more,
            });
        }
    }
    parts
}

/// Put parts of one size together, the small ones first, where there are more than
/// [`CONTRIBUTION_PARTS_MERGE`].
fn merge_small(parts: &mut Vec<Part<'_>>, manifests: &Manifests) {
    let classes = [
        0..CONTRIBUTION_PART_MIDDLE_BYTES,
        CONTRIBUTION_PART_MIDDLE_BYTES..CONTRIBUTION_PART_LARGE_BYTES,
    ];
    for class in classes {
        for area in Area::ALL {
            let is_meant = |part: &Part<'_>| class.contains(&part.size) && part.area() == area;
            if parts.iter().filter(|part| is_meant(part)).count() <= CONTRIBUTION_PARTS_MERGE {
                continue;
            }
            let (meant, mut others): (Vec<_>, Vec<_>) =
                std::mem::take(parts).into_iter().partition(is_meant);
            let files = meant.iter().flat_map(|part| &part.files);
            let merged = pack(
                files.map(|(path, entry)| (*path, *entry)).collect(),
                manifests,
            );
            // Each file is smaller than half a full part, and so was each part before.
            assert!(merged.len() < meant.len());
            others.extend(merged);
            *parts = others;
        }
    }
}

#[cfg(test)]
mod tests;
