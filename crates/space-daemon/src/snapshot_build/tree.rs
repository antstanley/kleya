//! The tree of a workspace at the moment of a capture: what of it is known, and what has to be
//! read.

use crate::{
    attribute_files::AttributeFiles, contributions::repository::is_shared,
    limits::SNAPSHOT_TREE_DEPTH_MAX,
};
use space_core::{
    artifacts::is_transient,
    limits::MODE_MASK,
    merkle::{hash_directory, hash_manifest},
    model::{Blake3Digest, ChunkRef, InodeEntry, InodePayload, WorkspaceName},
    shared::{classify_repo_path, RepoPath},
    slices::{route_path, SliceRoute, SpaceIgnore},
    vcs::is_worktree_exclude_link,
    Result, SpaceError,
};
use space_nfs::{
    proto::FType3,
    storage::{ExtentList, StoreView, StoredInode, ROOT_INO},
    SpaceVfs,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

const PLAIN_DIR_MODE: u32 = 0o755;
const ARTIFACTS: &str = "artifacts/";

/// What decides whether a file has to be read.
#[derive(Clone)]
pub(super) struct TreeRules {
    /// Has the content that decides whether a file is one of the user.
    pub(super) vfs: Arc<SpaceVfs>,
    pub(super) ignore: SpaceIgnore,
    /// Digests that the snapshot may name without uploading them.
    pub(super) carry: Arc<BTreeSet<Blake3Digest>>,
    /// Read every file that has its content here, also a flushed one.
    pub(super) reads_all: bool,
    /// Ends the walk.
    pub(super) stop: CancellationToken,
}

/// A file whose content is not known yet.
pub(super) struct FileToRead {
    /// One of its names.
    pub(super) path: String,
    pub(super) source: FileSource,
}

/// Where the content of a file is.
pub(super) enum FileSource {
    /// In the extents of a stored file.
    Extents {
        inode: Box<StoredInode>,
        extents: ExtentList,
    },
    /// Here. No stored file has it.
    Made(Vec<u8>),
}

impl FileToRead {
    /// The stored file, if there is one.
    pub(super) fn ino(&self) -> Option<u64> {
        match &self.source {
            FileSource::Extents { inode, .. } => Some(inode.ino),
            FileSource::Made(_) => None,
        }
    }
}

/// What a file that was read consists of.
pub(super) struct FileRead {
    /// The stored file, if there is one.
    pub(super) ino: Option<u64>,
    pub(super) mode: u32,
    pub(super) size: u64,
    pub(super) mtime_ns: u64,
    /// When the content that was read was last changed.
    pub(super) content_ns: u64,
    pub(super) payload: InodePayload,
    pub(super) manifest: Option<Arc<Vec<ChunkRef>>>,
}

/// One entry of a directory.
pub(super) enum Slot {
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

impl FileRead {
    fn entry(&self, name: String) -> InodeEntry {
        InodeEntry {
            name,
            mode: self.mode,
            size: self.size,
            mtime_ns: self.mtime_ns,
            payload: self.payload.clone(),
        }
    }
}

impl Slot {
    /// The entry of a file, once `read` has the content of each file that had to be read.
    pub(super) fn entry(self, read: &[FileRead]) -> Option<InodeEntry> {
        match self {
            Self::Known(entry) => Some(entry),
            Self::File { name, file } => read.get(file).map(|file| file.entry(name)),
            Self::Dir { .. } => None,
        }
    }

    /// A directory that is only in the snapshot, or whose attributes do not matter.
    pub(super) const fn plain_dir(name: String, dir: usize) -> Self {
        Self::Dir {
            name,
            mode: PLAIN_DIR_MODE,
            mtime_ns: 0,
            dir,
        }
    }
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
#[derive(Clone)]
pub(super) struct BuiltTree {
    pub(super) root: Blake3Digest,
    pub(super) directories: BTreeMap<Blake3Digest, Vec<InodeEntry>>,
    pub(super) manifests: BTreeMap<Blake3Digest, Vec<ChunkRef>>,
}

pub(super) struct Walk<'a> {
    pub(super) view: &'a StoreView,
    rules: &'a TreeRules,
    attribute_files: AttributeFiles<'a>,
    pub(super) tree: WalkedTree,
    /// Index of each file to read by its inode, because it may have several names.
    seen: BTreeMap<u64, usize>,
    /// Files in `artifacts/` that were not published by renaming them. They may be incomplete.
    pub(super) unpublished: BTreeSet<String>,
}

/// Walk the tree of `workspace`. A workspace without a directory is an empty tree.
pub(super) fn walk(
    view: &StoreView,
    workspace: &WorkspaceName,
    rules: &TreeRules,
) -> Result<WalkedTree> {
    let mut walk = Walk::new(view, rules);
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

/// Whether a snapshot has the file or directory at `path`.
fn is_stored(path: &str, ignore: &SpaceIgnore) -> bool {
    if let Some(path) = path.strip_prefix("repo/") {
        return matches!(classify_repo_path(path), RepoPath::Worktree { .. });
    }
    let route = route_path(path, ignore);
    let is_left_out = matches!(
        route,
        SliceRoute::LocalScratch { .. } | SliceRoute::ContributionReadOnly
    );
    !is_left_out
}

impl WalkedTree {
    /// Drop the directory that was added last, with this index, if it is empty. Returns whether it
    /// was.
    pub(super) fn drop_empty_dir(&mut self, dir: usize) -> bool {
        assert_eq!(dir + 1, self.dirs.len());
        let is_empty = self.dirs[dir].is_empty();
        if is_empty {
            self.dirs.pop();
        }
        is_empty
    }

    /// Add a directory, and return its index.
    pub(super) fn push_dir(&mut self, slots: Vec<Slot>) -> usize {
        self.dirs.push(slots);
        self.dirs.len() - 1
    }
}

impl<'a> Walk<'a> {
    pub(super) fn new(view: &'a StoreView, rules: &'a TreeRules) -> Self {
        Self {
            view,
            rules,
            attribute_files: AttributeFiles::new(&rules.vfs, view),
            tree: WalkedTree::default(),
            seen: BTreeMap::new(),
            unpublished: BTreeSet::new(),
        }
    }

    /// A file that is only in the snapshot.
    pub(super) fn made(&mut self, name: &str, content: Vec<u8>) -> Slot {
        self.tree.files.push(FileToRead {
            path: name.to_owned(),
            source: FileSource::Made(content),
        });
        Slot::File {
            name: name.to_owned(),
            file: self.tree.files.len() - 1,
        }
    }

    /// A file of an earlier snapshot. `path` is where it is in the snapshot.
    pub(super) fn carried(
        &mut self,
        path: &str,
        entry: &InodeEntry,
        manifests: &BTreeMap<Blake3Digest, Vec<ChunkRef>>,
    ) -> Slot {
        let mut chunks = Vec::new();
        match &entry.payload {
            InodePayload::SingleChunk { blake3 } => chunks.push(*blake3),
            InodePayload::Chunked { manifest_blake3 } => {
                if let Some(manifest) = manifests.get(manifest_blake3) {
                    chunks.extend(manifest.iter().map(|chunk| chunk.blake3));
                    let known = &mut self.tree.manifests;
                    known.insert(*manifest_blake3, manifest.clone());
                }
            }
            _ => {}
        }
        for chunk in chunks.iter().filter(|it| !self.rules.carry.contains(it)) {
            let outside = self.tree.outside.entry(*chunk);
            outside.or_insert_with(|| path.to_owned());
        }
        Slot::Known(entry.clone())
    }

    /// Add a directory with everything in it, and return its index.
    pub(super) fn dir(&mut self, dir_ino: u64, dir_rel: &str, depth: usize) -> Result<usize> {
        if depth > SNAPSHOT_TREE_DEPTH_MAX {
            return Err(SpaceError::Validation {
                reason: format!(
                    "workspace directory depth exceeds bound {SNAPSHOT_TREE_DEPTH_MAX}"
                ),
            });
        }
        let mut slots = Vec::new();
        let entries = self.view.dirents(dir_ino)?;
        self.attribute_files.prefetch(&entries)?;
        for (name, ino) in entries {
            if self.rules.stop.is_cancelled() {
                return Err(super::stopped());
            }
            let path = format!("{dir_rel}/{name}");
            if !is_stored(&path, &self.rules.ignore) {
                continue;
            }
            let inode = self.view.named_inode(ino)?;
            if self.attribute_files.has(&name, &inode)? {
                continue;
            }
            let is_artifact = path.starts_with(ARTIFACTS);
            if is_artifact && is_transient(&name) {
                continue;
            }
            if is_artifact && inode.ftype != FType3::Dir && !inode.artifact_published {
                self.unpublished.insert(path);
                continue;
            }
            slots.extend(match inode.ftype {
                FType3::Dir => {
                    let dir = self.dir(ino, &path, depth + 1)?;
                    let is_worktree = path.starts_with("repo/");
                    if (is_artifact || is_worktree) && self.tree.drop_empty_dir(dir) {
                        continue;
                    }
                    Some(Slot::Dir {
                        name,
                        mode: inode.mode & MODE_MASK,
                        mtime_ns: inode.mtime_ns,
                        dir,
                    })
                }
                FType3::Lnk => {
                    let target = inode.symlink_target.clone().filter(|t| !t.is_empty());
                    // Each host has its own.
                    let target = target.filter(|t| !is_worktree_exclude_link(&path, t));
                    target.map(|target| {
                        let size = target.len() as u64;
                        let payload = InodePayload::Symlink { target };
                        Slot::Known(entry_of(name, &inode, size, payload))
                    })
                }
                // What all hosts have is no contribution.
                FType3::Reg if path.starts_with("artifacts/") && is_shared(&inode) => None,
                FType3::Reg => Some(self.file(name, path, inode)?),
            });
        }
        Ok(self.tree.push_dir(slots))
    }

    pub(super) fn file(&mut self, name: String, path: String, inode: StoredInode) -> Result<Slot> {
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
            source: FileSource::Extents {
                extents: self.view.extents(inode.ino)?,
                inode: Box::new(inode),
            },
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
    /// All known manifests, and those of the files that were read.
    pub(super) fn manifests_with(
        &self,
        read: &[FileRead],
    ) -> BTreeMap<Blake3Digest, Vec<ChunkRef>> {
        let mut manifests = self.manifests.clone();
        for file in read {
            if let (InodePayload::Chunked { manifest_blake3 }, Some(manifest)) =
                (&file.payload, &file.manifest)
            {
                manifests.insert(*manifest_blake3, manifest.as_ref().clone());
            }
        }
        manifests
    }

    /// Complete the tree with what was read: one result for each of `files`, in the same order.
    pub(super) fn build(self, read: &[FileRead]) -> Result<BuiltTree> {
        assert_eq!(read.len(), self.files.len());
        let manifests = self.manifests_with(read);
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
                Slot::File { name, file } => read[file].entry(name),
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
