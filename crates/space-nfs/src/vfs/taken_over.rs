//! Changes that programs have made to the files of a [local copy](space_core::local_copy), and
//! that go from the disk into the store.
//!
//! A change is stored as if a client had made it: under the same checks, with the same edit marks
//! and names. What the store notes of the file on the disk is in the same transaction, so a crash
//! never leaves a file that counts as stored although its content is not.
//!
//! New content always gets a new inode. So a snapshot that is being read is not disturbed, and
//! nobody waits for the lock of a file. Of hard links, each name becomes a file of its own.

mod content;
mod trees;

pub use content::DiskContent;
pub use trees::WrittenFile;

use super::{contributed::SharedChange, validate_entry_name, SpaceVfs, WriteKind};
use crate::{
    limits::{PATH_DEPTH_MAX, TAKEN_BATCH_BYTES, TAKEN_BATCH_FILES},
    proto::FType3,
    stability::Touched,
    storage::{Contributed, DiskTree, OnDisk, Room, StoreTx, StoredInode},
};
use content::Held;
use space_core::{
    limits::MODE_MASK,
    local_copy::{DiskKind, DiskTime, Noted, Part, TreeRules, TreeState},
    shared::{classify_repo_path, RepoPath},
    slices::SpaceIgnore,
    Result, SpaceError,
};

/// A file on the disk that the store has to take over.
#[derive(Debug)]
pub struct DiskFile<'v> {
    /// Path relative to the tree.
    pub path: String,
    /// What to note of it: its attributes from around the reading, and not those of a listing. If
    /// it did not keep still, they are those from before the reading, and it is not settled.
    pub noted: Noted,
    /// What it is.
    pub is: OnDiskAs<'v>,
}

/// What a file on the disk is.
#[derive(Debug)]
pub enum OnDiskAs<'v> {
    /// A directory. What is below it is taken over by itself.
    Dir,
    /// A symbolic link to this target.
    Symlink(String),
    /// A regular file, with what [`SpaceVfs::read_from_disk`] has read of it.
    File(DiskContent<'v>),
}

impl OnDiskAs<'_> {
    const fn kind(&self) -> DiskKind {
        match self {
            Self::Dir => DiskKind::Dir,
            Self::Symlink(_) => DiskKind::Symlink,
            Self::File(_) => DiskKind::File,
        }
    }

    const fn memory_bytes(&self) -> u64 {
        match self {
            Self::File(content) => content.memory_bytes(),
            Self::Dir | Self::Symlink(_) => 0,
        }
    }
}

/// Changes of one tree that take effect together: first the removals, then the files, both in
/// their order.
#[derive(Debug)]
pub struct TakeOver<'v> {
    tree: DiskTree,
    remove: Vec<String>,
    store: Vec<DiskFile<'v>>,
    bytes: u64,
}

impl<'v> TakeOver<'v> {
    /// No change yet.
    #[must_use]
    pub const fn new(tree: DiskTree) -> Self {
        Self {
            tree,
            remove: Vec::new(),
            store: Vec::new(),
            bytes: 0,
        }
    }

    /// Remove the name `path` of the tree. What is below a directory has to go before it.
    pub fn remove(&mut self, path: impl Into<String>) {
        self.remove.push(path.into());
    }

    /// Store `file` under its name, in place of what is there. Its directory has to be in the
    /// store, or come before it.
    pub fn store(&mut self, file: DiskFile<'v>) {
        self.bytes = self.bytes.saturating_add(file.is.memory_bytes());
        self.store.push(file);
    }

    /// Whether there is nothing to do.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.remove.is_empty() && self.store.is_empty()
    }

    /// Whether changes that need not take effect together should go on in another transaction.
    #[must_use]
    pub const fn is_full(&self) -> bool {
        let files = self.remove.len() + self.store.len();
        files >= TAKEN_BATCH_FILES || self.bytes >= TAKEN_BATCH_BYTES
    }
}

/// What has become of the changes of a [`TakeOver`]. Paths are relative to the tree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TakenOver {
    /// Names whose content, mode or modification time is another one now, or that are gone. A file
    /// that was only read once more is not among them.
    pub edited: Vec<String>,
    /// Names in the repository where nothing is stored, such as the worktree of a workspace that
    /// this host does not hold. The store is as it was there, and nothing is noted.
    pub left_out: Vec<String>,
}

/// One transaction with changes of a tree.
struct Taking<'a, 'v> {
    vfs: &'v SpaceVfs,
    tree: &'a DiskTree,
    ignore: &'a SpaceIgnore,
    placement: u64,
    done: TakenOver,
}

/// The time as the store keeps it. One before 1970 becomes the first moment that it knows.
fn nanos(time: DiskTime) -> u64 {
    let seconds = u64::try_from(time.seconds).unwrap_or(0);
    let rest = if time.seconds < 0 { 0 } else { time.nanos };
    let nanos = seconds.saturating_mul(1_000_000_000);
    nanos.saturating_add(u64::from(rest))
}

fn invalid(path: &str, what: &str) -> SpaceError {
    SpaceError::Validation {
        reason: format!("'{path}' of the local copy {what}; nothing was taken over"),
    }
}

const fn rules<'a>(tree: &DiskTree, ignore: &'a SpaceIgnore) -> TreeRules<'a> {
    match tree {
        DiskTree::Repository => TreeRules::Repository,
        DiskTree::Workspace(_) => TreeRules::Workspace(ignore),
    }
}

/// The path in the Space of the file at `path` in `tree`, if a store can have such a file.
fn checked_path(tree: &DiskTree, ignore: &SpaceIgnore, path: &str) -> Result<String> {
    if path
        .split('/')
        .any(|name| validate_entry_name(name).is_err())
    {
        return Err(invalid(path, "has a name that cannot be stored"));
    }
    if matches!(rules(tree, ignore).part(path), Part::Foreign(_)) {
        return Err(invalid(path, "is where nothing is stored"));
    }
    let full = format!("{}/{path}", tree.path());
    if full.split('/').count() > PATH_DEPTH_MAX {
        return Err(invalid(path, "is in too many directories"));
    }
    Ok(full)
}

/// The directory of a path in the Space.
fn parent(full: &str) -> &str {
    full.rsplit_once('/').map_or("", |(dir, _)| dir)
}

const fn file_type(kind: DiskKind) -> Option<FType3> {
    match kind {
        DiskKind::File => Some(FType3::Reg),
        DiskKind::Dir => Some(FType3::Dir),
        DiskKind::Symlink => Some(FType3::Lnk),
        DiskKind::Special => None,
    }
}

/// Whether a path in the Space is that of an object or a pack of Git. Its name says what is in
/// it.
fn is_object(full: &str) -> bool {
    let path = full.strip_prefix("repo/").map(classify_repo_path);
    matches!(
        path,
        Some(RepoPath::GitObject(_) | RepoPath::GitPack { .. })
    )
}

/// Fail unless `noted` can be the state of what was read.
fn check_noted(file: &DiskFile<'_>) -> Result<()> {
    if file.noted.state.kind != file.is.kind() {
        return Err(invalid(&file.path, "is not of the noted type"));
    }
    let read = match &file.is {
        OnDiskAs::Symlink(target) if target.is_empty() || target.contains('\0') => {
            return Err(invalid(&file.path, "is a link without a valid target"));
        }
        OnDiskAs::Dir | OnDiskAs::Symlink(_) => return Ok(()),
        OnDiskAs::File(content) => content.bytes_read(),
    };
    // One that does not keep still can have become shorter, and is read again.
    if file.noted.is_settled && read != file.noted.state.size {
        return Err(invalid(&file.path, "was not read completely"));
    }
    Ok(())
}

impl SharedChange<'_> {
    /// Number that notes about files in `tree` have, if the tree is in a state that `allows` it.
    fn placement(&self, tree: &DiskTree, allows: fn(TreeState) -> bool) -> Result<u64> {
        let record = self.change.tx.tree_record(tree)?;
        let record = record.filter(|record| allows(record.state));
        record
            .map(|record| record.placement)
            .ok_or_else(|| SpaceError::Validation {
                reason: format!(
                    "the local copy of '{}' is not complete; nothing was taken over",
                    tree.path()
                ),
            })
    }

    /// Make the file at `full`, which has other names too, a file of its own with the same
    /// content.
    fn separate(&mut self, full: &str, linked: &StoredInode) -> Result<StoredInode> {
        assert!(linked.nlink > 1 && linked.ftype != FType3::Dir);
        self.insert(full, false, |change, place| {
            let mut inode = change.new_inode(linked.ftype, linked.mode)?;
            inode = StoredInode {
                ino: inode.ino,
                nlink: 1,
                on_disk: None,
                ..linked.clone()
            };
            if inode.has_extents {
                change.tx.copy_extents(linked.ino, inode.ino, inode.size)?;
            }
            change.tx.put_inode(&inode)?;
            change.places.insert(inode.ino, place);
            Ok(inode.ino)
        })?;
        self.known(full)
    }
}

impl Taking<'_, '_> {
    /// The path in the Space of a name that may be changed, or `None` for one that is left out.
    fn writable(&mut self, path: &str, is_noted_only: bool) -> Result<Option<String>> {
        let full = checked_path(self.tree, self.ignore, path)?;
        let is_allowed = self.vfs.check_write_allowed(&full, WriteKind::TakenOver);
        if is_allowed.is_ok() || is_noted_only {
            return Ok(Some(full));
        }
        match self.tree {
            DiskTree::Workspace(workspace) => Err(SpaceError::Conflict {
                reason: format!(
                    "this host does not hold workspace '{workspace}' any more; nothing was taken \
                     over from its local copy"
                ),
            }),
            // The state of Git is one transaction, and must not fail for a foreign worktree.
            DiskTree::Repository => {
                self.done.left_out.push(path.to_owned());
                Ok(None)
            }
        }
    }

    fn remove(&mut self, change: &mut SharedChange<'_>, path: &str) -> Result<()> {
        let Some(full) = self.writable(path, false)? else {
            return Ok(());
        };
        let Some(inode) = change.inode(&full)? else {
            return Ok(());
        };
        // What was never on the disk cannot have been deleted there.
        let is_noted = |on_disk: OnDisk| on_disk.placement == self.placement;
        if !inode.on_disk.is_some_and(is_noted) {
            return Err(invalid(path, "was never on the disk"));
        }
        if inode.ftype == FType3::Dir {
            if self.waits_for_the_disk(change, path)? {
                // Git deletes a directory as soon as it is empty. The daemon writes what is in it
                // to the disk, and so this directory.
                let inode = StoredInode {
                    on_disk: None,
                    ..inode
                };
                return change.change.tx.put_inode(&inode);
            }
            self.check_empty(change, path)?;
        }
        let is_edit = !change.is_attribute_file(&full)?;
        change.remove(&full)?;
        if is_edit {
            self.done.edited.push(path.to_owned());
        }
        Ok(())
    }

    /// Whether the directory at `path` has only what the daemon still has to write to the disk:
    /// its refs, and objects from elsewhere that were not there yet.
    fn waits_for_the_disk(&self, change: &SharedChange<'_>, path: &str) -> Result<bool> {
        let rules = rules(self.tree, self.ignore);
        let full = format!("{}/{path}", self.tree.path());
        let names = change.names(&full)?;
        for name in &names {
            let waits = match rules.part(&format!("{path}/{name}")) {
                Part::Daemon => true,
                Part::Object => {
                    let on_disk = change.known(&format!("{full}/{name}"))?.on_disk;
                    on_disk.is_none_or(|it| it.placement != self.placement)
                }
                Part::File | Part::GitState | Part::Skipped | Part::Foreign(_) => false,
            };
            if !waits {
                return Ok(false);
            }
        }
        Ok(!names.is_empty())
    }

    /// Fail if the directory at `path` still has something. What passes skip, such as ignored
    /// files of an earlier mount, goes with it, and so do attribute files of macOS that were not
    /// written to the disk because Git would have found them.
    fn check_empty(&self, change: &SharedChange<'_>, path: &str) -> Result<()> {
        let rules = rules(self.tree, self.ignore);
        let dir = format!("{}/{path}", self.tree.path());
        for name in change.names(&dir)? {
            let is_skipped = rules.part(&format!("{path}/{name}")) == Part::Skipped;
            if !is_skipped && !self.is_only_in_store(change, &dir, &name)? {
                return Err(invalid(path, "is not empty in the store"));
            }
        }
        Ok(())
    }

    /// Whether the file `name` in the directory `dir` was kept from the disk as an attribute file.
    fn is_only_in_store(&self, change: &SharedChange<'_>, dir: &str, name: &str) -> Result<bool> {
        let full = format!("{dir}/{name}");
        if !SpaceVfs::hides_attribute_files(dir) || !change.is_attribute_file(&full)? {
            return Ok(false);
        }
        let on_disk = change.inode(&full)?.and_then(|inode| inode.on_disk);
        Ok(on_disk.is_none_or(|on_disk| on_disk.placement != self.placement))
    }

    fn store(&mut self, change: &mut SharedChange<'_>, file: &DiskFile<'_>) -> Result<()> {
        check_noted(file)?;
        let is_dir = matches!(file.is, OnDiskAs::Dir);
        // The directories that hold the parts of a Space are always there.
        let is_container = is_dir
            && *self.tree == DiskTree::Repository
            && matches!(file.path.as_str(), ".git" | ".git/worktrees");
        let Some(full) = self.writable(&file.path, is_container)? else {
            return Ok(());
        };
        let there = change.inode(&full)?;
        let there_is_dir = there.as_ref().map(|inode| inode.ftype == FType3::Dir);
        if is_container && there_is_dir != Some(true) {
            return Err(invalid(&file.path, "is no directory in the store"));
        }
        if let Some(inode) = there.filter(|inode| is_same(inode, &file.is)) {
            return self.note(change, &full, inode, file);
        }
        if matches!(&file.is, OnDiskAs::File(content) if matches!(content.held, Held::Same { .. }))
        {
            return Err(SpaceError::Conflict {
                reason: format!("'{full}' has changed in the store while it was read"),
            });
        }
        if there_is_dir == Some(true) {
            self.check_empty(change, &file.path)?;
        }
        let dir = change.inode(parent(&full))?;
        if !dir.is_some_and(|dir| dir.ftype == FType3::Dir) {
            return Err(invalid(&file.path, "has no directory in the store"));
        }
        let had_attributes = change.is_attribute_file(&full)? || !change.exists(&full)?;
        self.create(change, &full, file)?;
        if !had_attributes || !change.is_attribute_file(&full)? {
            self.done.edited.push(file.path.clone());
        }
        Ok(())
    }

    /// Note the state of a file whose content the store has already, and take over its mode and
    /// modification time.
    fn note(
        &mut self,
        change: &mut SharedChange<'_>,
        full: &str,
        mut inode: StoredInode,
        file: &DiskFile<'_>,
    ) -> Result<()> {
        let state = &file.noted.state;
        let on_disk = Some(OnDisk {
            placement: self.placement,
            noted: file.noted,
        });
        let (mode, mtime_ns) = (state.mode & MODE_MASK, nanos(state.mtime));
        // The time of a directory says when its entries changed in the store.
        let is_dir = inode.ftype == FType3::Dir;
        let is_edit = inode.mode != mode || !is_dir && inode.mtime_ns != mtime_ns;
        if !is_edit && inode.on_disk == on_disk {
            return Ok(());
        }
        if !is_dir && inode.nlink > 1 {
            inode = change.separate(full, &inode)?;
        }
        inode.on_disk = on_disk;
        if is_edit {
            inode.mode = mode;
            if !is_dir {
                inode.mtime_ns = mtime_ns;
            }
            inode.ctime_ns = change.change.now.max(inode.ctime_ns.saturating_add(1));
            // Git renews the time of an object that it finds there, and the daemon gives one that
            // it brings the time of that moment. Neither is work that somebody has to store, and
            // neither are extended attributes.
            if !is_object(full) && !change.is_attribute_file(full)? {
                self.done.edited.push(file.path.clone());
            }
        }
        change.change.tx.put_inode(&inode)
    }

    /// Give the name to a new inode, in place of what has it.
    fn create(&self, change: &mut SharedChange<'_>, full: &str, file: &DiskFile<'_>) -> Result<()> {
        let state = &file.noted.state;
        let ftype = file_type(state.kind).ok_or_else(|| invalid(&file.path, "has no content"))?;
        let is_dir = ftype == FType3::Dir;
        // The daemon has given Git a pack of another host, and Git has written it to the disk.
        let is_foreign_pack = self.vfs.is_foreign_pack(full);
        change.insert(full, is_dir, |change, place| {
            let mut inode = match &file.is {
                OnDiskAs::File(content) => match &content.held {
                    Held::Staged(object) => change.stored_inode(object.ino)?,
                    Held::Memory(_) | Held::Same { .. } => change.new_inode(ftype, state.mode)?,
                },
                OnDiskAs::Dir | OnDiskAs::Symlink(_) => change.new_inode(ftype, state.mode)?,
            };
            match &file.is {
                OnDiskAs::Dir => change.tx.put_dirents(inode.ino, &[].into())?,
                OnDiskAs::Symlink(target) => {
                    inode.size = target.len() as u64;
                    inode.symlink_target = Some(target.clone());
                }
                OnDiskAs::File(content) => {
                    if let Held::Memory(data) = &content.held {
                        change.tx.write_extents(inode.ino, 0, data)?;
                    }
                    inode.size = content.len();
                    inode.nlink = 1;
                    inode.change_content(change.now);
                }
            }
            inode.mode = state.mode & MODE_MASK;
            inode.ctime_ns = change.now;
            if is_foreign_pack {
                inode.contributed = Some(Contributed::Unneeded);
            }
            if !is_dir {
                inode.mtime_ns = nanos(state.mtime);
            }
            inode.on_disk = Some(OnDisk {
                placement: self.placement,
                noted: file.noted,
            });
            change.tx.put_inode(&inode)?;
            change.places.insert(inode.ino, place);
            Ok(inode.ino)
        })
    }
}

/// Whether the store has at `inode` what the disk has, apart from mode and times.
fn is_same(inode: &StoredInode, disk: &OnDiskAs<'_>) -> bool {
    match disk {
        OnDiskAs::Dir => inode.ftype == FType3::Dir,
        OnDiskAs::Symlink(target) => {
            inode.ftype == FType3::Lnk && inode.symlink_target.as_ref() == Some(target)
        }
        OnDiskAs::File(content) => match content.held {
            Held::Same { ino, content_ns } => {
                (inode.ino, inode.content_ns) == (ino, content_ns) && inode.ftype == FType3::Reg
            }
            Held::Memory(_) | Held::Staged(_) => false,
        },
    }
}

impl SpaceVfs {
    /// Take changes of the disk over in one transaction, with the edit marks that a client's would
    /// set. If this fails, the store is as it was, unless the error is one of the disk below the
    /// store, which takes no more changes then.
    ///
    /// Fails with `Validation` for a tree that is neither placed nor lost, for a name that has no
    /// directory, for a directory that is not empty, and for the removal of a name that this copy
    /// has never had on the disk. Fails with `Conflict` for a workspace that is fenced or released,
    /// but not while its lease waits to be checked: nothing leaves this host by this.
    ///
    /// The change is not durable yet. A power failure can undo it with all later ones, and the
    /// next pass finds it again. Whoever deletes a file waits for
    /// [`crate::EncryptedLocalStore::synced`] first.
    pub fn take_over(&self, mut change: TakeOver<'_>) -> Result<TakenOver> {
        if change.is_empty() {
            return Ok(TakenOver::default());
        }
        let bytes = change.bytes.max(1);
        let done = self.with_space(bytes, || self.take_over_once(&change))?;
        for file in &mut change.store {
            if let OnDiskAs::File(content) = &mut file.is {
                content.has_name = !done.left_out.contains(&file.path);
            }
        }
        Ok(done)
    }

    fn take_over_once(&self, taken: &TakeOver<'_>) -> Result<TakenOver> {
        // Before the change and not after it: this can fail on a full volume.
        self.store.catch_up()?;
        let ignore = self.current_ignore();
        // Something can always be deleted.
        let is_removal = taken.store.is_empty();
        let room = if is_removal {
            Room::Reserve
        } else {
            Room::Free
        };
        let count = (taken.store.len() as u64).max(1);
        let work = |change: &mut SharedChange<'_>| {
            let mut taking = Taking {
                vfs: self,
                tree: &taken.tree,
                ignore: &ignore,
                placement: change.placement(&taken.tree, TreeState::is_read)?,
                done: TakenOver::default(),
            };
            let tx = &change.change.tx;
            tx.make_room_for_inodes(taken.store.len())?;
            for path in &taken.remove {
                taking.remove(change, path)?;
            }
            for file in &taken.store {
                taking.store(change, file)?;
            }
            Ok(Some(taking.done))
        };
        let commit = |tx: StoreTx<'_>, done: &TakenOver| {
            if done.edited.is_empty() {
                return tx.commit_unsynced().map(drop);
            }
            let tree = taken.tree.path();
            let edited = done.edited.iter().map(|path| format!("{tree}/{path}"));
            self.commit_edit(tx, &edited.collect::<Vec<_>>(), Touched::Other)
        };
        let done = self.change_in((room, count), work, commit)?;
        Ok(done.unwrap_or_default())
    }
}

#[cfg(test)]
mod tests;
