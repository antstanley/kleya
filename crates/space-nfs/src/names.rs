//! Requests that give, take or move names, and the port that decides those in `shared/`.
//!
//! In `shared/` they are to succeed on one host only, as on a disk that all hosts share. Whoever
//! implements [`NameStore`] has the store decide before a request is answered. It uses
//! [`SpaceVfs::check_call`] to find out whether the local tree permits a request, and
//! [`SpaceVfs::finish_call`] to carry it out here once the store has it.
//!
//! [`SpaceVfs::check_call`]: crate::SpaceVfs::check_call
//! [`SpaceVfs::finish_call`]: crate::SpaceVfs::finish_call

use crate::{
    proto::{CreateHow3, FAttr3, NfsStat3, SAttr3, WccData},
    storage::StoreTx,
    vfs::CreatedEntry,
};
use async_trait::async_trait;
use space_core::{limits::MODE_MASK, Result as SpaceResult};

const FILE_MODE: u32 = 0o644;
const DIR_MODE: u32 = 0o755;
pub(crate) const LINK_MODE: u32 = 0o777;

/// A name in a directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NameAt {
    /// Inode number of the directory.
    pub dir: u64,
    /// The name.
    pub name: String,
}

/// A request that gives, takes or moves names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NameCall {
    /// `CREATE`.
    Create {
        /// Name of the file.
        at: NameAt,
        /// What to do if it exists.
        how: CreateHow3,
    },
    /// `MKDIR`.
    MakeDir {
        /// Name of the directory.
        at: NameAt,
        /// Its attributes.
        sattr: SAttr3,
    },
    /// `SYMLINK`.
    Symlink {
        /// Name of the link.
        at: NameAt,
        /// What it leads to.
        target: String,
        /// Its attributes.
        sattr: SAttr3,
    },
    /// `REMOVE`.
    Remove(NameAt),
    /// `RMDIR`.
    RemoveDir(NameAt),
    /// `RENAME`.
    Rename {
        /// The name that goes.
        from: NameAt,
        /// The name that the object gets.
        to: NameAt,
    },
    /// `LINK`.
    Link {
        /// Inode number of the file.
        file: u64,
        /// Its new name.
        at: NameAt,
    },
}

/// Answer to a request that creates something.
pub type CreateReply = Result<CreatedEntry, (NfsStat3, WccData)>;
/// Answer to a request that removes something.
pub type RemoveReply = Result<WccData, (NfsStat3, WccData)>;
/// Answer to `RENAME`, with both directories.
pub type RenameReply = Result<(WccData, WccData), (NfsStat3, WccData, WccData)>;
/// Answer to `LINK`, with the file and the directory.
pub type LinkReply = Result<(FAttr3, WccData), (NfsStat3, Option<FAttr3>, WccData)>;

/// Answer to a [`NameCall`] of the matching kind.
#[derive(Debug, Clone)]
pub enum NameReply {
    /// To [`NameCall::Create`], [`NameCall::MakeDir`] and [`NameCall::Symlink`].
    Created(CreateReply),
    /// To [`NameCall::Remove`] and [`NameCall::RemoveDir`].
    Removed(RemoveReply),
    /// To [`NameCall::Rename`].
    Renamed(RenameReply),
    /// To [`NameCall::Link`].
    Linked(LinkReply),
}

impl NameReply {
    /// Why the request was refused, if it was.
    #[must_use]
    pub fn refusal(&self) -> Option<NfsStat3> {
        match self {
            Self::Created(reply) => reply.as_ref().err().map(|err| err.0),
            Self::Removed(reply) => reply.as_ref().err().map(|err| err.0),
            Self::Renamed(reply) => reply.as_ref().err().map(|err| err.0),
            Self::Linked(reply) => reply.as_ref().err().map(|err| err.0),
        }
    }

    /// Refuse with `stat` what was refused before.
    fn refuse_with(&mut self, stat: NfsStat3) {
        assert!(self.refusal().is_some() && stat != NfsStat3::Ok);
        match self {
            Self::Created(Err(refused)) | Self::Removed(Err(refused)) => refused.0 = stat,
            Self::Renamed(Err(refused)) => refused.0 = stat,
            Self::Linked(Err(refused)) => refused.0 = stat,
            _ => {}
        }
    }
}

impl CreateHow3 {
    /// Mode of a new file.
    #[must_use]
    pub fn mode(&self) -> u32 {
        let asked = match self {
            Self::Unchecked(sattr) | Self::Guarded(sattr) => sattr.mode,
            Self::Exclusive(_) => None,
        };
        asked.unwrap_or(FILE_MODE) & MODE_MASK
    }
}

/// Mode of a new directory.
pub(crate) fn dir_mode(sattr: &SAttr3) -> u32 {
    sattr.mode.unwrap_or(DIR_MODE) & MODE_MASK
}

/// Mode of a new symbolic link.
pub(crate) fn link_mode(sattr: &SAttr3) -> u32 {
    sattr.mode.unwrap_or(LINK_MODE) & MODE_MASK
}

impl NameCall {
    /// Mode of what it creates, if it creates something.
    #[must_use]
    pub fn mode(&self) -> Option<u32> {
        match self {
            Self::Create { how, .. } => Some(how.mode()),
            Self::MakeDir { sattr, .. } => Some(dir_mode(sattr)),
            Self::Symlink { sattr, .. } => Some(link_mode(sattr)),
            Self::Remove(_) | Self::RemoveDir(_) | Self::Rename { .. } | Self::Link { .. } => None,
        }
    }

    /// The answer `reply` in words that the client of macOS passes on. It takes a name that exists
    /// already, or is gone already, for the work of a request that it has sent twice, and tells
    /// the program that lost that it has won.
    pub(crate) fn told_to_macos(&self, mut reply: NameReply) -> NameReply {
        let hides = match self {
            Self::Create { .. } => None,
            Self::MakeDir { .. } | Self::Symlink { .. } | Self::Link { .. } => {
                Some(NfsStat3::Exist)
            }
            Self::Remove(_) | Self::RemoveDir(_) | Self::Rename { .. } => Some(NfsStat3::NoEnt),
        };
        if hides.is_some() && reply.refusal() == hides {
            reply.refuse_with(NfsStat3::Acces);
        }
        reply
    }

    /// The answer that refuses it with `stat` and says nothing about the directories.
    #[must_use]
    pub fn refused(&self, stat: NfsStat3) -> NameReply {
        let none = WccData::NONE;
        match self {
            Self::Create { .. } | Self::MakeDir { .. } | Self::Symlink { .. } => {
                NameReply::Created(Err((stat, none)))
            }
            Self::Remove(_) | Self::RemoveDir(_) => NameReply::Removed(Err((stat, none))),
            Self::Rename { .. } => NameReply::Renamed(Err((stat, none, none))),
            Self::Link { .. } => NameReply::Linked(Err((stat, None, none))),
        }
    }
}

/// Decides what happens to names in `shared/`, outside of `shared/claims/`.
#[async_trait]
pub trait NameStore: Send + Sync {
    /// Carry out `call`, and answer it with the kind of reply that belongs to it.
    ///
    /// The caller may stop waiting. What it asked for goes on, and whoever asks for the same
    /// again gets the answer that it has missed.
    async fn change(&self, call: NameCall) -> NameReply;
}

/// Names that a request is about. A path is `None` if the store does not hold it, because it is
/// not in `shared/` or because it is one that a client has made up.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NamePaths {
    /// Path in the Space of the object that gets another name.
    pub source: Option<String>,
    /// Path in `shared/` that names nothing afterwards.
    pub taken: Option<String>,
    /// Path in `shared/` that gets something.
    pub given: Option<String>,
}

/// What the local tree says about a request.
#[derive(Debug)]
pub enum CheckedCall {
    /// This is the answer, and nothing changes.
    Answer(NameReply),
    /// It can be carried out.
    Possible(NamePaths),
}

/// A request that the store has carried out, for [`crate::SpaceVfs::finish_call`].
pub struct Decided<'a> {
    /// Modification time of a new file or symbolic link.
    pub mtime_ns: u64,
    /// Makes notes in the transaction of the change.
    pub note: &'a (dyn Fn(&mut StoreTx<'_>) -> SpaceResult<()> + Sync),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_hears_of_every_name_that_somebody_else_got_or_took() {
        let at = || NameAt {
            dir: 1,
            name: "a".into(),
        };
        let sattr = SAttr3::default();
        let made = [
            NameCall::MakeDir { at: at(), sattr },
            NameCall::Symlink {
                at: at(),
                target: "b".into(),
                sattr,
            },
            NameCall::Link { file: 2, at: at() },
        ];
        let taken = [
            NameCall::Remove(at()),
            NameCall::RemoveDir(at()),
            NameCall::Rename {
                from: at(),
                to: at(),
            },
        ];
        let told = |call: &NameCall, stat| call.told_to_macos(call.refused(stat)).refusal();
        for (calls, hidden, passed_on) in [
            (made, NfsStat3::Exist, NfsStat3::NoEnt),
            (taken, NfsStat3::NoEnt, NfsStat3::Exist),
        ] {
            for call in calls {
                assert_eq!(told(&call, hidden), Some(NfsStat3::Acces), "{call:?}");
                assert_eq!(told(&call, passed_on), Some(passed_on), "{call:?}");
                assert_eq!(told(&call, NfsStat3::Io), Some(NfsStat3::Io), "{call:?}");
            }
        }
        let how = CreateHow3::Guarded(sattr);
        let create = NameCall::Create { at: at(), how };
        assert_eq!(told(&create, NfsStat3::Exist), Some(NfsStat3::Exist));
        let removed = NameReply::Removed(Ok(WccData::NONE));
        let removed = NameCall::Remove(at()).told_to_macos(removed);
        assert_eq!(removed.refusal(), None);
    }

    #[test]
    fn what_is_created_has_the_mode_that_was_asked_for() {
        let at = || NameAt {
            dir: 1,
            name: "a".into(),
        };
        let asked = |mode| SAttr3 {
            mode,
            ..SAttr3::default()
        };
        let modes = |mode| {
            let sattr = asked(mode);
            let calls = [
                NameCall::Create {
                    at: at(),
                    how: CreateHow3::Guarded(sattr),
                },
                NameCall::MakeDir { at: at(), sattr },
                NameCall::Symlink {
                    at: at(),
                    target: "b".into(),
                    sattr,
                },
            ];
            calls.map(|call| call.mode().unwrap())
        };
        // The kind of the file is not part of the mode.
        assert_eq!(modes(Some(0o100_640)), [0o640; 3]);
        assert_eq!(modes(None), [FILE_MODE, DIR_MODE, LINK_MODE]);
        assert_eq!(NameCall::Remove(at()).mode(), None);
    }

    #[test]
    fn a_refusal_has_the_kind_of_the_request() {
        let at = NameAt {
            dir: 1,
            name: "a".into(),
        };
        let sattr = SAttr3::default();
        let calls = [
            NameCall::Create {
                at: at.clone(),
                how: CreateHow3::Guarded(sattr),
            },
            NameCall::MakeDir {
                at: at.clone(),
                sattr,
            },
            NameCall::Remove(at.clone()),
            NameCall::Rename {
                from: at.clone(),
                to: at.clone(),
            },
            NameCall::Link { file: 2, at },
        ];
        for call in calls {
            let reply = call.refused(NfsStat3::Io);
            assert_eq!(reply.refusal(), Some(NfsStat3::Io));
            let is_same_kind = matches!(
                (&call, &reply),
                (
                    NameCall::Create { .. } | NameCall::MakeDir { .. },
                    NameReply::Created(_)
                ) | (NameCall::Remove(_), NameReply::Removed(_))
                    | (NameCall::Rename { .. }, NameReply::Renamed(_))
                    | (NameCall::Link { .. }, NameReply::Linked(_))
            );
            assert!(is_same_kind, "{call:?}");
        }
    }
}
