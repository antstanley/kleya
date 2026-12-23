//! Which files of a snapshot need a given chunk, and the same tree without those files.
//!
//! `kleya space recover` uses this when chunks are in no stored packlet any more. Directories
//! are shared by digest, so each is examined once, however often the tree refers to it.

use crate::{
    error::{Result, SpaceError},
    merkle::{hash_directory, SnapshotBundle},
    model::{Blake3Digest, ChunkRef, InodeEntry, InodePayload},
};
use std::collections::{BTreeMap, BTreeSet};

/// Directory tables and chunk manifests of a tree that no header describes yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotTree {
    /// Digest of the root directory.
    pub root_tree: Blake3Digest,
    /// Map from `children_blake3` to sorted directory entries.
    pub directories: BTreeMap<Blake3Digest, Vec<InodeEntry>>,
    /// Map from `manifest_blake3` to file chunk lists.
    pub manifests: BTreeMap<Blake3Digest, Vec<ChunkRef>>,
}

impl SnapshotBundle {
    /// Paths of all files with a chunk in `lost`, relative to the root and in byte order.
    pub fn files_needing(&self, lost: &BTreeSet<Blake3Digest>) -> Result<Vec<String>> {
        let mut affected = BTreeSet::new();
        for digest in self.directories_children_first()? {
            let entries = self.directory(&digest)?;
            let needs = |entry: &InodeEntry| match &entry.payload {
                InodePayload::Dir { children_blake3 } => affected.contains(children_blake3),
                _ => self.is_lost(entry, lost),
            };
            if entries.iter().any(needs) {
                affected.insert(digest);
            }
        }
        let mut paths = Vec::new();
        let mut open = Vec::new();
        if affected.contains(&self.header.root_tree) {
            open.push((self.header.root_tree, String::new()));
        }
        while let Some((digest, prefix)) = open.pop() {
            for entry in self.directory(&digest)? {
                let path = format!("{prefix}{}", entry.name);
                match &entry.payload {
                    InodePayload::Dir { children_blake3 } if affected.contains(children_blake3) => {
                        open.push((*children_blake3, format!("{path}/")));
                    }
                    _ if self.is_lost(entry, lost) => paths.push(path),
                    _ => {}
                }
            }
        }
        paths.sort_unstable();
        assert_eq!(
            paths.is_empty(),
            !affected.contains(&self.header.root_tree),
            "an affected root directory has a lost file below it"
        );
        Ok(paths)
    }

    /// The same tree without the files that have a chunk in `lost`. Directories stay, also when
    /// nothing is left in them.
    pub fn tree_without(&self, lost: &BTreeSet<Blake3Digest>) -> Result<SnapshotTree> {
        let mut renamed: BTreeMap<Blake3Digest, Blake3Digest> = BTreeMap::new();
        let mut directories = BTreeMap::new();
        let mut manifests = BTreeMap::new();
        for digest in self.directories_children_first()? {
            let mut entries = Vec::new();
            for entry in self.directory(&digest)? {
                if self.is_lost(entry, lost) {
                    continue;
                }
                let mut entry = entry.clone();
                match &mut entry.payload {
                    InodePayload::Dir { children_blake3 } => {
                        let child = renamed.get(children_blake3);
                        *children_blake3 = *child.ok_or_else(|| no_directory(children_blake3))?;
                    }
                    InodePayload::Chunked { manifest_blake3 } => {
                        if let Some(manifest) = self.manifests.get(manifest_blake3) {
                            manifests.insert(*manifest_blake3, manifest.clone());
                        }
                    }
                    _ => {}
                }
                entries.push(entry);
            }
            let new_digest = hash_directory(&entries)?;
            directories.insert(new_digest, entries);
            renamed.insert(digest, new_digest);
        }
        let root = &self.header.root_tree;
        let root_tree = *renamed.get(root).ok_or_else(|| no_directory(root))?;
        assert!(directories.contains_key(&root_tree));
        Ok(SnapshotTree {
            root_tree,
            directories,
            manifests,
        })
    }

    fn is_lost(&self, entry: &InodeEntry, lost: &BTreeSet<Blake3Digest>) -> bool {
        match &entry.payload {
            InodePayload::SingleChunk { blake3 } => lost.contains(blake3),
            InodePayload::Chunked { manifest_blake3 } => self
                .manifests
                .get(manifest_blake3)
                .is_none_or(|chunks| chunks.iter().any(|chunk| lost.contains(&chunk.blake3))),
            _ => false,
        }
    }

    fn directory(&self, digest: &Blake3Digest) -> Result<&Vec<InodeEntry>> {
        self.directories
            .get(digest)
            .ok_or_else(|| no_directory(digest))
    }

    /// Every directory below the root once, each after all directories it contains.
    fn directories_children_first(&self) -> Result<Vec<Blake3Digest>> {
        let mut ordered = Vec::new();
        let mut entered = BTreeSet::new();
        // Each directory is met twice: before its children, and once they are all listed.
        let mut open = vec![(self.header.root_tree, false)];
        while let Some((digest, children_listed)) = open.pop() {
            if children_listed {
                ordered.push(digest);
                continue;
            }
            if !entered.insert(digest) {
                continue;
            }
            open.push((digest, true));
            for entry in self.directory(&digest)? {
                if let InodePayload::Dir { children_blake3 } = &entry.payload {
                    open.push((*children_blake3, false));
                }
            }
        }
        assert_eq!(ordered.last(), Some(&self.header.root_tree));
        assert_eq!(ordered.len(), entered.len());
        Ok(ordered)
    }
}

fn no_directory(digest: &Blake3Digest) -> SpaceError {
    SpaceError::Validation {
        reason: format!("snapshot missing directory {digest}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        crypto::{sign_snapshot_header, HybridSigningKeyPair},
        merkle::build_file_entry,
        model::{IrohEndpointId, SliceKind, WorkspaceName},
    };

    struct Tree {
        directories: BTreeMap<Blake3Digest, Vec<InodeEntry>>,
        manifests: BTreeMap<Blake3Digest, Vec<ChunkRef>>,
    }

    impl Tree {
        fn file(&mut self, name: &str, content: &[u8]) -> InodeEntry {
            let file = build_file_entry(name, 0o644, 1, content).unwrap();
            self.manifests.extend(file.manifest);
            file.entry
        }

        fn dir(&mut self, name: &str, entries: Vec<InodeEntry>) -> InodeEntry {
            let children_blake3 = hash_directory(&entries).unwrap();
            self.directories.insert(children_blake3, entries);
            InodeEntry {
                name: name.into(),
                mode: 0o755,
                size: 0,
                mtime_ns: 1,
                payload: InodePayload::Dir { children_blake3 },
            }
        }

        fn bundle(mut self, entries: Vec<InodeEntry>) -> SnapshotBundle {
            let root_tree = hash_directory(&entries).unwrap();
            self.directories.insert(root_tree, entries);
            let root = HybridSigningKeyPair::generate().unwrap();
            let header = sign_snapshot_header(
                &root,
                root.space_id(),
                SliceKind::LeasedWorkspace,
                Some(WorkspaceName::new("agent-1").unwrap()),
                1,
                1,
                None,
                root_tree,
                1,
                IrohEndpointId::from_bytes([1; 32]),
                None,
            );
            let bundle = SnapshotBundle {
                header: header.unwrap(),
                directories: self.directories,
                manifests: self.manifests,
            };
            bundle.validate_merkle().unwrap();
            bundle
        }
    }

    /// `a/x.bin` and `b/x.bin` share a directory table; `big.bin` has several chunks.
    fn sample() -> (SnapshotBundle, Vec<u8>, Vec<u8>) {
        let mut tree = Tree {
            directories: BTreeMap::new(),
            manifests: BTreeMap::new(),
        };
        let medium = b"medium ".repeat(1_000);
        let big: Vec<u8> = (0..300_000u32).flat_map(u32::to_le_bytes).collect();
        let shared = vec![
            tree.file("small.txt", b"inline"),
            tree.file("x.bin", &medium),
        ];
        let (a, b) = (tree.dir("a", shared.clone()), tree.dir("b", shared));
        let top = vec![a, b, tree.file("big.bin", &big), tree.file("y.txt", b"y")];
        (tree.bundle(top), medium, big)
    }

    #[test]
    fn every_path_that_needs_a_lost_chunk_is_listed_once() {
        let (bundle, medium, _) = sample();
        let all = bundle.chunk_digests();
        assert!(all.len() > 3);
        assert_eq!(
            bundle.files_needing(&BTreeSet::new()).unwrap(),
            [""; 0],
            "nothing is lost"
        );
        let single = BTreeSet::from([Blake3Digest::hash(&medium)]);
        let paths = bundle.files_needing(&single).unwrap();
        assert_eq!(paths, ["a/x.bin", "b/x.bin"]);
        let one_of_many = all.iter().find(|d| !single.contains(*d)).copied();
        let paths = bundle.files_needing(&one_of_many.into_iter().collect());
        assert_eq!(paths.unwrap(), ["big.bin"]);
        let paths = bundle.files_needing(&all).unwrap();
        assert_eq!(paths, ["a/x.bin", "b/x.bin", "big.bin"]);
    }

    #[test]
    fn the_remaining_tree_keeps_every_other_file_unchanged() {
        let (bundle, medium, _) = sample();
        let lost = BTreeSet::from([Blake3Digest::hash(&medium)]);
        let tree = bundle.tree_without(&lost).unwrap();
        let rest = SnapshotBundle {
            header: crate::model::SnapshotHeader {
                root_tree: tree.root_tree,
                ..bundle.header.clone()
            },
            directories: tree.directories,
            manifests: tree.manifests,
        };
        rest.validate_merkle().unwrap();
        assert_eq!(rest.files_needing(&lost).unwrap(), [""; 0]);
        let mut expected = bundle.chunk_digests();
        assert!(expected.remove(&Blake3Digest::hash(&medium)));
        assert_eq!(rest.chunk_digests(), expected);
        let root = &rest.directories[&rest.header.root_tree];
        let old_root = &bundle.directories[&bundle.header.root_tree];
        assert_eq!(root.len(), old_root.len());
        assert_eq!(root[2..], old_root[2..]);

        let untouched = bundle.tree_without(&BTreeSet::new()).unwrap();
        assert_eq!(untouched.root_tree, bundle.header.root_tree);
        assert_eq!(untouched.directories, bundle.directories);
        assert_eq!(untouched.manifests, bundle.manifests);
    }
}
