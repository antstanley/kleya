//! The directories that hold the parts of a Space. Nobody can create, rename or remove anything in
//! most of them, but they belong to the owner of the mount like any other directory.

use super::SpaceVfs;
use crate::{proto::NfsStat3, storage::ROOT_INO};

impl SpaceVfs {
    /// Whether an object is one of these directories. `names` are all its names.
    pub(super) fn is_container(ino: u64, names: &[String]) -> bool {
        assert_ne!(names, [""; 0]);
        // An object without a path has an empty one as well.
        ino == ROOT_INO
            || matches!(
                names[0].as_str(),
                "repo" | "ws" | "repo/.git" | "repo/.git/worktrees" | "repo/.jj" | "repo/.jj/repo"
            )
    }

    /// Whether the mode and the times of an object may be set.
    ///
    /// `cp` sets those of the directory that it copies into, even to what they are, and fails if
    /// it cannot. Those of a container stay on this host and decide nothing.
    pub(super) fn check_attributes_allowed(
        &self,
        ino: u64,
        names: &[String],
    ) -> Result<(), NfsStat3> {
        if Self::is_container(ino, names) {
            return Ok(());
        }
        self.check_change_allowed(names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        flights::{ColdReadPolicy, OfflineChunkHydrator},
        proto::{access3, CreateHow3, NfsTime3, SAttr3},
        storage::EncryptedLocalStore,
    };
    use space_core::model::SpaceName;
    use std::{path::Path, sync::Arc};

    const CONTAINERS: [&str; 6] = [
        "",
        "ws",
        "repo",
        "repo/.git",
        "repo/.git/worktrees",
        "repo/.jj",
    ];

    fn open(dir: &Path) -> SpaceVfs {
        let store = EncryptedLocalStore::open(dir, [7; 32], 1 << 20).unwrap();
        let hydrator = Arc::new(OfflineChunkHydrator);
        let space = SpaceName::new("work").unwrap();
        SpaceVfs::new(space, Arc::new(store), hydrator, ColdReadPolicy::default()).unwrap()
    }

    fn ino(vfs: &SpaceVfs, path: &str) -> u64 {
        vfs.lookup_rel_path(path).unwrap().unwrap()
    }

    fn mode_and_mtime() -> SAttr3 {
        SAttr3 {
            mode: Some(0o700),
            mtime: Some(Some(NfsTime3::from_nanos(5_000_000_000))),
            ..SAttr3::default()
        }
    }

    #[tokio::test]
    async fn mode_and_times_of_a_container_can_be_set_and_are_no_edit() {
        let dir = tempfile::tempdir().unwrap();
        let vfs = open(dir.path());
        for path in CONTAINERS {
            let ino = ino(&vfs, path);
            let set = vfs.setattr(ino, mode_and_mtime(), None).await;
            assert!(set.is_ok(), "{path}: {set:?}");
            let attributes = vfs.getattr(ino).unwrap();
            assert_eq!(attributes.mode, 0o700, "{path}");
            assert_eq!(attributes.mtime, NfsTime3::from_nanos(5_000_000_000));
            // The mode decides nothing.
            let (allowed, _) = vfs.access(ino, access3::ALL_RW).unwrap();
            assert_eq!(allowed, access3::ALL_RW, "{path}");
        }
        assert!(vfs.store.edits().unwrap().unpublished().is_empty());
    }

    #[tokio::test]
    async fn owner_and_size_of_a_container_cannot_be_set() {
        let dir = tempfile::tempdir().unwrap();
        let vfs = open(dir.path());
        for path in CONTAINERS {
            let ino = ino(&vfs, path);
            let before = vfs.getattr(ino).unwrap();
            let owner = SAttr3 {
                uid: Some(before.uid + 1),
                ..mode_and_mtime()
            };
            let refused = vfs.setattr(ino, owner, None).await.unwrap_err().0;
            assert_eq!(refused, NfsStat3::Perm, "{path}");
            let size = SAttr3 {
                size: Some(0),
                ..mode_and_mtime()
            };
            let refused = vfs.setattr(ino, size, None).await.unwrap_err().0;
            assert_eq!(refused, NfsStat3::Inval, "{path}");
            assert_eq!(vfs.getattr(ino).unwrap().mode, before.mode, "{path}");
        }
    }

    #[tokio::test]
    async fn nothing_can_be_created_in_the_root_ws_and_repo() {
        let dir = tempfile::tempdir().unwrap();
        let vfs = open(dir.path());
        for (path, status) in [
            ("", NfsStat3::RoFs),
            ("ws", NfsStat3::RoFs),
            ("repo", NfsStat3::Acces),
        ] {
            let ino = ino(&vfs, path);
            for name in ["file", "._file"] {
                let how = CreateHow3::Unchecked(SAttr3::default());
                let refused = vfs.create(ino, name, how).await.unwrap_err().0;
                assert_eq!(refused, status, "{path}/{name}");
            }
        }
    }

    #[test]
    fn an_object_without_a_path_is_no_container() {
        let names = |name: &str| [name.to_owned()];
        assert!(SpaceVfs::is_container(ROOT_INO, &names("")));
        assert!(!SpaceVfs::is_container(ROOT_INO + 1, &names("")));
        for path in ["artifacts/.ws", "ws/.quarantine", "repo/.git/kleya-space"] {
            assert!(!SpaceVfs::is_container(ROOT_INO + 1, &names(path)));
        }
    }
}
