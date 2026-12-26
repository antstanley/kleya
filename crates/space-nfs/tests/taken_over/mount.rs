//! The calls that the kernel makes for a program on a mount.

use super::Op;
use space_nfs::{
    proto::{CreateHow3, NfsTime3, SAttr3},
    SpaceVfs,
};

pub struct Mount(SpaceVfs);

fn with_mode(mode: u32) -> SAttr3 {
    SAttr3 {
        mode: Some(mode),
        ..SAttr3::default()
    }
}

fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap()
}

impl Mount {
    pub async fn new(vfs: SpaceVfs) -> Self {
        let mount = Self(vfs);
        for path in super::disk::DIRS {
            if mount.ino(path).is_none() {
                assert!(mount.mkdir(path), "{path}");
            }
        }
        assert!(mount.apply(&super::disk::head(), 0).await);
        mount
    }

    pub const fn vfs(&self) -> &SpaceVfs {
        &self.0
    }

    fn ino(&self, path: &str) -> Option<u64> {
        self.0.lookup_rel_path(path).unwrap()
    }

    fn is_dir(&self, path: &str) -> bool {
        let inode = self
            .ino(path)
            .and_then(|ino| self.0.store().get_inode(ino).unwrap());
        inode.is_some_and(|inode| format!("{:?}", inode.ftype) == "Dir")
    }

    /// A directory. The kernel finds out itself that something else has no names in it.
    fn dir(&self, path: &str) -> Option<u64> {
        self.ino(path).filter(|_| self.is_dir(path))
    }

    fn mkdir(&self, path: &str) -> bool {
        let (dir, name) = split(path);
        let dir = self.dir(dir);
        dir.is_some_and(|dir| self.0.mkdir(dir, name, with_mode(0o755)).is_ok())
    }

    async fn set(&self, path: &str, attributes: SAttr3) -> bool {
        let Some(ino) = self.ino(path) else {
            return false;
        };
        self.0.setattr(ino, attributes, None).await.is_ok()
    }

    async fn touch(&self, path: &str, number: usize) -> bool {
        let time = NfsTime3::from_nanos(super::disk::time_ns(number));
        let attributes = SAttr3 {
            mtime: Some(Some(time)),
            ..SAttr3::default()
        };
        self.set(path, attributes).await
    }

    async fn write(&self, path: &str, data: &[u8]) -> bool {
        let (dir, name) = split(path);
        let Some(dir) = self.dir(dir) else {
            return false;
        };
        let how = CreateHow3::Unchecked(SAttr3 {
            size: Some(0),
            ..with_mode(0o644)
        });
        let Ok(made) = self.0.create(dir, name, how).await else {
            return false;
        };
        for (at, piece) in data.chunks(MAX).enumerate() {
            let written = self.0.write(made.ino, (at * MAX) as u64, piece).await;
            written.unwrap();
        }
        true
    }

    /// Do it, and return whether that was possible.
    pub async fn apply(&self, op: &Op, number: usize) -> bool {
        let is_link = |path: &str| {
            let inode = self
                .ino(path)
                .map(|ino| self.0.store().get_inode(ino).unwrap());
            inode
                .flatten()
                .is_some_and(|inode| inode.symlink_target.is_some())
        };
        match op {
            Op::Write { path, data } => {
                !is_link(path) && self.write(path, data).await && self.touch(path, number).await
            }
            Op::Mkdir(path) => self.mkdir(path),
            Op::Symlink { path, target } => {
                let (dir, name) = split(path);
                let dir = self.dir(dir);
                let made = dir.map(|dir| self.0.symlink(dir, name, target, with_mode(0o777)));
                made.is_some_and(|made| made.is_ok()) && self.touch(path, number).await
            }
            Op::Link { from, to } => {
                let (dir, name) = split(to);
                let (from, dir) = (self.ino(from), self.dir(dir));
                let (Some(from), Some(dir)) = (from, dir) else {
                    return false;
                };
                self.0.link(from, dir, name).is_ok()
            }
            Op::Rename { from, to } => {
                let ((from_dir, from), (to_dir, to)) = (split(from), split(to));
                let (Some(from_dir), Some(to_dir)) = (self.dir(from_dir), self.dir(to_dir)) else {
                    return false;
                };
                self.0.rename(from_dir, from, to_dir, to).is_ok()
            }
            Op::Remove(path) => {
                let (dir, name) = split(path);
                match self.dir(dir) {
                    Some(dir) => self.0.remove(dir, name).await.is_ok(),
                    None => false,
                }
            }
            Op::Rmdir(path) => {
                let (dir, name) = split(path);
                self.dir(dir)
                    .is_some_and(|dir| self.0.rmdir(dir, name).is_ok())
            }
            Op::Chmod { path, mode } => !is_link(path) && self.set(path, with_mode(*mode)).await,
            Op::Touch(path) => !is_link(path) && self.touch(path, number).await,
        }
    }
}

/// Longest piece of one write.
const MAX: usize = 1_000_000;
