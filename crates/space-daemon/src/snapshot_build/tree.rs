//! The tree of a workspace at the moment of a capture: what of it is known, and what has to be
//! read.

use crate::limits::SNAPSHOT_TREE_DEPTH_MAX;
use space_core::{
    limits::MODE_MASK,
    merkle::{hash_directory, hash_manifest},
    model::{Blake3Digest, ChunkRef, InodeEntry, InodePayload, WorkspaceName},
    slices::{route_path, SliceRoute, SpaceIgnore},
    Result, SpaceError,
};
use space_nfs::{
    proto::FType3,
    storage::{ExtentList, StoreView, StoredInode, ROOT_INO},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

/// What decides whether a file has to be read.
#[derive(Clone)]
pub(super) struct TreeRules {
    pub(super) ignore: SpaceIgnore,
    /// Digests that the snapshot may name without uploading them.
    pub(super) carry: Arc<BTreeSet<Blake3Digest>>,
    /// Read every file that has its content here, also a flushed one.
    pub(super) reads_all: bool,
    /// Ends the walk.
    pub(super) stop: CancellationToken,
}

/// A file whose content is read from its extents.
pub(super) struct FileToRead {
    /// One of its names.
    pub(super) path: String,
    pub(super) inode: StoredInode,
    pub(super) extents: ExtentList,
}

/// What a file that was read consists of.
pub(super) struct FileRead {
    pub(super) ino: u64,
    pub(super) mode: u32,
    pub(super) size: u64,
    pub(super) mtime_ns: u64,
    /// When the content that was read was last changed.
    pub(super) content_ns: u64,
    pub(super) payload: InodePayload,
    pub(super) manifest: Option<Arc<Vec<ChunkRef>>>,
}

/// One entry of a directory.
enum Slot {
    Known(InodeEntry),
    Dir {
        name: String,
        mode: u32,
        mtime_ns: u64,
        /// Index of the directory, which comes before the one that this is in.
        dir: usize,
    },
    File {
        name: String,
        /// Index among the files to read.
        file: usize,
    },
}

/// The tree as far as it is known without reading any content.
#[derive(Default)]
pub(super) struct WalkedTree {
    /// Every directory after the ones in it, so the root is the last one.
    dirs: Vec<Vec<Slot>>,
    pub(super) files: Vec<FileToRead>,
    manifests: BTreeMap<Blake3Digest, Vec<ChunkRef>>,
    /// Chunks of remote files that have to be uploaded again, with one path that needs each.
    pub(super) outside: BTreeMap<Blake3Digest, String>,
}

/// A complete tree.
pub(super) struct BuiltTree {
    pub(super) root: Blake3Digest,
    pub(super) directories: BTreeMap<Blake3Digest, Vec<InodeEntry>>,
    pub(super) manifests: BTreeMap<Blake3Digest, Vec<ChunkRef>>,
}

struct Walk<'a> {
    view: &'a StoreView,
    rules: &'a TreeRules,
    tree: WalkedTree,
    /// Index of each file to read by its inode, because it may have several names.
    seen: BTreeMap<u64, usize>,
}

/// Walk the tree of `workspace`. A workspace without a directory is an empty tree.
pub(super) fn walk(
    view: &StoreView,
    workspace: &WorkspaceName,
    rules: &TreeRules,
) -> Result<WalkedTree> {
    let mut walk = Walk {
        view,
        rules,
        tree: WalkedTree::default(),
        seen: BTreeMap::new(),
    };
    let root = match view.dirents(ROOT_INO)?.get("ws") {
        Some(ws) => view.dirents(*ws)?.get(workspace.as_str()).copied(),
        None => None,
    };
    match root {
        Some(root) => {
            walk.dir(root, &format!("ws/{workspace}"), 0)?;
        }
        None => walk.tree.dirs.push(Vec::new()),
    }
    assert!(!walk.tree.dirs.is_empty());
    Ok(walk.tree)
}

fn entry_of(name: String, inode: &StoredInode, size: u64, payload: InodePayload) -> InodeEntry {
    InodeEntry {
        name,
        mode: inode.mode & MODE_MASK,
        size,
        mtime_ns: inode.mtime_ns,
        payload,
    }
}

impl Walk<'_> {
    /// Add a directory with everything in it, and return its index.
    fn dir(&mut self, dir_ino: u64, dir_rel: &str, depth: usize) -> Result<usize> {
        if depth > SNAPSHOT_TREE_DEPTH_MAX {
            return Err(SpaceError::Validation {
                reason: format!(
                    "workspace directory depth exceeds bound {SNAPSHOT_TREE_DEPTH_MAX}"
                ),
            });
        }
        let mut slots = Vec::new();
        for (name, ino) in self.view.dirents(dir_ino)? {
            if self.rules.stop.is_cancelled() {
                return Err(super::stopped());
            }
            let path = format!("{dir_rel}/{name}");
            if matches!(
                route_path(&path, &self.rules.ignore),
                SliceRoute::LocalScratch { .. }
            ) {
                continue;
            }
            let Some(inode) = self.view.inode(ino)? else {
                continue;
            };
            slots.extend(match inode.ftype {
                FType3::Dir => Some(Slot::Dir {
                    name,
                    mode: inode.mode & MODE_MASK,
                    mtime_ns: inode.mtime_ns,
                    dir: self.dir(ino, &path, depth + 1)?,
                }),
                FType3::Lnk => {
                    let target = inode.symlink_target.clone().filter(|t| !t.is_empty());
                    target.map(|target| {
                        let size = target.len() as u64;
                        let payload = InodePayload::Symlink { target };
                        Slot::Known(entry_of(name, &inode, size, payload))
                    })
                }
                FType3::Reg => Some(self.file(name, path, inode)?),
            });
        }
        self.tree.dirs.push(slots);
        Ok(self.tree.dirs.len() - 1)
    }

    fn file(&mut self, name: String, path: String, inode: StoredInode) -> Result<Slot> {
        if let Some(file) = self.seen.get(&inode.ino) {
            return Ok(Slot::File { name, file: *file });
        }
        if let Some(payload) = &inode.remote_payload {
            let digests = digests_of(&inode, payload)?;
            let outside = |digest: &&Blake3Digest| !self.rules.carry.contains(*digest);
            let outside: Vec<Blake3Digest> = digests.iter().filter(outside).copied().collect();
            if !inode.has_extents || (outside.is_empty() && !self.rules.reads_all) {
                for digest in outside {
                    let of = self.tree.outside.entry(digest);
                    of.or_insert_with(|| path.clone());
                }
                if let (InodePayload::Chunked { manifest_blake3 }, Some(manifest)) =
                    (payload, &inode.remote_manifest)
                {
                    let known = self.tree.manifests.entry(*manifest_blake3);
                    known.or_insert_with(|| manifest.as_ref().clone());
                }
                return Ok(Slot::Known(entry_of(
                    name,
                    &inode,
                    inode.size,
                    payload.clone(),
                )));
            }
        }
        let file = self.tree.files.len();
        self.seen.insert(inode.ino, file);
        self.tree.files.push(FileToRead {
            path,
            extents: self.view.extents(inode.ino)?,
            inode,
        });
        Ok(Slot::File { name, file })
    }
}

/// Chunks of a file whose stored content is known.
fn digests_of(inode: &StoredInode, payload: &InodePayload) -> Result<Vec<Blake3Digest>> {
    match payload {
        InodePayload::SingleChunk { blake3 } => Ok(vec![*blake3]),
        InodePayload::Chunked { manifest_blake3 } => {
            let missing = || SpaceError::Validation {
                reason: "sparse chunked inode missing remote_manifest".into(),
            };
            let manifest = inode.remote_manifest.as_deref().ok_or_else(missing)?;
            let computed = hash_manifest(manifest)?;
            if computed != *manifest_blake3 {
                return Err(SpaceError::IntegrityMismatch {
                    expected: manifest_blake3.to_hex(),
                    actual: computed.to_hex(),
                });
            }
            Ok(manifest.iter().map(|chunk| chunk.blake3).collect())
        }
        _ => Ok(Vec::new()),
    }
}

impl WalkedTree {
    /// Complete the tree with what was read: one result for each of `files`, in the same order.
    pub(super) fn build(self, read: &[FileRead]) -> Result<BuiltTree> {
        assert_eq!(read.len(), self.files.len());
        let mut manifests = self.manifests;
        for file in read {
            if let (InodePayload::Chunked { manifest_blake3 }, Some(manifest)) =
                (&file.payload, &file.manifest)
            {
                manifests.insert(*manifest_blake3, manifest.as_ref().clone());
            }
        }
        let mut directories = BTreeMap::new();
        let mut digests: Vec<Blake3Digest> = Vec::with_capacity(self.dirs.len());
        for slots in self.dirs {
            let entries = slots.into_iter().map(|slot| match slot {
                Slot::Known(entry) => entry,
                Slot::Dir {
                    name,
                    mode,
                    mtime_ns,
                    dir,
                } => InodeEntry {
                    name,
                    mode,
                    size: 0,
                    mtime_ns,
                    payload: InodePayload::Dir {
                        children_blake3: digests[dir],
                    },
                },
                Slot::File { name, file } => InodeEntry {
                    name,
                    mode: read[file].mode,
                    size: read[file].size,
                    mtime_ns: read[file].mtime_ns,
                    payload: read[file].payload.clone(),
                },
            });
            let entries: Vec<InodeEntry> = entries.collect();
            // This validates every entry.
            let digest = hash_directory(&entries)?;
            directories.insert(digest, entries);
            digests.push(digest);
        }
        let root = digests.last().copied();
        let root = root.ok_or_else(|| SpaceError::Validation {
            reason: "a tree has no root directory".into(),
        })?;
        Ok(BuiltTree {
            root,
            directories,
            manifests,
        })
    }
}
