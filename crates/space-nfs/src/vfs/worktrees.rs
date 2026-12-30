//! What a new worktree of the repository has from the beginning.
//!
//! `jj` looks for `info/exclude` only in the directory of the worktree that its repository points
//! to, and Git only in the repository itself. A link there gives both the same patterns. It is
//! made in the transaction of the `MKDIR3` of `git worktree add`, so that no command of `jj` can
//! come before it.

use super::{ParentMap, SpaceVfs};
use crate::{
    names::LINK_MODE,
    proto::FType3,
    storage::{StoreTx, StoredInode},
};
use space_core::{
    vcs::{WORKTREE_EXCLUDE, WORKTREE_EXCLUDE_TARGET},
    Result,
};
use std::collections::BTreeMap;

const DIR_MODE: u32 = 0o755;

/// Whether `rel_path` is that of the directory of a worktree.
pub(super) fn is_worktree(rel_path: &str) -> bool {
    let name = rel_path.strip_prefix("repo/.git/worktrees/");
    name.is_some_and(|name| !name.is_empty() && !name.contains('/'))
}

impl SpaceVfs {
    /// Make the link to `info/exclude` of the repository for the new directory `worktree`. Returns
    /// the entries of that directory, and adds the new objects to `places`.
    pub(super) fn add_exclude(
        &self,
        tx: &mut StoreTx<'_>,
        worktree: &StoredInode,
        places: &mut ParentMap,
    ) -> Result<BTreeMap<String, u64>> {
        assert_eq!(worktree.ftype, FType3::Dir);
        // The link of its parent, its own, and the one of `info`.
        assert_eq!(worktree.nlink, 3);
        let now = worktree.ctime_ns;
        let (dir, name) = WORKTREE_EXCLUDE.split_once('/').unwrap_or_default();
        let info = self.new_inode(tx.alloc_ino()?, FType3::Dir, DIR_MODE, now);
        let mut link = self.new_inode(tx.alloc_ino()?, FType3::Lnk, LINK_MODE, now);
        link.size = WORKTREE_EXCLUDE_TARGET.len() as u64;
        link.symlink_target = Some(WORKTREE_EXCLUDE_TARGET.to_owned());
        tx.put_inode(&link)?;
        tx.put_inode(&info)?;
        tx.put_dirents(info.ino, &BTreeMap::from([(name.to_owned(), link.ino)]))?;
        places.insert(info.ino, (worktree.ino, dir.to_owned()));
        places.insert(link.ino, (info.ino, name.to_owned()));
        Ok(BTreeMap::from([(dir.to_owned(), info.ino)]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        flights::{ColdReadPolicy, OfflineChunkHydrator},
        proto::{NfsStat3, SAttr3},
        storage::EncryptedLocalStore,
    };
    use space_core::model::{SpaceName, WorkspaceName};
    use std::{path::Path, sync::Arc};

    fn open(dir: &Path) -> SpaceVfs {
        let store = EncryptedLocalStore::open(dir, [7; 32], 1 << 20).unwrap();
        let hydrator = Arc::new(OfflineChunkHydrator);
        let space = SpaceName::new("work").unwrap();
        SpaceVfs::new(space, Arc::new(store), hydrator, ColdReadPolicy::default()).unwrap()
    }

    fn ino(vfs: &SpaceVfs, path: &str) -> u64 {
        vfs.lookup_rel_path(path).unwrap().unwrap()
    }

    #[test]
    fn only_a_directory_directly_in_worktrees_is_a_worktree() {
        assert!(is_worktree("repo/.git/worktrees/dev"));
        for path in [
            "repo/.git/worktrees",
            "repo/.git/worktrees/",
            "repo/.git/worktrees/dev/info",
            "ws/dev/.git/worktrees/dev",
            "repo/.git/refs",
        ] {
            assert!(!is_worktree(path), "{path}");
        }
    }

    #[tokio::test]
    async fn a_new_worktree_has_the_link_and_is_no_edit() {
        let dir = tempfile::tempdir().unwrap();
        let vfs = open(dir.path());
        let dev = WorkspaceName::new("dev").unwrap();
        vfs.activate_workspace_lease(&dev).unwrap();
        let worktrees = ino(&vfs, "repo/.git/worktrees");
        let made = vfs.mkdir(worktrees, "dev", SAttr3::default()).unwrap();
        assert_eq!(made.attr.nlink, 3);

        let (info, attributes, _) = vfs.lookup(made.ino, "info").unwrap();
        assert_eq!((attributes.ftype, attributes.nlink), (FType3::Dir, 2));
        let (link, attributes, _) = vfs.lookup(info, "exclude").unwrap();
        assert_eq!(attributes.ftype, FType3::Lnk);
        assert_eq!(attributes.size, WORKTREE_EXCLUDE_TARGET.len() as u64);
        assert_eq!(vfs.readlink(link).unwrap().0, WORKTREE_EXCLUDE_TARGET);
        assert!(vfs.store.edits().unwrap().unpublished().is_empty());
        assert!(!vfs.is_edited_since_capture(&dev).unwrap());

        // Its names are known, so whoever has no lease cannot change it.
        vfs.release_workspace_lease(&dev);
        let refused = vfs.remove(info, "exclude").await.unwrap_err().0;
        assert_eq!(refused, NfsStat3::RoFs);
        vfs.activate_workspace_lease(&dev).unwrap();

        // Git deletes one entry after the other.
        let full = vfs.rmdir(worktrees, "dev").unwrap_err().0;
        assert_eq!(full, NfsStat3::NotEmpty);
        vfs.remove(info, "exclude").await.unwrap();
        vfs.rmdir(made.ino, "info").unwrap();
        vfs.rmdir(worktrees, "dev").unwrap();
        for ino in [link, info, made.ino] {
            assert!(vfs.store.get_inode(ino).unwrap().is_none());
        }
    }

    /// Whether a directory may be there at all is known only when its transaction is to be stored.
    #[test]
    fn a_directory_that_is_refused_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let vfs = open(dir.path());
        let dev = WorkspaceName::new("dev").unwrap();
        vfs.activate_workspace_lease(&dev).unwrap();
        let worktrees = ino(&vfs, "repo/.git/worktrees");
        let places = || vfs.parent_map.read().unwrap().clone();
        let before = (places(), vfs.getattr(worktrees).unwrap());
        for name in ["._dev", "other"] {
            let refused = vfs.mkdir(worktrees, name, SAttr3::default());
            assert_eq!(refused.unwrap_err().0, NfsStat3::RoFs, "{name}");
            assert_eq!((places(), vfs.getattr(worktrees).unwrap()), before);
            assert_eq!(vfs.lookup(worktrees, name).unwrap_err().0, NfsStat3::NoEnt);
        }
        vfs.mkdir(worktrees, "dev", SAttr3::default()).unwrap();
        let link = ino(&vfs, "repo/.git/worktrees/dev/info/exclude");
        assert_eq!(vfs.readlink(link).unwrap().0, WORKTREE_EXCLUDE_TARGET);
        assert_eq!(places().len(), before.0.len() + 3);
    }

    #[test]
    fn other_new_directories_are_empty() {
        let dir = tempfile::tempdir().unwrap();
        let vfs = open(dir.path());
        let dev = WorkspaceName::new("dev").unwrap();
        vfs.activate_workspace_lease(&dev).unwrap();
        let worktrees = ino(&vfs, "repo/.git/worktrees");
        let worktree = vfs.mkdir(worktrees, "dev", SAttr3::default()).unwrap().ino;
        for (parent, name) in [(worktree, "logs"), (ino(&vfs, "shared"), "dev")] {
            let made = vfs.mkdir(parent, name, SAttr3::default()).unwrap();
            assert_eq!(made.attr.nlink, 2, "{name}");
            assert!(vfs.store.get_dirents(made.ino).unwrap().is_empty());
        }
    }
}
