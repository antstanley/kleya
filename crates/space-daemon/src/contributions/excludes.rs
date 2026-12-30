//! Has `jj` ignore in every worktree what Git ignores there because of `repo/.git/info/exclude`.
//!
//! The mount makes the link for a new worktree. Here are those that came with a workspace of
//! another host, or were made before `kleya` knew of the link.

use super::apply::GIT_DIR;
use space_core::{
    vcs::{WORKTREE_EXCLUDE, WORKTREE_EXCLUDE_TARGET},
    Result,
};
use space_nfs::{proto::FType3, SharedChange, SpaceVfs, Staged};
use tracing::info;

const LINK_MODE: u32 = 0o777;

/// Give the worktree at `worktree` the link, unless it has something of the user at its place.
/// Returns whether it was missing.
pub(super) fn link_exclude(change: &mut SharedChange<'_>, worktree: &str) -> Result<bool> {
    assert!(worktree.starts_with(GIT_DIR));
    let path = format!("{worktree}/{WORKTREE_EXCLUDE}");
    if change.exists(&path)? || change.obstacle(&path)?.is_some() {
        return Ok(false);
    }
    let link = Staged::symlink(LINK_MODE, WORKTREE_EXCLUDE_TARGET.to_owned())?;
    change.put(&path, link)?;
    Ok(true)
}

/// Do so for every worktree of this host. It is no edit of a workspace.
pub fn link_excludes(vfs: &SpaceVfs) -> Result<()> {
    let linked = vfs.change_shared(|change| {
        let dir = format!("{GIT_DIR}/worktrees");
        let mut linked = 0;
        for name in change.names(&dir)? {
            let worktree = format!("{dir}/{name}");
            let inode = change.inode(&worktree)?;
            // Beside them can be attribute files of macOS.
            if inode.is_some_and(|inode| inode.ftype == FType3::Dir) {
                linked += usize::from(link_exclude(change, &worktree)?);
            }
        }
        Ok((linked > 0).then_some(linked))
    });
    if let Some(linked) = linked? {
        info!(linked, "jj ignores what Git ignores in these worktrees too");
    }
    Ok(())
}
