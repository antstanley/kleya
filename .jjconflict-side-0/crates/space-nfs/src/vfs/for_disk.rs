//! Files of the store that go to the disk of a [local copy](space_core::local_copy).

use super::{attribute_files::last_name, validate_entry_name, SpaceVfs};
use crate::{
    limits::{DISK_PIECE_BYTES, PATH_DEPTH_MAX},
    proto::FType3,
    storage::{DiskTree, OnDisk, StoredInode},
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    attribute_files::{is_attribute_file, is_attribute_name},
    local_copy::{Part, TreeRules, TreeState},
    model::{Blake3Digest, InodePayload},
    slices::SpaceIgnore,
    Result, SpaceError,
};

/// Directory of the objects in the repository.
const OBJECTS: &str = ".git/objects";

/// A file of the store that has to be written to the disk.
#[derive(Debug, Clone)]
pub struct StoredFile {
    /// Path relative to the tree.
    pub path: String,
    /// The file as it was when the tree was listed.
    pub inode: StoredInode,
}

impl StoredFile {
    /// Chunks that have to be fetched for its content, in order, each with the byte at which it
    /// begins. None if the content is here.
    #[must_use]
    pub fn chunks(&self) -> Vec<(u64, Blake3Digest)> {
        let chunks = self.inode.placed_chunks();
        chunks.filter(|_| self.inode.is_remote()).collect()
    }

    /// Whether the beginning of its content decides if it belongs on the disk. That is so for the
    /// files of `tree` that can be attribute files of macOS in a repository. No listing of a mount
    /// shows those to Git, and on the disk nothing could hide them.
    #[must_use]
    pub fn is_decided_by_content(&self, tree: &DiskTree) -> bool {
        let dir = self.path.rsplit_once('/').map_or("", |(dir, _)| dir);
        self.inode.ftype == FType3::Reg
            && is_attribute_name(last_name(&self.path))
            && SpaceVfs::hides_attribute_files(&format!("{}/{dir}", tree.path()))
    }

    /// Whether it stays in the store only, if its content begins with `head`.
    #[must_use]
    pub fn stays_in_store(&self, tree: &DiskTree, head: &[u8]) -> bool {
        self.is_decided_by_content(tree) && is_attribute_file(last_name(&self.path), head)
    }
}

fn changed(path: &str) -> SpaceError {
    SpaceError::Conflict {
        reason: format!("'{path}' has changed while it was written to the disk"),
    }
}

impl SpaceVfs {
    /// The patterns that decide which files of a workspace stay on this host.
    #[must_use]
    pub fn ignore(&self) -> SpaceIgnore {
        self.current_ignore()
    }

    /// The files of `tree` that belong on the disk, as they are at one moment, with directories
    /// before what is in them. Those that passes skip or that have no place there are not among
    /// them, and neither are those with more names in their path than a store takes back. The
    /// content of some decides whether they [stay in the store](StoredFile::stays_in_store).
    ///
    /// Fails with `Validation` for a name that would lead out of its directory. On a mount the
    /// kernel stands behind that check, and on a disk nothing does.
    pub fn files_for_disk(&self, tree: &DiskTree) -> Result<Vec<StoredFile>> {
        self.files_below(tree, "", |_| true)
    }

    /// Objects of Git, and directories of them, that came to the store from elsewhere since the
    /// repository was written to the disk. Directories come first, as in
    /// [`files_for_disk`](Self::files_for_disk). There are none if the repository is not there.
    pub fn objects_not_on_disk(&self) -> Result<Vec<StoredFile>> {
        let tree = DiskTree::Repository;
        let record = self.store.tree_record(&tree)?;
        let Some(record) = record.filter(|record| record.state == TreeState::Placed) else {
            return Ok(Vec::new());
        };
        let is_noted = |on_disk: OnDisk| on_disk.placement == record.placement;
        self.files_below(&tree, OBJECTS, |inode| !inode.on_disk.is_some_and(is_noted))
    }

    /// The files of `tree` below its directory `below` that `is_wanted` takes.
    fn files_below(
        &self,
        tree: &DiskTree,
        below: &str,
        is_wanted: impl Fn(&StoredInode) -> bool,
    ) -> Result<Vec<StoredFile>> {
        let place = |path: &str| {
            let separator = if path.is_empty() { "" } else { "/" };
            format!("{}{separator}{path}", tree.path())
        };
        let (root, view) = {
            let _guard = self.lock_metadata();
            (self.lookup_rel_path(&place(below))?, self.store.view()?)
        };
        let mut files = Vec::new();
        let Some(root) = root else {
            return Ok(files);
        };
        let ignore = self.current_ignore();
        let rules = match tree {
            DiskTree::Repository => TreeRules::Repository,
            DiskTree::Workspace(_) => TreeRules::Workspace(&ignore),
        };
        let depth = place(below).split('/').count();
        let prefix = if below.is_empty() {
            String::new()
        } else {
            format!("{below}/")
        };
        let mut waiting = vec![(root, prefix, depth)];
        while let Some((dir, prefix, depth)) = waiting.pop() {
            assert!(depth <= PATH_DEPTH_MAX);
            for (name, ino) in view.dirents(dir)? {
                let path = format!("{prefix}{name}");
                if validate_entry_name(&name).is_err() {
                    return Err(SpaceError::Validation {
                        reason: format!("the Space has the impossible name {:?}", place(&path)),
                    });
                }
                let has_place = !matches!(rules.part(&path), Part::Foreign(_) | Part::Skipped);
                if !has_place || depth == PATH_DEPTH_MAX {
                    continue;
                }
                let inode = view.named_inode(ino)?;
                if inode.ftype == FType3::Dir {
                    waiting.push((ino, format!("{path}/"), depth + 1));
                }
                if is_wanted(&inode) {
                    files.push(StoredFile { path, inode });
                }
            }
        }
        // By name, so a directory comes before what is in it.
        files.sort_unstable_by(|a, b| a.path.cmp(&b.path));
        Ok(files)
    }

    /// The part of `file` that begins at `offset`, which is `0` or where an earlier part ended.
    /// It is empty only at the end of the file.
    ///
    /// Fails with `Conflict` if the content is another one by now, and with `NotFound` if no
    /// source has a chunk of it. `Storage` is the one error that can pass by itself.
    pub async fn read_for_disk(&self, file: &StoredFile, offset: u64) -> Result<Vec<u8>> {
        let wanted = &file.inode;
        assert!(wanted.ftype == FType3::Reg && offset <= wanted.size);
        if offset == wanted.size {
            return Ok(Vec::new());
        }
        let read = self
            .store
            .read_local(wanted.ino, offset, DISK_PIECE_BYTES)?;
        let (now, data) = read.ok_or_else(|| changed(&file.path))?;
        if (now.content_ns, now.size) != (wanted.content_ns, wanted.size) {
            return Err(changed(&file.path));
        }
        let data = match (data, &now.remote_payload) {
            (Some(data), _) => data,
            (None, Some(InodePayload::Inline { data_b64 })) if offset == 0 => B64
                .decode(data_b64)
                .map_err(|_| SpaceError::Serialization {
                    reason: format!("the content of '{}' is no base64", file.path),
                })?,
            (None, _) => self.chunk_for_disk(file, &now, offset).await?,
        };
        if data.is_empty() || offset + data.len() as u64 > wanted.size {
            return Err(SpaceError::Validation {
                reason: format!("the parts of '{}' do not make up the file", file.path),
            });
        }
        Ok(data)
    }

    async fn chunk_for_disk(
        &self,
        file: &StoredFile,
        inode: &StoredInode,
        offset: u64,
    ) -> Result<Vec<u8>> {
        let chunk = inode.placed_chunks().find(|(at, _)| *at == offset);
        let (_, digest) = chunk.ok_or_else(|| SpaceError::Validation {
            reason: format!("'{}' has no chunk at byte {offset}", file.path),
        })?;
        match self.flights().read_for_flush(&digest).await {
            Ok(Some(chunk)) => Ok(chunk.to_vec()),
            Ok(None) => Err(SpaceError::NotFound {
                key: format!("chunk {} of '{}'", digest.to_hex(), file.path),
            }),
            Err(err) => Err(match &*err {
                SpaceError::Io(_) | SpaceError::Storage { .. } => {
                    SpaceError::storage("chunks of the Space", err.to_string())
                }
                other => SpaceError::Validation {
                    reason: format!("'{}' cannot be read: {other}", file.path),
                },
            }),
        }
    }
}

#[cfg(test)]
mod tests;
