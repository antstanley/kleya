//! Changes that the daemon itself makes to `repo/` and `artifacts/`, to show what other hosts have
//! contributed.
//!
//! They set no edit marks, because this host has nothing to store of them. Git and `jj` may run at
//! any time, so a change is one transaction under the metadata lock, and whoever makes it reads
//! first what it relies on.

use super::{
    attribute_files::last_name,
    replaced::Replaced,
    staging::{Content, Staged, TreeChange},
    validate_entry_name, SpaceVfs,
};
use crate::{
    limits::PACK_BEGIN_BYTES_MIN,
    proto::FType3,
    storage::{Contributed, DiskTree, EditMark, Room, StoreTx, StoredInode, ROOT_INO},
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    limits::{LOCAL_EXTENT_BYTES, MODE_MASK, SHARED_REFS_BYTES_MAX},
    model::{Blake3Digest, ChunkRef, InodePayload, UnpublishedArea, WorkspaceName},
    shared::Oid,
    Result, SpaceError,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, PoisonError},
};

/// Git writes its objects with this mode.
const OBJECT_MODE: u32 = 0o444;
/// Length of the part of an endpoint in the name of a copy.
const ENDPOINT_SHORT_CHARS: usize = 8;
const OBJECTS: [&str; 3] = ["repo", ".git", "objects"];
/// Where the trees of fenced workspaces are, relative to the Space.
pub const QUARANTINE_PATH: &str = "ws/.quarantine";
/// Git gives this name, and six more letters, to a pack that it is receiving.
const TMP_PACK: &str = "tmp_pack_";

/// A change to files outside of the workspaces that takes effect as a whole. Paths are relative to
/// the Space.
pub struct SharedChange<'a> {
    vfs: &'a SpaceVfs,
    pub(super) change: TreeChange<'a>,
    /// Names that are gone or have changed, in order.
    names: Vec<NameChange>,
    /// Files that others have replaced, and that are kept for now.
    pub(super) replaced: Vec<Replaced>,
}

/// Directory and name of an object.
type Place = (u64, String);

/// What has to be known of a name once the change is stored.
enum NameChange {
    Unlinked {
        ino: u64,
        place: Place,
        /// Whether it was the last name.
        is_gone: bool,
    },
    Moved {
        ino: u64,
        from: Place,
        to: Place,
    },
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

fn not_shared(path: &str) -> SpaceError {
    SpaceError::Validation {
        reason: format!("'{path}' is not a path in a shared area"),
    }
}

/// The directory of `path`, and the name in it.
fn split(path: &str) -> Result<(&str, &str)> {
    path.rsplit_once('/').ok_or_else(|| not_shared(path))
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

    /// Note that the last snapshot of `workspace` does not have what the next one has to.
    pub fn mark_behind(&mut self, workspace: &WorkspaceName) -> Result<()> {
        self.change.tx.update_edits(|edits| {
            edits.set_behind(workspace, true);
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

    /// Names in the directory `path`, in order, also those of attribute files of macOS. There are
    /// none if it does not exist.
    pub fn names(&self, path: &str) -> Result<Vec<String>> {
        let dir = self.find(path)?.filter(|inode| inode.ftype == FType3::Dir);
        let names = dir.map(|dir| self.change.tx.dirents(dir.ino)).transpose()?;
        Ok(names.unwrap_or_default().into_keys().collect())
    }

    /// Whether the file at `path` is an attribute file of macOS, which stays on this host.
    pub fn is_attribute_file(&self, path: &str) -> Result<bool> {
        let inode = self.find(path)?;
        inode.map_or(Ok(false), |inode| {
            self.is_attributes(last_name(path), &inode)
        })
    }

    fn is_attributes(&self, name: &str, inode: &StoredInode) -> Result<bool> {
        self.change.tx.is_attribute_file(name, inode)
    }

    /// Paths of the files at or below `path`, in order, without the attribute files of macOS.
    pub fn files(&self, path: &str) -> Result<Vec<String>> {
        let mut open: Vec<(StoredInode, String)> = Vec::new();
        open.extend(self.find(path)?.map(|inode| (inode, path.to_owned())));
        let mut files = Vec::new();
        while let Some((inode, path)) = open.pop() {
            if inode.ftype != FType3::Dir {
                if !self.is_attributes(last_name(&path), &inode)? {
                    files.push(path);
                }
                continue;
            }
            for (name, ino) in self.change.tx.dirents(inode.ino)? {
                open.push((self.change.stored_inode(ino)?, format!("{path}/{name}")));
            }
        }
        files.sort_unstable();
        Ok(files)
    }

    fn find(&self, path: &str) -> Result<Option<StoredInode>> {
        let mut ino = ROOT_INO;
        for name in path.split('/') {
            match self.change.tx.entry(ino, name)? {
                Some(next) => ino = next,
                None => return Ok(None),
            }
        }
        assert!(ino != ROOT_INO, "every path has a name");
        self.change.stored_inode(ino).map(Some)
    }

    /// The object at `path`, if there is one.
    pub fn inode(&self, path: &str) -> Result<Option<StoredInode>> {
        self.find(path)
    }

    /// Names in the directory at `path`, without the attribute files of macOS, or `None` if there
    /// is no directory.
    pub fn entries(&self, path: &str) -> Result<Option<BTreeSet<String>>> {
        let Some(dir) = self.find(path)?.filter(|dir| dir.ftype == FType3::Dir) else {
            return Ok(None);
        };
        let mut names = BTreeSet::new();
        for (name, ino) in self.change.tx.dirents(dir.ino)? {
            if !self.is_attributes(&name, &self.change.stored_inode(ino)?)? {
                names.insert(name);
            }
        }
        Ok(Some(names))
    }

    /// Give the object at `path` another mode.
    pub fn set_mode(&mut self, path: &str, mode: u32) -> Result<()> {
        let mut inode = self.known(path)?;
        inode.mode = mode & MODE_MASK;
        inode.ctime_ns = self.change.now.max(inode.ctime_ns.saturating_add(1));
        self.change.tx.put_inode(&inode)
    }

    /// Give the file at `path` the mode and modification time that the store has for it.
    pub fn set_attributes(&mut self, path: &str, mode: u32, mtime_ns: u64) -> Result<()> {
        let mut inode = self.known(path)?;
        inode.mode = mode & MODE_MASK;
        inode.mtime_ns = mtime_ns;
        inode.ctime_ns = self.change.now.max(inode.ctime_ns.saturating_add(1));
        self.change.tx.put_inode(&inode)
    }

    /// Give the object at `from` the path `to`, at which there is nothing. The directories on the
    /// way must be there.
    pub fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        let inode = self.known(from)?;
        let is_dir = u32::from(inode.ftype == FType3::Dir);
        let is_below = to
            .strip_prefix(from)
            .is_some_and(|rest| rest.starts_with('/'));
        if self.exists(to)? || is_below {
            return Err(SpaceError::AlreadyExists { key: to.to_owned() });
        }
        let ((from_dir, from_name), (to_dir, to_name)) = (split(from)?, split(to)?);
        if validate_entry_name(to_name).is_err() {
            return Err(not_shared(to));
        }
        let mut parent = self.known(from_dir)?;
        self.change.tx.set_entry(parent.ino, from_name, None)?;
        parent.nlink = parent.nlink.saturating_sub(is_dir);
        let from = (parent.ino, from_name.to_owned());
        self.change.touch_directory(parent)?;
        let mut parent = self.known(to_dir)?;
        if parent.ftype != FType3::Dir {
            return Err(not_a_directory(to));
        }
        let before = (self.change.tx).set_entry(parent.ino, to_name, Some(inode.ino))?;
        assert!(before.is_none() && parent.ino != inode.ino);
        parent.nlink = parent.nlink.saturating_add(is_dir);
        self.names.push(NameChange::Moved {
            ino: inode.ino,
            from,
            to: (parent.ino, to_name.to_owned()),
        });
        self.change.touch_directory(parent)
    }

    pub(super) fn known(&self, path: &str) -> Result<StoredInode> {
        self.find(path)?.ok_or_else(|| SpaceError::NotFound {
            key: path.to_owned(),
        })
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
        self.change.tx.set_entry(parent.ino, name, None)?;
        inode.nlink = inode.nlink.saturating_sub(1);
        if inode.ftype == FType3::Dir {
            self.note_unlinked_below(inode.ino)?;
            self.change.tx.delete_contents(inode.ino, self.change.now)?;
            parent.nlink = parent.nlink.saturating_sub(1).max(2);
            inode.nlink = 0;
        }
        self.names.push(NameChange::Unlinked {
            ino: inode.ino,
            place: (parent.ino, name.to_owned()),
            is_gone: inode.nlink == 0,
        });
        if inode.nlink == 0 {
            self.change.tx.delete_inode(inode.ino)?;
        } else {
            inode.ctime_ns = self.change.now;
            self.change.tx.put_inode(&inode)?;
        }
        self.change.touch_directory(parent)?;
        Ok(true)
    }

    /// Take the only entry of a file out of its directory. The file itself stays, and is known by
    /// `place`, which is no entry.
    pub(super) fn unlink(&mut self, path: &str, place: Place) -> Result<()> {
        let (dir, name) = split(path)?;
        let parent = self.known(dir)?;
        let ino = self.change.tx.set_entry(parent.ino, name, None)?;
        let ino = ino.ok_or_else(|| not_shared(path))?;
        self.names.push(NameChange::Moved {
            ino,
            from: (parent.ino, name.to_owned()),
            to: place,
        });
        self.change.touch_directory(parent)
    }

    /// Give `path`, at which there is nothing, to a file that has no name.
    pub(super) fn name_again(&mut self, path: &str, inode: &StoredInode) -> Result<()> {
        self.insert(path, false, |change, place| {
            change.tx.put_inode(inode)?;
            change.places.insert(inode.ino, place);
            Ok(inode.ino)
        })
    }

    /// Delete a file that has no name, but is known by `place`.
    pub(super) fn forget_nameless(&mut self, ino: u64, place: Place) -> Result<()> {
        self.names.push(NameChange::Unlinked {
            ino,
            place,
            is_gone: true,
        });
        self.change.tx.delete_inode(ino)
    }

    fn note_unlinked_below(&mut self, dir: u64) -> Result<()> {
        let mut open = vec![dir];
        let mut links: BTreeMap<u64, u32> = BTreeMap::new();
        while let Some(dir) = open.pop() {
            for (name, ino) in self.change.tx.dirents(dir)? {
                let inode = self.change.stored_inode(ino)?;
                let is_dir = inode.ftype == FType3::Dir;
                if is_dir {
                    open.push(ino);
                }
                let left = links.entry(ino).or_insert(inode.nlink);
                *left = left.saturating_sub(1);
                self.names.push(NameChange::Unlinked {
                    ino,
                    place: (dir, name),
                    is_gone: is_dir || *left == 0,
                });
            }
        }
        Ok(())
    }

    /// Have the file that the shared slices list at `path`: put `file` there if there is none, and
    /// otherwise note that they hold the one that is there. Its content means the same, although
    /// two compressed forms of one Git object can differ. Returns whether it is new here.
    pub fn adopt(&mut self, path: &str, file: Staged) -> Result<bool> {
        let Some(mut inode) = self.find(path)? else {
            self.put(path, file.shared())?;
            return Ok(true);
        };
        let Content::File {
            size,
            payload,
            manifest,
        } = file.content
        else {
            return Err(not_shared(path));
        };
        if inode.ftype != FType3::Reg {
            return Err(not_a_directory(path));
        }
        let is_known = inode.contributed == Some(Contributed::Shared);
        let is_same = inode.remote_payload.as_ref() == Some(&payload);
        if is_known && (is_same || inode.has_extents) {
            return Ok(false);
        }
        inode.contributed = Some(Contributed::Shared);
        if inode.has_extents && !is_same {
            // The bucket keeps other bytes than these, so these stay here.
            inode.remote_payload = None;
            inode.remote_manifest = None;
        } else if !is_same {
            // The snapshot that this content is from is about to give it up.
            inode.size = size;
            inode.remote_payload = Some(payload);
            inode.remote_manifest = manifest.map(Arc::new);
        }
        self.change.tx.put_inode(&inode)?;
        Ok(false)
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
    pub(super) fn insert(
        &mut self,
        path: &str,
        is_dir: bool,
        make: impl FnOnce(&mut TreeChange<'_>, (u64, String)) -> Result<u64>,
    ) -> Result<()> {
        let names: Vec<&str> = path.split('/').collect();
        let is_valid = names.iter().all(|name| validate_entry_name(name).is_ok());
        let split = names.split_last();
        let Some((name, dirs)) = split.filter(|(_, dirs)| is_valid && !dirs.is_empty()) else {
            return Err(not_shared(path));
        };
        if self.obstacle(path)?.is_some() {
            return Err(not_a_directory(path));
        }
        self.remove(path)?;
        let dir = self.vfs.dir_in(&mut self.change, dirs)?;
        let mut parent = self.change.stored_inode(dir)?;
        assert_eq!(parent.ftype, FType3::Dir);
        let ino = make(&mut self.change, (dir, (*name).to_owned()))?;
        let before = self.change.tx.set_entry(dir, name, Some(ino))?;
        assert!(before.is_none() && self.change.places.contains_key(&ino));
        parent.nlink = parent.nlink.saturating_add(u32::from(is_dir));
        self.change.touch_directory(parent)
    }

    /// Give a complete object, whose content has been checked, the name `path`, in place of
    /// whatever is there.
    pub fn put_object(&mut self, path: &str, object: &NewObject, file: NewFile) -> Result<()> {
        self.insert(path, false, |change, place| {
            let mut inode = change.stored_inode(object.ino)?;
            assert!(inode.ftype == FType3::Reg && inode.contributed.is_none());
            inode.mode = file.mode & MODE_MASK;
            inode.size = object.len;
            inode.has_extents = true;
            inode.content_ns = change.now;
            inode.ctime_ns = change.now;
            inode.mtime_ns = file.mtime_ns;
            inode.remote_payload = Some(file.payload);
            inode.remote_manifest = file.manifest.map(Arc::new);
            change.tx.put_inode(&inode)?;
            change.places.insert(inode.ino, place);
            Ok(inode.ino)
        })
    }

    /// Remove the tree `name` in the quarantine directory, and return whether it was there. The
    /// local store may be deleted once the last one has gone.
    pub fn remove_quarantine(&mut self, name: &str) -> Result<bool> {
        let is_name = validate_entry_name(name).is_ok();
        if !is_name || !self.remove(&format!("{QUARANTINE_PATH}/{name}"))? {
            return Ok(false);
        }
        if self.names(QUARANTINE_PATH)?.is_empty() {
            self.change
                .tx
                .update_edits(crate::storage::EditLedger::end_quarantine)?;
        }
        Ok(true)
    }

    /// A value of the daemon, as it is in this change.
    pub fn meta(&self, name: &str) -> Result<Option<Vec<u8>>> {
        self.change.tx.meta(name)
    }

    /// Whether the repository is a tree on the disk, or about to be one. Programs change it there,
    /// and what the daemon changed here alone would be undone by the next pass.
    pub fn is_copied(&self) -> Result<bool> {
        self.change.tx.has_tree(&DiskTree::Repository)
    }

    /// Store a value of the daemon together with the change.
    pub fn put_meta(&mut self, name: &str, value: &[u8]) -> Result<()> {
        self.change.tx.put_meta(name, value)
    }
}

/// A file that is written piece by piece, and has its name only at the end.
pub struct NewObject {
    pub(super) ino: u64,
    pub(super) len: u64,
}

/// What a complete file gets together with its name.
#[derive(Debug, Clone)]
pub struct NewFile {
    /// POSIX mode bits.
    pub mode: u32,
    /// Modification time in nanoseconds since the Unix epoch.
    pub mtime_ns: u64,
    /// How a snapshot stores the content.
    pub payload: InodePayload,
    /// Its chunks, if it has more than one.
    pub manifest: Option<Vec<ChunkRef>>,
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
        self.change_in((Room::Free, 1), change, |tx, _| {
            tx.commit_unsynced().map(drop)
        })
    }

    /// Like [`SpaceVfs::change_shared`], for a change that only removes something. It is possible
    /// on a full volume too.
    pub fn remove_shared<T>(
        &self,
        change: impl FnOnce(&mut SharedChange<'_>) -> Result<Option<T>>,
    ) -> Result<Option<T>> {
        self.change_in((Room::Reserve, 1), change, |tx, _| {
            tx.commit_unsynced().map(drop)
        })
    }

    /// Make a `change` that can add `count` objects by itself, and have `commit` store it.
    pub(super) fn change_in<T>(
        &self,
        (room, count): (Room, u64),
        change: impl FnOnce(&mut SharedChange<'_>) -> Result<Option<T>>,
        commit: impl FnOnce(StoreTx<'_>, &T) -> Result<()>,
    ) -> Result<Option<T>> {
        let _guard = self.lock_metadata();
        let mut shared = SharedChange {
            vfs: self,
            change: self.begin_change(count, room)?,
            names: Vec::new(),
            replaced: Vec::new(),
        };
        let Some(result) = change(&mut shared)? else {
            return Ok(None);
        };
        shared.note_replaced()?;
        let SharedChange { change, names, .. } = shared;
        let (tx, places) = (change.tx, change.places);
        let added: Vec<u64> = places.keys().copied().collect();
        self.note_places(places);
        if let Err(err) = commit(tx, &result) {
            self.forget_places(added);
            return Err(err);
        }
        for name in names {
            self.note_name(name);
        }
        Ok(Some(result))
    }

    fn note_name(&self, name: NameChange) {
        match name {
            NameChange::Unlinked {
                ino,
                place: (dir, name),
                is_gone,
            } => self.unlink_parent_ref(ino, dir, &name, is_gone),
            NameChange::Moved { ino, from, to } => {
                self.move_parent_ref(ino, (from.0, &from.1), (to.0, &to.1));
            }
        }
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

    /// Append `data`, which is one extent, or the last part of the object. If this fails, nothing
    /// was appended, so it can be tried again.
    pub fn append_object(&self, object: &mut NewObject, data: &[u8]) -> Result<()> {
        assert!(data.len() <= LOCAL_EXTENT_BYTES);
        assert!(object.len.is_multiple_of(LOCAL_EXTENT_BYTES as u64));
        // Before the change and not after it: this can fail on a full volume.
        self.store.catch_up()?;
        let mut tx = self.store.begin(Room::Free)?;
        tx.write_extents(object.ino, object.len, data)?;
        tx.commit_unsynced()?;
        object.len += data.len() as u64;
        Ok(())
    }

    /// Read the chunk that a snapshot has at `offset` of a file from the file `ino`, or return
    /// `None` if that has another content there, or none on this host.
    pub fn read_chunk_here(&self, ino: u64, chunk: &ChunkRef) -> Result<Option<Vec<u8>>> {
        chunk.validate()?;
        let len = chunk.len as usize;
        let read = self.store.read_local(ino, chunk.offset, len)?;
        let content = read.and_then(|(_, content)| content);
        Ok(content.filter(|content| Blake3Digest::hash(content) == chunk.blake3))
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

    /// Note that the shared slices hold these files as they were captured. Each is given with its
    /// `content_ns` of then, and one that was changed since is left alone.
    pub fn note_shared(&self, files: &[(u64, u64)]) -> Result<()> {
        for batch in files.chunks(crate::limits::FLUSHED_BATCH_FILES) {
            let _guard = self.lock_metadata();
            let mut tx = self.store.begin(Room::Reserve)?;
            for (ino, content_ns) in batch {
                let inode = tx.inode(*ino)?;
                let inode = inode.filter(|inode| inode.content_ns == *content_ns);
                if let Some(mut inode) = inode {
                    if inode.contributed != Some(Contributed::Shared) {
                        inode.contributed = Some(Contributed::Shared);
                        tx.put_inode(&inode)?;
                    }
                }
            }
            // Without it, the next publication compares the file with the root again.
            tx.commit_unsynced()?;
        }
        self.store.catch_up()
    }

    /// Note that the shared slices do not hold these files after all, and where they are stored
    /// instead. This host has them to publish then, unless they have changed since.
    pub fn renounce_shared(&self, inos: &[u64], state: Option<Contributed>) -> Result<()> {
        assert_ne!(state, Some(Contributed::Shared));
        for batch in inos.chunks(crate::limits::FLUSHED_BATCH_FILES) {
            let _guard = self.lock_metadata();
            let mut tx = self.store.begin(Room::Reserve)?;
            for ino in batch {
                let inode = tx.inode(*ino)?;
                let inode = inode.filter(|it| it.contributed == Some(Contributed::Shared));
                if let Some(mut inode) = inode {
                    inode.contributed = state;
                    tx.put_inode(&inode)?;
                }
            }
            tx.update_edits(|edits| edits.mark(&EditMark::Area(UnpublishedArea::Repo)))?;
            tx.commit_unsynced()?;
        }
        Ok(())
    }

    /// Note where files are stored beside the snapshots of this host's workspaces, or that they
    /// are not. Those that are gone are left out.
    pub fn set_contributed(&self, inos: &[u64], state: Option<Contributed>) -> Result<()> {
        for batch in inos.chunks(crate::limits::FLUSHED_BATCH_FILES) {
            let _guard = self.lock_metadata();
            let mut tx = self.store.begin(Room::Reserve)?;
            for ino in batch {
                if let Some(mut inode) = tx.inode(*ino)? {
                    if inode.contributed != state {
                        inode.contributed = state;
                        tx.put_inode(&inode)?;
                    }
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
