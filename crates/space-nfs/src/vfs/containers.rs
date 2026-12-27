//! The directories that hold the parts of a Space. Nobody can create, rename or remove anything in
//! most of them, but they belong to the owner of the mount like any other directory.

use super::{SpaceVfs, Touched};
use crate::{proto::NfsStat3, storage::ROOT_INO};
use space_core::{attribute_files::is_attribute_name, Result as SpaceResult, SpaceError};
use std::io::ErrorKind;

/// The directories in which nobody can create anything but attribute files of macOS.
const CLOSED: [&str; 4] = ["", "ws", "repo", "repo/.git/worktrees"];

/// Whether `rel_path` is the name of an attribute file beside a part of the Space, such as
/// `ws/._dev`.
///
/// macOS sets attributes on the directory that `cp -R` copies into, and `cp` fails if it cannot.
/// The files stay on this host and are part of nothing.
pub(super) fn is_beside_containers(rel_path: &str) -> bool {
    let (dir, name) = rel_path.rsplit_once('/').unwrap_or(("", rel_path));
    CLOSED.contains(&dir) && is_attribute_name(name)
}

/// Refuse a change that leaves anything but an attribute file, or the empty file that it is at
/// first, at a name for which [`is_beside_containers`] holds. No other host would get it.
pub(super) fn check_beside_containers(
    rel_paths: &[impl AsRef<str>],
    touched: Touched,
) -> SpaceResult<()> {
    let is_other = touched == Touched::Other;
    if is_other
        && rel_paths
            .iter()
            .any(|path| is_beside_containers(path.as_ref()))
    {
        return Err(SpaceError::Io(ErrorKind::ReadOnlyFilesystem.into()));
    }
    Ok(())
}

/// Whether `err` is that of [`check_beside_containers`]. If the disk below the store can only be
/// read, the error has the same kind, but comes from the system.
pub(super) fn is_refusal(err: &SpaceError) -> bool {
    matches!(err, SpaceError::Io(err)
        if err.kind() == ErrorKind::ReadOnlyFilesystem && err.raw_os_error().is_none())
}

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
        vfs::change_failed,
    };
    use space_core::model::SpaceName;
    use std::{path::Path, sync::Arc};

    const NEW: CreateHow3 = CreateHow3::Unchecked(SAttr3 {
        mode: None,
        uid: None,
        gid: None,
        size: None,
        atime: None,
        mtime: None,
    });
    const ATTRIBUTES: [u8; 8] = [0, 5, 0x16, 7, 0, 2, 0, 0];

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
            for name in ["file", "._", ".file"] {
                let refused = vfs.create(ino, name, NEW).await.unwrap_err().0;
                assert_eq!(refused, status, "{path}/{name}");
            }
        }
    }

    /// What macOS does to set an attribute on a directory, and to remove it.
    #[tokio::test]
    async fn attributes_can_be_set_on_the_parts_of_a_space() {
        let dir = tempfile::tempdir().unwrap();
        let vfs = open(dir.path());
        for (path, name) in [
            ("", "._artifacts"),
            ("ws", "._dev"),
            ("repo", "._.git"),
            ("repo/.git/worktrees", "._dev"),
        ] {
            let directory = ino(&vfs, path);
            let file = vfs.create(directory, name, NEW).await.unwrap().ino;
            vfs.write(file, 0, &ATTRIBUTES).await.unwrap();
            vfs.setattr(file, mode_and_mtime(), None).await.unwrap();
            assert_eq!(vfs.lookup(directory, name).unwrap().0, file, "{path}");
            assert_eq!(vfs.read(file, 0, 100).await.unwrap().data, ATTRIBUTES);
            vfs.remove(directory, name).await.unwrap();
            assert_eq!(vfs.lookup(directory, name).unwrap_err().0, NfsStat3::NoEnt);
        }
        assert!(vfs.store.edits().unwrap().unpublished().is_empty());
        assert_eq!(vfs.repository_changes(), 0);
    }

    #[tokio::test]
    async fn nothing_of_the_user_can_be_beside_the_parts_of_a_space() {
        let dir = tempfile::tempdir().unwrap();
        let vfs = open(dir.path());
        let shared = ino(&vfs, "shared");
        let own = vfs.create(shared, "own", NEW).await.unwrap().ino;
        for path in ["", "ws", "repo", "repo/.git/worktrees"] {
            let directory = ino(&vfs, path);
            let file = vfs.create(directory, "._dev", NEW).await.unwrap().ino;
            let refused = vfs.write(file, 0, b"mine").await.unwrap_err().0;
            assert_eq!(refused, NfsStat3::RoFs, "{path}");
            assert_eq!(vfs.getattr(file).unwrap().size, 0, "{path}");
            vfs.write(file, 0, &ATTRIBUTES).await.unwrap();
            let refused = vfs.write(file, 0, b"mine").await.unwrap_err().0;
            assert_eq!(refused, NfsStat3::RoFs, "{path}");
            assert_eq!(vfs.read(file, 0, 100).await.unwrap().data, ATTRIBUTES);

            let made = vfs.mkdir(directory, "._new", SAttr3::default());
            assert_eq!(made.unwrap_err().0, NfsStat3::RoFs, "{path}");
            let made = vfs.symlink(directory, "._new", "dev", SAttr3::default());
            assert_eq!(made.unwrap_err().0, NfsStat3::RoFs, "{path}");
            vfs.write(own, 0, b"mine").await.unwrap();
            let moved = vfs.rename(shared, "own", directory, "._new");
            assert_eq!(moved.unwrap_err().0, NfsStat3::RoFs, "{path}");
            assert_eq!(
                vfs.lookup(directory, "._new").unwrap_err().0,
                NfsStat3::NoEnt
            );
            assert_eq!(ino(&vfs, "shared/own"), own, "{path}");
        }
    }

    /// Otherwise a client would take a disk that has failed for a place that is closed to it.
    #[test]
    fn a_read_only_disk_below_the_store_is_an_error_of_the_store() {
        let of_the_disk = std::io::Error::from_raw_os_error(nix::libc::EROFS);
        assert_eq!(of_the_disk.kind(), ErrorKind::ReadOnlyFilesystem);
        assert_eq!(change_failed(&SpaceError::Io(of_the_disk)), NfsStat3::Io);
        let refused = check_beside_containers(&["ws/._dev"], Touched::Other).unwrap_err();
        assert_eq!(change_failed(&refused), NfsStat3::RoFs);
    }

    #[test]
    fn only_attribute_files_directly_in_a_closed_directory_are_beside_containers() {
        for path in [
            "._ws",
            "ws/._dev",
            "repo/._.git",
            "repo/.git/worktrees/._dev",
        ] {
            assert!(is_beside_containers(path), "{path}");
        }
        for path in [
            "",
            "ws",
            "ws/dev",
            "ws/._",
            "ws/dev/._a",
            "shared/._a",
            "repo/.git/._a",
        ] {
            assert!(!is_beside_containers(path), "{path}");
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
