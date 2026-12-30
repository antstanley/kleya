//! Files whose place a restore has given to others.
//!
//! A program can write to an open file just before that, and the kernel sends it only later. The
//! server cannot know. So the file that had the place stays for a while without a name: a write
//! to it is stored as before. [`SpaceVfs::settle_replaced`] gives the file its name back if it was
//! written to, and deletes it otherwise once [`REPLACED_KEPT_SECONDS`] are over.
//!
//! The local store has a list of these files, so that none is forgotten after a crash.

use super::{contributed::SharedChange, ParentMap, SpaceVfs};
use crate::{
    limits::{CONFLICT_NAMES_MAX, REPLACED_KEPT_SECONDS},
    proto::FType3,
    storage::{EditMark, StoredInode},
};
use serde::{Deserialize, Serialize};
use space_core::{
    crypto::canonical_cbor,
    model::{InodePayload, IrohEndpointId, WorkspaceName},
    shared::conflict_name,
    Result, SpaceError,
};
use std::time::Duration;
use tracing::warn;

/// Name of the list in the local store.
const META_REPLACED: &str = "replaced-files";
/// Name in the workspace by which the server knows such a file, but which no directory has. It
/// says that programs may write to the file, whatever happens to the directory that it was in.
pub(super) const NO_NAME: &str = ".kleya-replaced";

/// What a program can change in a file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Version {
    /// How a snapshot stores the content. Any write takes that from the file.
    payload: Option<InodePayload>,
    /// When the content was changed, which only counts without a payload. The daemon sets it as
    /// well when it stores the content of the file on this host.
    content_ns: u64,
    mode: u32,
}

impl Version {
    fn of(inode: &StoredInode) -> Self {
        Self {
            payload: inode.remote_payload.clone(),
            content_ns: inode.content_ns,
            mode: inode.mode,
        }
    }

    fn is_changed(&self, inode: &StoredInode) -> bool {
        let is_same = self.payload == inode.remote_payload
            && (self.payload.is_some() || self.content_ns == inode.content_ns);
        !is_same || self.mode != inode.mode
    }
}

/// A file without a name that programs may still have open.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Replaced {
    workspace: WorkspaceName,
    /// Path that it had in the Space.
    path: String,
    ino: u64,
    /// The directory of the workspace.
    root: u64,
    /// What it was before.
    before: Version,
    /// When it was replaced.
    since_ns: u64,
    /// Inode of what has its place, and what that was at first.
    by: (u64, Version),
    /// The host that has made that.
    host: IrohEndpointId,
}

impl Replaced {
    fn is_over(&self, now_ns: u64, kept: Duration) -> bool {
        u128::from(now_ns.saturating_sub(self.since_ns)) >= kept.as_nanos()
    }
}

/// A file that a program has written to while a restore replaced it, and that has a name again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Returned {
    /// Path in the Space at which it was replaced.
    pub path: String,
    /// The restored file goes to this path, because the other one has its place again. `None` if
    /// the restored file has its place still, or a program has moved it.
    pub moved_to: Option<String>,
}

fn open_list(raw: Option<Vec<u8>>) -> Result<Vec<Replaced>> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    ciborium::from_reader(raw.as_slice()).map_err(|err| SpaceError::Serialization {
        reason: format!("the list of replaced files is damaged: {err}"),
    })
}

impl SharedChange<'_> {
    /// Have `put` give `path` in `workspace` to a file of `host`. If a file has that place, it is
    /// kept without a name until [`SpaceVfs::settle_replaced`].
    pub fn replace(
        &mut self,
        workspace: &WorkspaceName,
        path: &str,
        host: &IrohEndpointId,
        put: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<()> {
        assert!(path.starts_with(&format!("ws/{workspace}/")));
        let root = self.known(&format!("ws/{workspace}"))?.ino;
        let before = self.set_aside(path, root)?;
        put(self)?;
        let Some(before) = before else {
            return Ok(());
        };
        let by = self.inode(path)?.ok_or_else(|| SpaceError::NotFound {
            key: path.to_owned(),
        })?;
        assert_ne!(by.ino, before.ino);
        self.replaced.push(Replaced {
            workspace: workspace.clone(),
            path: path.to_owned(),
            root,
            ino: before.ino,
            before: Version::of(&before),
            since_ns: self.change.now,
            by: (by.ino, Version::of(&by)),
            host: *host,
        });
        Ok(())
    }

    /// Take its only name from a file. One that has another name is not lost with this one, and
    /// nothing is written to a symbolic link.
    fn set_aside(&mut self, path: &str, root: u64) -> Result<Option<StoredInode>> {
        let is_only = |inode: &StoredInode| inode.ftype == FType3::Reg && inode.nlink == 1;
        let Some(mut inode) = self.inode(path)?.filter(is_only) else {
            return Ok(None);
        };
        self.unlink(path, (root, NO_NAME.to_owned()))?;
        inode.nlink = 0;
        inode.ctime_ns = self.change.now.max(inode.ctime_ns.saturating_add(1));
        self.change.tx.put_inode(&inode)?;
        Ok(Some(inode))
    }

    /// Note the files that this change has replaced.
    pub(super) fn note_replaced(&mut self) -> Result<()> {
        if self.replaced.is_empty() {
            return Ok(());
        }
        let mut all = open_list(self.meta(META_REPLACED)?)?;
        all.append(&mut self.replaced);
        self.put_meta(META_REPLACED, &canonical_cbor(&all)?)
    }

    /// The first conflict name for a file of `host` that nothing has: beside `path`, or beside the
    /// file that has the place of one of its directories.
    fn free_name(&self, path: &str, host: &IrohEndpointId) -> Result<String> {
        let blocked = self.obstacle(path)?.unwrap_or(path);
        let rest = path.strip_prefix(blocked).unwrap_or_default();
        for number in 1..=CONFLICT_NAMES_MAX {
            let copy = format!("{}{rest}", conflict_name(blocked, host, number));
            if self.obstacle(&copy)?.is_none() && !self.exists(&copy)? {
                return Ok(copy);
            }
        }
        Err(SpaceError::Conflict {
            reason: format!("'{path}' has {CONFLICT_NAMES_MAX} conflict copies"),
        })
    }

    /// Give a file that was written to a name again: its own, unless something else than the
    /// unchanged restored file has that by now.
    fn give_back(&mut self, file: &Replaced, mut inode: StoredInode) -> Result<Returned> {
        let path = &file.path;
        let here = self.inode(path)?;
        let is_free = here.is_none() && self.obstacle(path)?.is_none();
        let is_restored =
            here.is_some_and(|here| here.ino == file.by.0 && !file.by.1.is_changed(&here));
        let mut moved_to = None;
        let mut name = path.clone();
        if is_restored {
            let copy = self.free_name(path, &file.host)?;
            self.rename(path, &copy)?;
            moved_to = Some(copy);
        } else if !is_free {
            name = self.free_name(path, &file.host)?;
        }
        inode.nlink = 1;
        inode.ctime_ns = self.change.now.max(inode.ctime_ns.saturating_add(1));
        self.name_again(&name, &inode)?;
        self.mark(&[EditMark::Workspace(file.workspace.clone())])?;
        Ok(Returned {
            path: file.path.clone(),
            moved_to,
        })
    }

    /// Decide about the files for which `is_meant` holds.
    fn settle(
        &mut self,
        is_meant: impl Fn(&Replaced) -> bool,
        kept: Duration,
    ) -> Result<Option<Vec<Returned>>> {
        let all = open_list(self.meta(META_REPLACED)?)?;
        let count = all.len();
        let (mut returned, mut left) = (Vec::new(), Vec::new());
        for file in all {
            if !is_meant(&file) {
                left.push(file);
                continue;
            }
            let inode = self.change.tx.inode(file.ino)?;
            match inode.filter(|inode| inode.nlink == 0) {
                Some(inode) if file.before.is_changed(&inode) => {
                    returned.push(self.give_back(&file, inode)?);
                }
                Some(_) if file.is_over(self.change.now, kept) => {
                    self.forget_nameless(file.ino, (file.root, NO_NAME.to_owned()))?;
                }
                Some(_) => left.push(file),
                None => {}
            }
        }
        if left.len() == count {
            return Ok(None);
        }
        self.put_meta(META_REPLACED, &canonical_cbor(&left)?)?;
        Ok(Some(returned))
    }
}

impl SpaceVfs {
    /// Decide about the files of `workspace` that a restore has replaced: one that a program has
    /// written to since gets a name again, and the others are deleted if they were kept for long
    /// enough. Possible on a full volume too.
    ///
    /// Each capture of the workspace does this too, so that no snapshot lacks such a write.
    pub fn settle_replaced(&self, workspace: &WorkspaceName) -> Result<Vec<Returned>> {
        let kept = Duration::from_secs(REPLACED_KEPT_SECONDS);
        self.settle_kept(Some(workspace), kept)
    }

    /// The same for the files of `workspace`, or of all, that were `kept` for so long.
    pub(super) fn settle_kept(
        &self,
        workspace: Option<&WorkspaceName>,
        kept: Duration,
    ) -> Result<Vec<Returned>> {
        if self.store.get_meta(META_REPLACED)?.is_none() {
            return Ok(Vec::new());
        }
        let is_meant = |file: &Replaced| workspace.is_none_or(|it| *it == file.workspace);
        let settled = self.remove_shared(|change| change.settle(is_meant, kept))?;
        let returned = settled.unwrap_or_default();
        for file in &returned {
            warn!(
                path = file.path,
                "a program has written to a file while it was restored; both versions are kept"
            );
        }
        Ok(returned)
    }

    /// Know the workspaces of the files without a name.
    pub(super) fn add_replaced(&self, parents: &mut ParentMap) -> Result<()> {
        for file in open_list(self.store.get_meta(META_REPLACED)?)? {
            let place = (file.root, NO_NAME.to_owned());
            parents.entry(file.ino).or_insert(place);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
