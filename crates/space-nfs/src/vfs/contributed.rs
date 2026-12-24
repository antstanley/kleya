//! Changes that the daemon itself makes to `repo/` and `artifacts/`, to show what other hosts have
//! contributed.
//!
//! They set no edit marks, because this host has nothing to store of them. Git and `jj` may run at
//! any time, so a change is one transaction under the metadata lock, and whoever makes it reads
//! first what it relies on.

use super::{
    staging::{Content, Staged, TreeChange},
    validate_entry_name, SpaceVfs,
};
use crate::{
    limits::PACK_BEGIN_BYTES_MIN,
    proto::FType3,
    storage::{Contributed, EditMark, Room, StoredInode, ROOT_INO},
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    limits::{LOCAL_EXTENT_BYTES, SHARED_REFS_BYTES_MAX},
    model::{InodePayload, WorkspaceName},
    shared::Oid,
    Result, SpaceError,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::PoisonError,
};
use tracing::warn;

/// Git writes its objects with this mode.
const OBJECT_MODE: u32 = 0o444;
/// Length of the part of an endpoint in the name of a copy.
const ENDPOINT_SHORT_CHARS: usize = 8;
const OBJECTS: [&str; 3] = ["repo", ".git", "objects"];
/// Git gives this name, and six more letters, to a pack that it is receiving.
const TMP_PACK: &str = "tmp_pack_";

/// A change to files outside of the workspaces that takes effect as a whole. Paths are relative to
/// the Space.
pub struct SharedChange<'a> {
    vfs: &'a SpaceVfs,
    change: TreeChange<'a>,
    /// Inodes that are gone.
    removed: BTreeSet<u64>,
    /// Whether one of them has another name, which may be anywhere.
    keeps_names: bool,
}

/// Whether a file or directory with a name of [`is_conflict_copy`] is at or above `path`.
pub(super) fn is_in_conflict_copy(path: &str) -> bool {
    path.split('/').any(is_conflict_copy)
}

/// Whether `name` is one that the daemon gives to the other version of an artifact when two hosts
/// have published it: `<name>.conflict-<endpoint>`, and then perhaps a number.
///
/// Such a copy can be deleted, although it is published.
fn is_conflict_copy(name: &str) -> bool {
    let Some((original, suffix)) = name.rsplit_once(".conflict-") else {
        return false;
    };
    let (author, number) = suffix.split_once('-').unwrap_or((suffix, "2"));
    let is_hex = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
    !original.is_empty()
        && author.len() == ENDPOINT_SHORT_CHARS
        && author.bytes().all(is_hex)
        && !number.is_empty()
        && number.bytes().all(|byte| byte.is_ascii_digit())
}

fn not_a_directory(path: &str) -> SpaceError {
    SpaceError::Conflict {
        reason: format!("'{path}' is in a file"),
    }
}

impl SharedChange<'_> {
    /// Whether something has this path.
    pub fn exists(&self, path: &str) -> Result<bool> {
        Ok(self.find(path)?.is_some())
    }

    /// The first directory on the way to `path` that is something else.
    pub fn obstacle<'p>(&self, path: &'p str) -> Result<Option<&'p str>> {
        for (at, _) in path.match_indices('/') {
            match self.find(&path[..at])? {
                Some(inode) if inode.ftype == FType3::Dir => {}
                Some(_) => return Ok(Some(&path[..at])),
                None => return Ok(None),
            }
        }
        Ok(None)
    }

    /// Number of the inode at `path`, if there is one.
    pub fn ino(&self, path: &str) -> Result<Option<u64>> {
        Ok(self.find(path)?.map(|inode| inode.ino))
    }

    /// How a snapshot stores the file at `path`, if that is known and the file has not changed
    /// since.
    pub fn stored_as(&self, path: &str) -> Result<Option<InodePayload>> {
        Ok(self.find(path)?.and_then(|inode| inode.remote_payload))
    }

    /// Note that this host has something to store, as if a client had changed it.
    pub fn mark(&mut self, marks: &[EditMark]) -> Result<()> {
        self.change
            .tx
            .update_edits(|edits| marks.iter().filter(|mark| edits.mark(mark)).count() > 0)
    }

    /// Note that this change takes over what the last snapshot of `workspace` contributes. That is
    /// no edit of the workspace, but its next snapshot has something else to contribute.
    pub fn take_over(&mut self, workspace: &WorkspaceName) -> Result<()> {
        let now_ns = self.change.now;
        self.change.tx.update_edits(|edits| {
            edits.take_over(workspace, now_ns);
            true
        })
    }

    /// Note that the file at `path`, which is in `artifacts/`, is complete and does not change any
    /// more.
    pub fn publish_artifact(&mut self, path: &str) -> Result<()> {
        let inode = self.find(path)?.filter(|inode| inode.ftype == FType3::Reg);
        if let Some(mut inode) = inode.filter(|inode| !inode.artifact_published) {
            inode.artifact_published = true;
            inode.ctime_ns = self.change.now;
            self.change.tx.put_inode(&inode)?;
        }
        Ok(())
    }

    /// Content of a small file, or `None` if there is none.
    pub fn read(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let Some(inode) = self.find(path)?.filter(|inode| inode.ftype == FType3::Reg) else {
            return Ok(None);
        };
        if inode.size > SHARED_REFS_BYTES_MAX as u64 {
            return Err(SpaceError::PayloadTooLarge {
                kind: "file of the repository",
                bytes: usize::try_from(inode.size).unwrap_or(usize::MAX),
                max: SHARED_REFS_BYTES_MAX,
            });
        }
        match &inode.remote_payload {
            Some(InodePayload::Inline { data_b64 }) if !inode.has_extents => {
                let decoded = B64.decode(data_b64);
                decoded.map(Some).map_err(|err| SpaceError::Serialization {
                    reason: format!("'{path}' is damaged: {err}"),
                })
            }
            Some(_) if !inode.has_extents => Err(SpaceError::Conflict {
                reason: format!("the content of '{path}' is not on this host"),
            }),
            _ => self.change.tx.read_file(&inode).map(Some),
        }
    }

    /// Names in the directory `path`, in order. There are none if it does not exist.
    pub fn names(&self, path: &str) -> Result<Vec<String>> {
        let dir = self.find(path)?.filter(|inode| inode.ftype == FType3::Dir);
        let names = dir.map(|dir| self.change.tx.dirents(dir.ino)).transpose()?;
        Ok(names.unwrap_or_default().into_keys().collect())
    }

    /// Paths of the files at or below `path`, in order.
    pub fn files(&self, path: &str) -> Result<Vec<String>> {
        let mut open: Vec<(StoredInode, String)> = Vec::new();
        open.extend(self.find(path)?.map(|inode| (inode, path.to_owned())));
        let mut files = Vec::new();
        while let Some((inode, path)) = open.pop() {
            if inode.ftype != FType3::Dir {
                files.push(path);
                continue;
            }
            for (name, ino) in self.change.tx.dirents(inode.ino)? {
                let child = self.change.tx.inode(ino)?;
                open.extend(child.map(|child| (child, format!("{path}/{name}"))));
            }
        }
        files.sort_unstable();
        Ok(files)
    }

    fn find(&self, path: &str) -> Result<Option<StoredInode>> {
        let mut ino = ROOT_INO;
        for name in path.split('/') {
            match self.change.tx.dirents(ino)?.get(name) {
                Some(next) => ino = *next,
                None => return Ok(None),
            }
        }
        assert!(ino != ROOT_INO, "every path has a name");
        self.change.tx.inode(ino)
    }

    /// Remove whatever has this path, and return whether there was something.
    pub fn remove(&mut self, path: &str) -> Result<bool> {
        let Some(mut inode) = self.find(path)? else {
            return Ok(false);
        };
        let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
        let mut parent = match self.find(dir)? {
            Some(parent) if !dir.is_empty() => parent,
            _ => return Err(not_a_directory(path)),
        };
        let mut entries = self.change.tx.dirents(parent.ino)?;
        entries.remove(name);
        inode.nlink = inode.nlink.saturating_sub(1);
        if inode.ftype == FType3::Dir {
            self.note_removed_below(inode.ino)?;
            self.change.tx.delete_contents(inode.ino, self.change.now)?;
            parent.nlink = parent.nlink.saturating_sub(1).max(2);
            inode.nlink = 0;
        }
        if inode.nlink == 0 {
            self.removed.insert(inode.ino);
            self.change.tx.delete_inode(inode.ino)?;
        } else {
            self.keeps_names = true;
            inode.ctime_ns = self.change.now;
            self.change.tx.put_inode(&inode)?;
        }
        self.change.put_directory(parent, &entries)?;
        Ok(true)
    }

    fn note_removed_below(&mut self, dir: u64) -> Result<()> {
        let mut open = vec![dir];
        while let Some(dir) = open.pop() {
            for ino in self.change.tx.dirents(dir)?.into_values() {
                let inode = self.change.tx.inode(ino)?;
                let is_dir = inode
                    .as_ref()
                    .is_some_and(|inode| inode.ftype == FType3::Dir);
                if is_dir {
                    open.push(ino);
                } else if inode.is_some_and(|inode| inode.nlink > 1) {
                    self.keeps_names = true;
                    continue;
                }
                self.removed.insert(ino);
            }
        }
        Ok(())
    }

    /// Put `tree` at `path`, in place of whatever is there. Directories that are missing on the
    /// way are created.
    pub fn put(&mut self, path: &str, tree: Staged) -> Result<()> {
        let is_dir = matches!(tree.content, Content::Dir(_));
        self.insert(path, is_dir, |change, place| {
            change.free = change.tx.alloc_inos(tree.count())?;
            change.publishes = path.starts_with("artifacts/");
            change.add(tree, place)
        })
    }

    /// Give `path` to the new object that `make` stores, and that is told its directory and name.
    fn insert(
        &mut self,
        path: &str,
        is_dir: bool,
        make: impl FnOnce(&mut TreeChange<'_>, (u64, String)) -> Result<u64>,
    ) -> Result<()> {
        let names: Vec<&str> = path.split('/').collect();
        let is_valid = names.iter().all(|name| validate_entry_name(name).is_ok());
        let split = names.split_last();
        let Some((name, dirs)) = split.filter(|(_, dirs)| is_valid && !dirs.is_empty()) else {
            return Err(SpaceError::Validation {
                reason: format!("'{path}' is not a path in a shared area"),
            });
        };
        if self.obstacle(path)?.is_some() {
            return Err(not_a_directory(path));
        }
        self.remove(path)?;
        let dir = self.vfs.dir_in(&mut self.change, dirs)?;
        let mut parent = self.change.stored_inode(dir)?;
        assert_eq!(parent.ftype, FType3::Dir);
        let ino = make(&mut self.change, (dir, (*name).to_owned()))?;
        let mut entries = self.change.tx.dirents(dir)?;
        let before = entries.insert((*name).to_owned(), ino);
        assert!(before.is_none() && self.change.places.contains_key(&ino));
        parent.nlink = parent.nlink.saturating_add(u32::from(is_dir));
        self.change.put_directory(parent, &entries)
    }

    /// Store a value of the daemon together with the change.
    pub fn put_meta(&mut self, name: &str, value: &[u8]) -> Result<()> {
        self.change.tx.put_meta(name, value)
    }
}

/// A file of the repository that is written piece by piece, and has its name only at the end.
pub struct NewObject {
    ino: u64,
    len: u64,
}

impl SpaceVfs {
    /// Change files outside of the workspaces. If `change` returns `None` or an error, or if this
    /// fails, nothing has changed.
    ///
    /// Nobody waits for the disk here. After a power failure the store can be as it was before,
    /// with the notes of what was done, so that it is done again. A flush makes all of it durable
    /// before a lease names its snapshot.
    pub fn change_shared<T>(
        &self,
        change: impl FnOnce(&mut SharedChange<'_>) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        let _guard = self.lock_metadata();
        let mut shared = SharedChange {
            vfs: self,
            change: self.begin_change(1, Room::Free)?,
            removed: BTreeSet::new(),
            keeps_names: false,
        };
        let Some(result) = change(&mut shared)? else {
            return Ok(None);
        };
        let SharedChange {
            change,
            removed,
            keeps_names,
            ..
        } = shared;
        let (tx, places) = (change.tx, change.places);
        let added: Vec<u64> = places.keys().copied().collect();
        self.note_places(places);
        if let Err(err) = tx.commit_unsynced() {
            self.forget_places(added);
            return Err(err);
        }
        self.forget_places(removed);
        if keeps_names {
            if let Err(error) = self.rebuild_parent_map() {
                warn!(%error, "a file with several names may be known by one that is gone");
            }
        }
        Ok(Some(result))
    }

    /// Add loose Git objects of other hosts, whose content has been checked against their names.
    /// Returns how many of them were new.
    pub fn install_objects(&self, objects: BTreeMap<Oid, Staged>) -> Result<usize> {
        let installed = self.change_shared(|change| {
            let mut new = 0;
            for (oid, object) in objects {
                let path = object_path(&oid);
                if !change.exists(&path)? {
                    change.put(&path, object)?;
                    new += 1;
                }
            }
            Ok(Some(new))
        });
        let installed = installed?.unwrap_or(0);
        self.store.catch_up()?;
        Ok(installed)
    }

    /// Begin an object that is too large to be held in memory. Nobody can see it, and it is
    /// deleted with [`SpaceVfs::drop_object`] or when the store is opened again.
    pub fn begin_object(&self) -> Result<NewObject> {
        let _guard = self.lock_metadata();
        let mut change = self.begin_change(1, Room::Free)?;
        let inode = change.new_inode(FType3::Reg, OBJECT_MODE)?;
        change.tx.put_inode(&inode)?;
        change.tx.commit_unsynced()?;
        Ok(NewObject {
            ino: inode.ino,
            len: 0,
        })
    }

    /// Append `data`, which is one extent, or the last part of the object.
    pub fn append_object(&self, object: &mut NewObject, data: &[u8]) -> Result<()> {
        assert!(data.len() <= LOCAL_EXTENT_BYTES);
        assert!(object.len.is_multiple_of(LOCAL_EXTENT_BYTES as u64));
        let mut tx = self.store.begin(Room::Free)?;
        tx.write_extents(object.ino, object.len, data)?;
        tx.commit_unsynced()?;
        object.len += data.len() as u64;
        self.store.catch_up()
    }

    /// Give a complete object, whose content has been checked, its name.
    pub fn finish_object(&self, object: &NewObject, oid: &Oid) -> Result<()> {
        let path = object_path(oid);
        let known = self.change_shared(|change| {
            if change.exists(&path)? {
                return Ok(None);
            }
            change.insert(&path, false, |change, place| {
                let mut inode = change.stored_inode(object.ino)?;
                inode.size = object.len;
                inode.has_extents = true;
                inode.content_ns = change.now;
                inode.contributed = Some(Contributed::Unneeded);
                change.tx.put_inode(&inode)?;
                change.places.insert(inode.ino, place);
                Ok(inode.ino)
            })?;
            Ok(Some(()))
        })?;
        if known.is_none() {
            self.drop_object(object)?;
        }
        Ok(())
    }

    /// Delete an object that has no name.
    pub fn drop_object(&self, object: &NewObject) -> Result<()> {
        let mut tx = self.store.begin(Room::Reserve)?;
        tx.delete_inode(object.ino)?;
        tx.commit_unsynced().map(drop)
    }

    /// Note that the pack with the hex digits `id` in its name comes from another host, or is
    /// about to come.
    pub fn expect_pack(&self, id: &str) {
        let packs = self.foreign_packs.lock();
        let mut packs = packs.unwrap_or_else(PoisonError::into_inner);
        packs.insert(id.to_owned());
    }

    /// Delete the unfinished packs that begin with `begin`, or with a part of it, and return how
    /// many there were. A `git index-pack` that fails or is ended leaves its file, which can be as
    /// large as the pack. Others that programs of the user are writing stay.
    pub fn drop_unfinished_packs(&self, begin: &[u8]) -> Result<usize> {
        let dir = format!("{}/pack", OBJECTS.join("/"));
        let dropped = self.change_shared(|change| {
            let view = self.store.view()?;
            let mut dropped = 0;
            for path in change.files(&dir)? {
                let name = path.rsplit_once('/').map_or("", |(_, name)| name);
                let Some(inode) = change.find(&path)?.filter(|_| name.starts_with(TMP_PACK)) else {
                    continue;
                };
                let size = usize::try_from(inode.size).unwrap_or(usize::MAX);
                let len = size.min(begin.len());
                if len < PACK_BEGIN_BYTES_MIN {
                    continue;
                }
                let extents = view.extents(inode.ino)?;
                let found = self.store.read_extents(inode.ino, &extents, 0, len)?;
                if found.is_some_and(|found| found == begin[..len]) {
                    dropped += usize::from(change.remove(&path)?);
                }
            }
            Ok((dropped > 0).then_some(dropped))
        });
        Ok(dropped?.unwrap_or(0))
    }

    /// Whether a pack was noted with [`SpaceVfs::expect_pack`] since the store was opened.
    pub(super) fn is_expected_pack(&self, id: &str) -> bool {
        let packs = self.foreign_packs.lock();
        packs.unwrap_or_else(PoisonError::into_inner).contains(id)
    }

    /// Note for files that other hosts have contributed whether this host needs them. Others are
    /// left alone.
    pub fn set_contributed(&self, inos: &[u64], state: Contributed) -> Result<()> {
        for batch in inos.chunks(crate::limits::FLUSHED_BATCH_FILES) {
            let _guard = self.lock_metadata();
            let mut tx = self.store.begin(Room::Reserve)?;
            for ino in batch {
                if let Some(mut inode) = tx.inode(*ino)? {
                    inode.contributed = Some(state);
                    tx.put_inode(&inode)?;
                }
            }
            tx.commit_unsynced()?;
        }
        Ok(())
    }
}

/// Path of a loose object in the Space.
fn object_path(oid: &Oid) -> String {
    let digits = oid.to_string();
    let (dir, file) = digits.split_at(2);
    format!("{}/{dir}/{file}", OBJECTS.join("/"))
}

#[cfg(test)]
mod tests;
