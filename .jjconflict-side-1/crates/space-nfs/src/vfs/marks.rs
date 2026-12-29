//! Which changes by clients exist on this host only, and what a snapshot has covered of them.

use super::{
    attribute_files::last_name,
    containers::{check_beside_containers, is_beside_containers},
    SpaceVfs,
};
use crate::{
    proto::FType3,
    stability::{note_touched, Touched},
    storage::{EditMark, EditState, StoreTx, StoredInode},
};
use space_core::{
    model::{UnpublishedArea, WorkspaceName},
    shared::{classify_repo_path, RefClass, RefName, RepoPath},
    slices::{route_path, SliceRoute, SpaceIgnore},
    Result, SpaceError,
};
use std::{
    collections::BTreeSet,
    sync::{atomic::Ordering, MutexGuard, PoisonError},
};

/// Files of a workspace whose content is in no confirmed snapshot.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UnflushedContent {
    /// Number of files. One with several names counts once.
    pub files: u64,
    /// Their total size.
    pub bytes: u64,
}

/// What a change at a path has to mark. Virtual and read-only paths, and what stays on this host
/// by design, mark nothing.
fn edit_mark(rel_path: &str, ignore: &SpaceIgnore) -> Option<EditMark> {
    let (top, rest) = rel_path.split_once('/').unwrap_or((rel_path, ""));
    match top {
        "repo" => repo_mark(rest),
        "artifacts" => Some(EditMark::Area(UnpublishedArea::Artifacts)),
        "shared" => Some(EditMark::Area(UnpublishedArea::Shared)),
        "ws" => match route_path(rel_path, ignore) {
            SliceRoute::LeasedWorkspace(workspace) => Some(EditMark::Workspace(workspace)),
            _ => None,
        },
        _ => None,
    }
}

/// What a change at a path below `repo/` has to mark.
fn repo_mark(path: &str) -> Option<EditMark> {
    let area = Some(EditMark::Area(UnpublishedArea::Repo));
    match classify_repo_path(path) {
        RepoPath::Worktree { workspace, .. } => Some(EditMark::Workspace(workspace)),
        RepoPath::Pointer => None,
        RepoPath::HostLocal => {
            // A ref that stays here, like a stash, is work that exists nowhere else.
            let name = path.strip_prefix(".git/").map(RefName::new);
            let name = name.and_then(Result::ok);
            let is_own = name.is_some_and(|name| name.class() != RefClass::Managed);
            area.filter(|_| is_own)
        }
        _ => area,
    }
}

/// Whether a path is one of the repository that is no object, so that it can matter for refs.
fn is_repository_state(rel_path: &str) -> bool {
    let path = rel_path.strip_prefix("repo/").map(classify_repo_path);
    !is_beside_containers(rel_path)
        && path
            .is_some_and(|path| !matches!(path, RepoPath::GitObject(_) | RepoPath::GitPack { .. }))
}

impl SpaceVfs {
    pub(super) fn no_mutation(&self) -> Result<MutexGuard<'_, ()>> {
        self.meta_lock
            .lock()
            .map_err(|_| SpaceError::Io(std::io::Error::other("meta_lock poisoned")))
    }

    pub(super) fn current_ignore(&self) -> SpaceIgnore {
        let ignore = self.ignore.read();
        ignore.unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Use the patterns that decide which files of a workspace its snapshots contain.
    pub fn set_ignore(&self, ignore: SpaceIgnore) {
        let mut current = self.ignore.write().unwrap_or_else(PoisonError::into_inner);
        *current = ignore;
    }

    /// Commit what a client has changed at `rel_paths`, together with the marks that say so.
    ///
    /// The change is not durable yet. The server waits for that before it answers, if the client
    /// has to be told so, and holds no lock meanwhile. A change that touched only attribute files
    /// of macOS is no edit, and marks nothing.
    pub(super) fn commit_edit(
        &self,
        mut tx: StoreTx<'_>,
        rel_paths: &[impl AsRef<str>],
        touched: Touched,
    ) -> Result<()> {
        assert!(!rel_paths.is_empty() && touched != Touched::Nothing);
        check_beside_containers(rel_paths, touched)?;
        if touched == Touched::Attributes {
            tx.commit_unsynced()?;
            note_touched(touched);
            return Ok(());
        }
        let ignore = self.current_ignore();
        let marks: BTreeSet<EditMark> = rel_paths
            .iter()
            .filter(|path| !is_beside_containers(path.as_ref()))
            .filter(|path| !self.is_foreign_pack(path.as_ref()))
            .filter_map(|path| edit_mark(path.as_ref(), &ignore))
            .filter(|mark| self.is_made_here(mark))
            .collect();
        if !marks.is_empty() {
            tx.update_edits(|edits| {
                // Every mark has to be set, whether or not one before it was new.
                marks.iter().filter(|mark| edits.mark(mark)).count() > 0
            })?;
        }
        tx.commit_unsynced()?;
        note_touched(touched);
        self.edit_clock.note(&marks);
        if rel_paths
            .iter()
            .any(|path| is_repository_state(path.as_ref()))
        {
            self.repository_changes.fetch_add(1, Ordering::Release);
        }
        Ok(())
    }

    /// Number of changes that clients have made to refs, worktrees and the rest of the repository
    /// but its objects since the store was opened.
    pub fn repository_changes(&self) -> u64 {
        self.repository_changes.load(Ordering::Acquire)
    }

    /// Whether a mark is to be set at all. Git tidies the worktrees of workspaces that other hosts
    /// hold, and this one has nothing to store of them.
    fn is_made_here(&self, mark: &EditMark) -> bool {
        match mark {
            EditMark::Workspace(workspace) => {
                let held = self.active_leases.read();
                held.unwrap_or_else(PoisonError::into_inner)
                    .contains(workspace)
            }
            EditMark::Area(_) => true,
        }
    }

    /// Whether a path is that of a Git pack which the daemon has taken from another host.
    pub(super) fn is_foreign_pack(&self, rel_path: &str) -> bool {
        let path = rel_path.strip_prefix("repo/").map(classify_repo_path);
        matches!(path, Some(RepoPath::GitPack { id, .. }) if self.is_expected_pack(&id))
    }

    /// Count the content of a file or tree as changed if it was renamed into a workspace from
    /// where its snapshots did not contain it, or was left out of them as an attribute file.
    pub(super) fn note_moved_content(
        &self,
        tx: &mut StoreTx<'_>,
        moved: &StoredInode,
        from_rel: &str,
        to_rel: &str,
    ) -> Result<()> {
        let ignore = self.current_ignore();
        let to = edit_mark(to_rel, &ignore);
        let is_new_there = matches!(to, Some(EditMark::Workspace(_)));
        let was_left_out = tx.is_attribute_file(last_name(from_rel), moved)?
            && !tx.is_attribute_file(last_name(to_rel), moved)?;
        if !is_new_there || (to == edit_mark(from_rel, &ignore) && !was_left_out) {
            return Ok(());
        }
        let mut waiting = vec![moved.clone()];
        while let Some(mut inode) = waiting.pop() {
            match inode.ftype {
                FType3::Dir => {
                    for child in tx.dirents(inode.ino)?.into_values() {
                        waiting.extend(tx.inode(child)?);
                    }
                }
                // A file with hard links is met once for each of its names.
                FType3::Reg if inode.has_extents && inode.content_ns != moved.ctime_ns => {
                    inode.change_content(moved.ctime_ns);
                    tx.put_inode(&inode)?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// Whether `workspace` was edited after its last snapshot was begun.
    pub fn is_edited_since_capture(&self, workspace: &WorkspaceName) -> Result<bool> {
        Ok(self.store.edits()?.state(workspace) == EditState::Edited)
    }

    /// Count the files of `workspace` whose content is in no confirmed snapshot.
    pub fn unflushed_content(&self, workspace: &WorkspaceName) -> Result<UnflushedContent> {
        let stored_until = self.store.edits()?.stored_until_ns(workspace);
        let ignore = self.current_ignore();
        let mut found = UnflushedContent::default();
        let mut counted = BTreeSet::new();
        let root = format!("ws/{workspace}");
        let mut waiting: Vec<(u64, String)> = self
            .lookup_rel_path(&root)?
            .map(|ino| (ino, root))
            .into_iter()
            .collect();
        while let Some((ino, path)) = waiting.pop() {
            let is_scratch = matches!(route_path(&path, &ignore), SliceRoute::LocalScratch(_));
            let Some(inode) = self.store.get_inode(ino)?.filter(|_| !is_scratch) else {
                continue;
            };
            if inode.ftype == FType3::Dir {
                let children = self.store.get_dirents(ino)?.into_iter();
                waiting.extend(children.map(|(name, child)| (child, format!("{path}/{name}"))));
            } else if inode.has_extents
                && inode.remote_payload.is_none()
                && inode.content_ns > stored_until
                && !self.store.is_attribute_file(last_name(&path), ino)
                && counted.insert(ino)
            {
                found.files += 1;
                found.bytes = found.bytes.saturating_add(inode.size);
            }
        }
        Ok(found)
    }
}

#[cfg(test)]
mod tests;
