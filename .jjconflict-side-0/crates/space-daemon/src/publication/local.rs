//! What this host has of the shared data at the moment of a capture.

use crate::{
    attribute_files::AttributeFiles,
    contributions::repository::{find, RepoFiles, Repository, SmallFiles},
};
use space_core::{
    limits::{MODE_MASK, SHARED_DEPTH_MAX},
    model::{InodePayload, SharedSlice, WorkspaceName},
    shared::{HeldRefs, SharedEntry},
    Result, SpaceError,
};
use space_nfs::{
    proto::FType3,
    storage::{StoreView, StoredInode},
    SpaceVfs,
};
use std::collections::{BTreeMap, BTreeSet};

/// The directory of the mount that a slice holds as users left it. Paths are relative to it.
#[derive(Debug, Default)]
pub(super) struct LocalArea {
    /// Directories and symbolic links.
    pub(super) entries: BTreeMap<String, SharedEntry>,
    /// Files, whose content may not be known yet.
    pub(super) files: RepoFiles,
    /// Paths that cannot be shared.
    pub(super) left_out: BTreeSet<String>,
    /// How snapshots have the content of attribute files of macOS, if one does. An earlier version
    /// has stored them.
    pub(super) attributes: BTreeMap<String, InodePayload>,
}

/// Everything that is read of a capture.
#[derive(Default)]
pub struct LocalShared {
    pub(super) repository: Repository,
    /// `artifacts/`.
    pub(super) artifacts: LocalArea,
    /// `shared/` without the claims.
    pub(super) shared: LocalArea,
    /// Branches that are in use in a workspace of this host.
    pub(super) held: HeldRefs,
    /// Why Git cannot be asked about the repository, which has nothing of this host.
    pub(super) git_error: Option<String>,
}

/// How a snapshot has the content of a file, if that is known.
pub(super) fn payload_of(inode: &StoredInode) -> Option<InodePayload> {
    let is_empty = inode.ftype == FType3::Reg && inode.size == 0;
    let empty = is_empty.then(|| InodePayload::Inline {
        data_b64: String::new(),
    });
    inode.remote_payload.clone().or(empty)
}

/// The entry of a file whose content is stored as `payload`.
pub(super) fn entry_of(inode: &StoredInode, payload: InodePayload) -> SharedEntry {
    SharedEntry::File {
        payload,
        mode: inode.mode & MODE_MASK,
        size: inode.size,
        mtime_ns: inode.mtime_ns,
    }
}

/// Whether a file in the area of `slice` stays on this host. That is an artifact that was written
/// directly to its path, because nobody can tell when it is complete.
pub(super) fn stays_here(slice: SharedSlice, inode: &StoredInode) -> bool {
    slice == SharedSlice::UnionCas && inode.ftype == FType3::Reg && !inode.artifact_published
}

impl LocalArea {
    /// Read it without the attribute files of macOS, which no other host gets.
    pub(super) fn read(vfs: &SpaceVfs, view: &StoreView, slice: SharedSlice) -> Result<Self> {
        let mut area = Self::default();
        let attribute_files = AttributeFiles::new(vfs, view);
        // No program can remove it. An empty area would delete what all hosts have in it.
        let root = find(view, slice.area())?.filter(|root| root.ftype == FType3::Dir);
        let root = root.ok_or_else(|| SpaceError::NotFound {
            key: format!("'{}' of the local store", slice.area()),
        })?;
        // The root directory of a listing is one level, and the area another.
        let mut open: Vec<(u64, String, usize)> = vec![(root.ino, String::new(), 2)];
        while let Some((dir, prefix, depth)) = open.pop() {
            let entries = view.dirents(dir)?;
            attribute_files.prefetch(&entries)?;
            for (name, ino) in entries {
                let path = format!("{prefix}{name}");
                if slice.leaves_out(&path) {
                    continue;
                }
                let inode = view.named_inode(ino)?;
                if attribute_files.has(&name, &inode)? {
                    area.attributes
                        .extend(payload_of(&inode).map(|payload| (path, payload)));
                    continue;
                }
                match inode.ftype {
                    FType3::Dir if depth >= SHARED_DEPTH_MAX => {
                        area.left_out.insert(format!("{}/{path}", slice.area()));
                    }
                    FType3::Dir => {
                        let mode = inode.mode & MODE_MASK;
                        open.push((ino, format!("{path}/"), depth + 1));
                        area.entries.insert(path, SharedEntry::Dir { mode });
                    }
                    FType3::Lnk => {
                        let target = inode.symlink_target.clone().unwrap_or_default();
                        let payload = InodePayload::Symlink { target };
                        area.entries.insert(path, entry_of(&inode, payload));
                    }
                    FType3::Reg if stays_here(slice, &inode) => {
                        area.left_out.insert(format!("{}/{path}", slice.area()));
                    }
                    FType3::Reg => {
                        area.files.insert(path, inode);
                    }
                }
            }
        }
        Ok(area)
    }

    /// Every entry whose content is known, and the paths of the other files.
    pub(super) fn known(&self) -> (BTreeMap<String, SharedEntry>, BTreeSet<String>) {
        let (mut known, mut unknown) = (self.entries.clone(), BTreeSet::new());
        for (path, inode) in &self.files {
            match payload_of(inode) {
                Some(payload) => {
                    known.insert(path.clone(), entry_of(inode, payload));
                }
                None => {
                    unknown.insert(path.clone());
                }
            }
        }
        assert_eq!(
            known.len() + unknown.len(),
            self.entries.len() + self.files.len()
        );
        (known, unknown)
    }
}

impl LocalShared {
    /// Read the shared areas. `workspaces` are those of this host.
    pub fn read(
        vfs: &SpaceVfs,
        view: &StoreView,
        workspaces: &BTreeSet<WorkspaceName>,
    ) -> Result<Self> {
        let mut held = HeldRefs::default();
        let small = SmallFiles { vfs, view };
        for workspace in workspaces {
            for file in HeldRefs::FILES {
                let path = format!(".git/worktrees/{workspace}/{file}");
                if let Some(inode) = find(view, &format!("repo/{path}"))? {
                    held.read(file, &small.read(&path, &inode)?);
                }
            }
        }
        Ok(Self {
            repository: Repository::read(vfs, view, None, false)?,
            artifacts: LocalArea::read(vfs, view, SharedSlice::UnionCas)?,
            shared: LocalArea::read(vfs, view, SharedSlice::Coord)?,
            held,
            git_error: None,
        })
    }

    /// Whether there is nothing that the store could need.
    pub(super) fn is_empty(&self) -> bool {
        let is_empty = |area: &LocalArea| area.entries.is_empty() && area.files.is_empty();
        self.repository.is_unused() && is_empty(&self.artifacts) && is_empty(&self.shared)
    }
}
