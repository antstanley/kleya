//! The objects in which the snapshot of a workspace is stored.
//!
//! | Object | Lists |
//! |---|---|
//! | The snapshot, which the lease names | The newest files of the contribution |
//! | `files_part` | The files of the workspace and the state of its Git worktree |
//! | `parts` | The other files of the contribution |
//!
//! The snapshot signs the digests of all others, and of what they hold together. So what was put
//! together either is all of it, or an error: something that is not there never looks as if the
//! writer had removed it.

use crate::{
    crypto::{s3_keys, SnapshotContent, SnapshotRoots, SpaceDomainKeys},
    error::{Result, SpaceError},
    limits::CONTRIBUTION_BYTES_MAX,
    lost_files::SnapshotTree,
    merkle::{encode_snapshot, SnapshotBundle},
    model::{Blake3Digest, ChunkRef, InodeEntry, InodePayload, SnapshotHeader},
    shared::{ContributionListing, ListingTree},
};
use std::collections::{BTreeMap, BTreeSet};

/// A snapshot of a workspace, and what those of its parts list that were read.
///
/// A part is taken apart as it is added, so that whoever reads a contribution never has more of it
/// in memory than [`CONTRIBUTION_BYTES_MAX`] allows, whatever its writer has stored.
#[derive(Debug, Clone)]
pub struct StoredSnapshot {
    /// The object that a lease, a quarantine record or a mark names.
    top: SnapshotBundle,
    /// The files of the contribution that it lists itself.
    listed: ContributionListing,
    /// The files of the contribution in each part.
    parts: BTreeMap<Blake3Digest, ContributionListing>,
    /// The files of the workspace.
    files: Option<SnapshotBundle>,
    /// Size of all entries of the contribution.
    size: usize,
}

impl StoredSnapshot {
    /// The verified snapshot `top`, without its parts.
    pub fn new(top: SnapshotBundle) -> Result<Self> {
        let listed = top.header.listed_tree.as_ref();
        let listed = listed.map(|root| ContributionListing::read(tables(&top), root));
        let listed = listed.transpose()?.unwrap_or_default();
        Ok(Self {
            size: size_with(0, &listed)?,
            top,
            listed,
            parts: BTreeMap::new(),
            files: None,
        })
    }

    /// Header of the snapshot.
    #[must_use]
    pub const fn header(&self) -> &SnapshotHeader {
        &self.top.header
    }

    /// Add `part`, which was read as the part `digest` and verified by itself. One that is not what
    /// the snapshot says of it is an error, and is not added.
    pub fn add(&mut self, digest: Blake3Digest, part: SnapshotBundle) -> Result<()> {
        let (own, top) = (&part.header, &self.top.header);
        let is_named = top.all_parts().any(|named| *named == digest);
        let is_its = own.is_part
            && (own.space_id, own.slice, &own.workspace)
                == (top.space_id, top.slice, &top.workspace)
            && own.epoch <= top.epoch;
        if !is_named || !is_its {
            return Err(SpaceError::Validation {
                reason: format!("snapshot {digest} is no part of the one that names it"),
            });
        }
        if top.files_part == Some(digest) {
            if files_roots(own) != files_roots(top) {
                return Err(SpaceError::Validation {
                    reason: format!(
                        "snapshot {digest} lists other files than the one that names it"
                    ),
                });
            }
            self.files = Some(part);
            return Ok(());
        }
        let listing = ContributionListing::read(tables(&part), &own.root_tree)?;
        self.size = size_with(self.size, &listing)?;
        let before = self.parts.insert(digest, listing);
        assert!(before.is_none(), "each part is added once");
        Ok(())
    }

    /// The contribution alone, without the files of the workspace. Every part of it has to be here.
    pub fn contribution(&self) -> Result<SnapshotBundle> {
        let mut listing = self.listed.clone();
        for digest in &self.top.header.parts {
            let part = self.parts.get(digest);
            let part = part.ok_or_else(|| SpaceError::NotFound {
                key: s3_keys::snapshot(digest),
            })?;
            listing.add(part.clone())?;
        }
        let bundle = self.with_contribution(&listing)?;
        let (signed, found) = (self.top.header.linked_tree, bundle.header.linked_tree);
        if signed == found {
            return Ok(bundle);
        }
        let name = |digest: Option<Blake3Digest>| {
            digest.map_or_else(|| "no contribution".to_owned(), |it| it.to_hex())
        };
        Err(SpaceError::IntegrityMismatch {
            expected: name(signed),
            actual: name(found),
        })
    }

    /// The contribution and the files of the workspace. Every part has to be here.
    pub fn whole(&self) -> Result<SnapshotBundle> {
        let mut whole = self.contribution()?;
        self.add_files(&mut whole)?;
        Ok(whole)
    }

    /// What is left of a snapshot of whose contribution parts may be lost, and how many of them
    /// are. Without the list of the files of the workspace nothing is left.
    ///
    /// The header has the digest of what is left, so nobody else accepts it. Only a repair uses
    /// this, after the user has agreed to the loss.
    pub fn rest(&self) -> Result<(SnapshotBundle, u64)> {
        let (mut listing, mut lost) = (self.listed.clone(), 0);
        for digest in &self.top.header.parts {
            match self.parts.get(digest) {
                Some(part) if listing.has_room_for(part) => listing.add(part.clone())?,
                _ => lost += 1,
            }
        }
        let mut rest = self.with_contribution(&listing)?;
        if lost == 0 && rest.header.linked_tree != self.top.header.linked_tree {
            // Something is missing, although nothing tells what.
            lost = 1;
        }
        self.add_files(&mut rest)?;
        Ok((rest, lost))
    }

    /// The parts of the contribution.
    #[must_use]
    pub fn into_parts(self) -> BTreeMap<Blake3Digest, ContributionListing> {
        self.parts
    }

    fn with_contribution(&self, listing: &ContributionListing) -> Result<SnapshotBundle> {
        let mut bundle = SnapshotBundle {
            header: self.top.header.clone(),
            directories: BTreeMap::new(),
            manifests: BTreeMap::new(),
        };
        bundle.header.linked_tree = None;
        if let Some(tree) = listed_tree(listing)? {
            bundle.header.linked_tree = Some(tree.root);
            (bundle.directories, bundle.manifests) = (tree.directories, tree.manifests);
        }
        Ok(bundle)
    }

    fn add_files(&self, bundle: &mut SnapshotBundle) -> Result<()> {
        let digest = self.top.header.files_part.as_ref();
        let digest = digest.ok_or_else(|| SpaceError::Validation {
            reason: "a snapshot has no list of the files of its workspace".into(),
        })?;
        let files = self.files.as_ref().ok_or_else(|| SpaceError::NotFound {
            key: s3_keys::snapshot(digest),
        })?;
        let (directories, manifests) = tables(files);
        bundle.directories.extend(directories.clone());
        bundle.manifests.extend(manifests.clone());
        Ok(())
    }
}

/// Size of the entries of a contribution that has `before` and `more`, if that is not too much.
fn size_with(before: usize, more: &ContributionListing) -> Result<usize> {
    let size = before.saturating_add(more.size());
    if size > CONTRIBUTION_BYTES_MAX {
        return Err(SpaceError::PayloadTooLarge {
            kind: "list of a contribution",
            bytes: size,
            max: CONTRIBUTION_BYTES_MAX,
        });
    }
    Ok(size)
}

/// Roots of the files of a workspace. A snapshot and its `files_part` have the same.
#[must_use]
pub const fn files_roots(header: &SnapshotHeader) -> (Blake3Digest, Option<Blake3Digest>) {
    (header.root_tree, header.worktree_tree)
}

/// Directories and manifests of a snapshot.
type Tables<'a> = (
    &'a BTreeMap<Blake3Digest, Vec<InodeEntry>>,
    &'a BTreeMap<Blake3Digest, Vec<ChunkRef>>,
);

fn tables(bundle: &SnapshotBundle) -> Tables<'_> {
    (&bundle.directories, &bundle.manifests)
}

/// Digest under which a snapshot signs the contribution `listing`, or `None` if it is empty.
pub fn root_of(listing: &ContributionListing) -> Result<Option<Blake3Digest>> {
    if listing.is_empty() {
        return Ok(None);
    }
    listing.tree().map(|tree| Some(tree.root))
}

/// What is below `roots`, and nothing else of the tables.
pub fn subtree(
    (directories, manifests): Tables<'_>,
    roots: impl IntoIterator<Item = Blake3Digest>,
) -> Result<SnapshotTables> {
    let missing = |digest: &Blake3Digest| SpaceError::Validation {
        reason: format!("snapshot missing {digest}"),
    };
    let mut found = SnapshotTables::default();
    let mut open: Vec<Blake3Digest> = roots.into_iter().collect();
    while let Some(digest) = open.pop() {
        if found.directories.contains_key(&digest) {
            continue;
        }
        let entries = directories.get(&digest).ok_or_else(|| missing(&digest))?;
        for entry in entries {
            match &entry.payload {
                InodePayload::Dir { children_blake3 } => open.push(*children_blake3),
                InodePayload::Chunked { manifest_blake3 } => {
                    let manifest = manifests.get(manifest_blake3);
                    let manifest = manifest.ok_or_else(|| missing(manifest_blake3))?;
                    found.manifests.insert(*manifest_blake3, manifest.clone());
                }
                _ => {}
            }
        }
        found.directories.insert(digest, entries.clone());
    }
    Ok(found)
}

/// Directories and manifests by their digests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotTables {
    /// Map from `children_blake3` to sorted directory entries.
    pub directories: BTreeMap<Blake3Digest, Vec<InodeEntry>>,
    /// Map from `manifest_blake3` to file chunk lists.
    pub manifests: BTreeMap<Blake3Digest, Vec<ChunkRef>>,
}

impl SnapshotTables {
    /// Digests of all chunks that the files need.
    #[must_use]
    pub fn chunk_digests(&self) -> BTreeSet<Blake3Digest> {
        chunks_in((&self.directories, &self.manifests))
    }
}

/// Digests of all chunks that files in these directories need.
pub(crate) fn chunks_in((directories, manifests): Tables<'_>) -> BTreeSet<Blake3Digest> {
    let entries = directories.values().flatten();
    let single = entries.filter_map(|entry| match &entry.payload {
        InodePayload::SingleChunk { blake3 } => Some(*blake3),
        _ => None,
    });
    let chunked = manifests.values().flatten().map(|chunk| chunk.blake3);
    single.chain(chunked).collect()
}

/// What the header of a part says that lists the files of a workspace.
#[must_use]
pub const fn files_content(roots: SnapshotRoots) -> SnapshotContent {
    SnapshotContent {
        roots: SnapshotRoots {
            linked_tree: None,
            lacks_contribution: false,
            ..roots
        },
        listed_tree: None,
        files_part: None,
        parts: Vec::new(),
        is_part: true,
    }
}

/// What the header of a part of a contribution says.
#[must_use]
pub fn part_content(tree: &ListingTree) -> SnapshotContent {
    files_content(tree.root.into())
}

/// Objects of a snapshot, sealed.
#[derive(Debug, Clone)]
pub struct SealedSnapshot {
    /// The parts by their digest. All of them have to be stored before the snapshot is.
    pub parts: BTreeMap<Blake3Digest, Vec<u8>>,
    /// Digest of the snapshot, which a record can name.
    pub digest: Blake3Digest,
    /// The snapshot itself.
    pub top: Vec<u8>,
}

/// Seal a snapshot of `tree` that has no part in common with another one. `sign` makes the header
/// of each object.
pub fn seal_snapshot(
    keys: &SpaceDomainKeys,
    tree: &SnapshotTree,
    sign: impl Fn(SnapshotContent) -> Result<SnapshotHeader>,
) -> Result<SealedSnapshot> {
    let seal = |content, tables: SnapshotTables| {
        let bundle = SnapshotBundle {
            header: sign(content)?,
            directories: tables.directories,
            manifests: tables.manifests,
        };
        let bytes = encode_snapshot(keys, &bundle)?;
        Ok::<_, SpaceError>((Blake3Digest::hash(&bytes), bytes))
    };
    let tables = (&tree.directories, &tree.manifests);
    let roots = &tree.roots;
    let linked = roots.linked_tree.as_ref();
    let linked = linked.map(|root| ContributionListing::read(tables, root));
    let linked = linked.transpose()?.unwrap_or_default();
    let roots = SnapshotRoots {
        linked_tree: root_of(&linked)?,
        ..*roots
    };
    let files = [Some(roots.root_tree), roots.worktree_tree];
    let files = subtree(tables, files.into_iter().flatten())?;
    let (files_part, files) = seal(files_content(roots), files)?;
    let divided = linked.divide(&BTreeMap::new())?;
    let (mut parts, mut names) = (BTreeMap::from([(files_part, files)]), BTreeSet::new());
    for part in &divided.new {
        let tree = part.tree()?;
        let (digest, part) = seal(part_content(&tree), tree.into())?;
        parts.insert(digest, part);
        names.insert(digest);
    }
    let listed = listed_tree(&divided.listed)?;
    let content = SnapshotContent {
        roots,
        listed_tree: listed.as_ref().map(|tree| tree.root),
        files_part: Some(files_part),
        parts: names.into_iter().collect(),
        is_part: false,
    };
    let (digest, top) = seal(content, listed.map_or_else(Default::default, Into::into))?;
    assert!(!parts.contains_key(&digest));
    Ok(SealedSnapshot { parts, digest, top })
}

/// Directories of what a snapshot lists itself of its contribution, or `None` if that is nothing.
pub fn listed_tree(listing: &ContributionListing) -> Result<Option<ListingTree>> {
    if listing.is_empty() {
        return Ok(None);
    }
    listing.tree().map(Some)
}

impl From<ListingTree> for SnapshotTables {
    fn from(tree: ListingTree) -> Self {
        Self {
            directories: tree.directories,
            manifests: tree.manifests,
        }
    }
}

#[cfg(test)]
mod tests;
