//! What a listing says about the files on the disk, and what the store has noted about them.

use super::CopyProblemReason;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A time of a file. It is compared only for equality, because the clock can be set.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiskTime {
    /// Seconds since the Unix epoch, negative before it.
    pub seconds: i64,
    /// Nanoseconds of that second.
    pub nanos: u32,
}

/// Type of a file on the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiskKind {
    /// Regular file.
    File,
    /// Directory.
    Dir,
    /// Symbolic link.
    Symlink,
    /// Socket, pipe or device. It has no content.
    Special,
}

impl DiskKind {
    /// Whether it can have names below it.
    #[must_use]
    pub const fn is_dir(self) -> bool {
        matches!(self, Self::Dir)
    }
}

/// Attributes of a file, as `fstatat` without following links gives them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiskState {
    /// Inode number. A rename keeps it.
    pub ino: u64,
    /// Type.
    pub kind: DiskKind,
    /// Mode bits.
    pub mode: u32,
    /// Size in bytes.
    pub size: u64,
    /// Modification time, which programs can set.
    pub mtime: DiskTime,
    /// Change time, which they cannot.
    pub ctime: DiskTime,
}

impl DiskState {
    /// Whether the store has to take over a file that it has noted as `self` and that is now as
    /// `now` says.
    ///
    /// Size and times of a directory change with the names in it, which are compared themselves.
    #[must_use]
    pub fn differs_from(&self, now: &Self) -> bool {
        if self.kind.is_dir() && now.kind.is_dir() {
            return self.ino != now.ino || self.mode != now.mode;
        }
        self != now
    }

    /// Whether a file that nobody could replace meanwhile has not been written to since it was as
    /// `self` says. Its change time says nothing, because it was renamed.
    #[must_use]
    pub fn is_same_but_renamed(&self, now: &Self) -> bool {
        let renamed = Self {
            ctime: self.ctime,
            ..*now
        };
        *self == renamed
    }

    /// Whether a file that is somewhere else `now` can be this one after a rename. The number of a
    /// deleted file soon belongs to a new one, which has another time or size. A directory has no
    /// content but the names in it, which are looked at themselves.
    #[must_use]
    pub fn may_have_moved(&self, now: &Self) -> bool {
        let is_same = self.size == now.size && self.mtime == now.mtime;
        self.ino == now.ino && self.kind == now.kind && is_same && !self.kind.is_dir()
    }
}

/// What the store has noted about a file when it was last read or written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Noted {
    /// Its attributes then.
    pub state: DiskState,
    /// Whether every later write changes these attributes. See [`super::is_settled`].
    pub is_settled: bool,
}

/// Every file that the store has and the disk had. Names that were never written to the disk,
/// such as those in `.jj/`, are not among them, so that their absence means nothing.
pub type NotedFiles = BTreeMap<String, Noted>;

/// One name in a listing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// Its attributes. All names below a directory are in the listing too.
    Seen(DiskState),
    /// It is there, but it, or what is below it, could not be looked at.
    Hidden {
        /// Inode number, if at least that is known.
        ino: Option<u64>,
        /// Why.
        reason: CopyProblemReason,
    },
}

impl Found {
    /// Its inode number, if that is known.
    pub(super) const fn ino(&self) -> Option<u64> {
        match self {
            Self::Seen(state) => Some(state.ino),
            Self::Hidden { ino, .. } => *ino,
        }
    }
}

/// The names of one tree, relative to its root, without the root. What could not be listed must be
/// in it as [`Found::Hidden`]: a name that is missing here counts as missing on the disk.
/// Names that a pass skips may be left out. That of the repository has the state of Git too.
pub type Listing = BTreeMap<String, Found>;

/// The directories that lead to `path`, the nearest first.
pub(super) fn ancestors(path: &str) -> impl Iterator<Item = &str> {
    let parent = |path: &str| path.rfind('/');
    std::iter::successors(parent(path).map(|at| &path[..at]), move |dir| {
        parent(dir).map(|at| &dir[..at])
    })
}
