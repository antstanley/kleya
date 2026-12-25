//! Trees that are built out of sight and then appear at once.
//!
//! A stored snapshot has many files. Nobody may see it halfway: a program would take a file that
//! is still to come for a missing one, and the kernel would remember that. A tree is therefore
//! built in memory. One transaction of the local store then links it, together with the end of
//! whatever it replaces, so that a failure at any point leaves nothing behind.

use super::{ParentMap, SpaceVfs};
use crate::{
    proto::FType3,
    storage::{lacks_inode, Contributed, Room, StoreTx, StoredInode, ROOT_INO},
};
use space_core::{
    limits::{FILE_BYTES_MAX, MODE_MASK},
    model::{ChunkRef, InodePayload, WorkspaceName},
    Result, SpaceError,
};
use std::{
    collections::BTreeMap,
    sync::{Arc, MutexGuard, PoisonError},
};
use tracing::warn;

/// Where the trees of fenced workspaces are kept.
const QUARANTINE_DIR: [&str; 2] = ["ws", ".quarantine"];

/// An object, with all that is in it, that is not in the local store yet.
#[derive(Debug)]
pub struct Staged {
    pub(super) mode: u32,
    /// Modification time of a file or symbolic link, or `None` for the time of the change.
    mtime_ns: Option<u64>,
    /// Which host it comes from.
    contributed: Option<Contributed>,
    pub(super) content: Content,
}

#[derive(Debug)]
pub(super) enum Content {
    /// A file whose content is stored on this host.
    Local {
        data: Vec<u8>,
        /// How a snapshot stores the content, if that is known.
        stored: Option<(InodePayload, Option<Vec<ChunkRef>>)>,
    },
    File {
        size: u64,
        payload: InodePayload,
        manifest: Option<Vec<ChunkRef>>,
    },
    Symlink(String),
    Dir(BTreeMap<String, Staged>),
}

impl Staged {
    const fn new(mode: u32, content: Content) -> Self {
        Self {
            mode,
            mtime_ns: None,
            contributed: None,
            content,
        }
    }

    /// The same file or symbolic link with this modification time. The time of a directory always
    /// says when its entries changed here.
    #[must_use]
    pub const fn with_mtime(mut self, mtime_ns: u64) -> Self {
        self.mtime_ns = Some(mtime_ns);
        self
    }

    /// The same file as one that the shared slices hold.
    #[must_use]
    pub const fn shared(mut self) -> Self {
        self.contributed = Some(Contributed::Shared);
        self
    }

    /// A file with this content.
    #[must_use]
    pub const fn local(mode: u32, data: Vec<u8>) -> Self {
        let content = Content::Local { data, stored: None };
        Self::new(mode, content)
    }

    /// A Git object with this content, which another host has contributed. `stored` says how its
    /// snapshot stores it.
    #[must_use]
    pub const fn contributed(
        mode: u32,
        data: Vec<u8>,
        stored: (InodePayload, Option<Vec<ChunkRef>>),
    ) -> Self {
        let content = Content::Local {
            data,
            stored: Some(stored),
        };
        let mut object = Self::new(mode, content);
        object.contributed = Some(Contributed::Unneeded);
        object
    }

    /// A file with this content. `stored` says how a snapshot stores it.
    #[must_use]
    pub const fn stored(mode: u32, data: Vec<u8>, stored: InodePayload) -> Self {
        let content = Content::Local {
            data,
            stored: Some((stored, None)),
        };
        Self::new(mode, content)
    }

    /// A file whose content is read from its remote `payload` when it is needed.
    pub fn file(
        mode: u32,
        size: u64,
        payload: InodePayload,
        manifest: Option<Vec<ChunkRef>>,
    ) -> Result<Self> {
        if size > FILE_BYTES_MAX {
            return Err(SpaceError::Validation {
                reason: format!("a file of {size} bytes is larger than {FILE_BYTES_MAX} bytes"),
            });
        }
        let content = Content::File {
            size,
            payload,
            manifest,
        };
        Ok(Self::new(mode, content))
    }

    /// A symbolic link.
    pub fn symlink(mode: u32, target: String) -> Result<Self> {
        if target.is_empty() {
            return Err(SpaceError::Validation {
                reason: "a symbolic link needs a target".into(),
            });
        }
        let content = Content::Symlink(target);
        Ok(Self::new(mode, content))
    }

    /// A directory that holds `children`.
    #[must_use]
    pub const fn dir(mode: u32, children: BTreeMap<String, Self>) -> Self {
        let content = Content::Dir(children);
        Self::new(mode, content)
    }

    /// Number of objects in this tree.
    pub(super) fn count(&self) -> u64 {
        match &self.content {
            Content::File { .. } | Content::Local { .. } | Content::Symlink(_) => 1,
            Content::Dir(children) => 1 + children.values().map(Self::count).sum::<u64>(),
        }
    }
}

/// A change of the served tree that takes effect as a whole.
pub(super) struct TreeChange<'s> {
    pub(super) tx: StoreTx<'s>,
    /// Time of the change.
    pub(super) now: u64,
    owner: (u32, u32),
    /// Inode numbers that were set aside for this change.
    pub(super) free: std::ops::Range<u64>,
    /// Directory and name of each new object.
    pub(super) places: ParentMap,
    /// Whether new files are artifacts, which are complete and do not change any more.
    pub(super) publishes: bool,
}

impl TreeChange<'_> {
    pub(super) fn new_inode(&mut self, ftype: FType3, mode: u32) -> Result<StoredInode> {
        let ino = self.free.next().ok_or_else(|| SpaceError::Validation {
            reason: "a tree has more objects than were counted".into(),
        })?;
        assert!(ino > ROOT_INO);
        Ok(StoredInode::new(ino, ftype, mode, self.owner, self.now))
    }

    /// Add a new object, which `place` names, and return its number.
    pub(super) fn add(&mut self, staged: Staged, place: (u64, String)) -> Result<u64> {
        let mtime_ns = staged.mtime_ns.unwrap_or(self.now);
        let ino = match staged.content {
            Content::Local { data, stored } => {
                let mut inode = self.new_inode(FType3::Reg, staged.mode)?;
                inode.size = data.len() as u64;
                inode.has_extents = true;
                inode.content_ns = self.now;
                inode.contributed = staged.contributed;
                inode.artifact_published = self.publishes;
                inode.mtime_ns = mtime_ns;
                if let Some((payload, manifest)) = stored {
                    inode.remote_payload = Some(payload);
                    inode.remote_manifest = manifest.map(Arc::new);
                }
                self.tx.put_inode(&inode)?;
                self.tx.write_extents(inode.ino, 0, &data)?;
                inode.ino
            }
            Content::File {
                size,
                payload,
                manifest,
            } => {
                let mut inode = self.new_inode(FType3::Reg, staged.mode)?;
                inode.size = size;
                inode.contributed = staged.contributed;
                inode.mtime_ns = mtime_ns;
                inode.remote_payload = Some(payload);
                inode.remote_manifest = manifest.map(Arc::new);
                inode.artifact_published = self.publishes;
                self.tx.put_inode(&inode)?;
                inode.ino
            }
            Content::Symlink(target) => {
                let mut inode = self.new_inode(FType3::Lnk, staged.mode)?;
                inode.size = target.len() as u64;
                inode.symlink_target = Some(target);
                inode.mtime_ns = mtime_ns;
                self.tx.put_inode(&inode)?;
                inode.ino
            }
            Content::Dir(children) => {
                let dir = self.new_inode(FType3::Dir, staged.mode)?;
                let ino = dir.ino;
                self.fill(dir, children)?;
                ino
            }
        };
        self.places.insert(ino, place);
        Ok(ino)
    }

    /// Give the directory `dir`, which is empty, the content `children`.
    fn fill(&mut self, mut dir: StoredInode, children: BTreeMap<String, Staged>) -> Result<()> {
        let is_dir = |child: &&Staged| matches!(child.content, Content::Dir(_));
        dir.nlink = dir_links(children.values().filter(is_dir).count());
        let mut entries = BTreeMap::new();
        for (name, child) in children {
            let ino = self.add(child, (dir.ino, name.clone()))?;
            entries.insert(name, ino);
        }
        self.put_directory(dir, &entries)
    }

    /// Store a directory whose entries have changed, and say so in its times.
    ///
    /// The kernel keeps what it knows of a directory, also which names are missing, until the
    /// modification time moves.
    pub(super) fn put_directory(
        &mut self,
        dir: StoredInode,
        entries: &BTreeMap<String, u64>,
    ) -> Result<()> {
        self.tx.put_dirents(dir.ino, entries)?;
        self.touch_directory(dir)
    }

    /// Store a directory of which one entry has changed.
    pub(super) fn touch_directory(&mut self, mut dir: StoredInode) -> Result<()> {
        assert_eq!(dir.ftype, FType3::Dir);
        let now = self.now.max(dir.ctime_ns.saturating_add(1));
        dir.mtime_ns = now;
        dir.ctime_ns = now;
        self.tx.put_inode(&dir)
    }

    pub(super) fn stored_inode(&self, ino: u64) -> Result<StoredInode> {
        self.tx.inode(ino)?.ok_or_else(|| lacks_inode(ino))
    }

    fn workspaces(&self, ws_ino: u64) -> Result<Workspaces> {
        Ok(Workspaces {
            dir: self.stored_inode(ws_ino)?,
            entries: self.tx.dirents(ws_ino)?,
        })
    }

    /// The directory of a workspace that this mount has shown before.
    fn shown_workspace(
        &self,
        parent: &Workspaces,
        workspace: &WorkspaceName,
    ) -> Result<Option<StoredInode>> {
        let Some(ino) = parent.entries.get(workspace.as_str()) else {
            return Ok(None);
        };
        let shown = self.stored_inode(*ino)?;
        if shown.ftype != FType3::Dir {
            return Err(SpaceError::Validation {
                reason: format!("'ws/{workspace}' is not a directory"),
            });
        }
        Ok(Some(shown))
    }

    /// Let a new directory `name` in `quarantine` take the content of `dir`.
    fn move_content(&mut self, dir: &StoredInode, quarantine: u64, name: &str) -> Result<()> {
        let mut entries = self.tx.dirents(quarantine)?;
        if name.is_empty() || name.contains('/') || entries.contains_key(name) {
            return Err(SpaceError::AlreadyExists {
                key: format!("ws/.quarantine/{name}"),
            });
        }
        let mut parent = self.stored_inode(quarantine)?;
        let mut target = self.new_inode(FType3::Dir, dir.mode)?;
        target.nlink = dir.nlink;
        entries.insert(name.to_owned(), target.ino);
        parent.nlink = parent.nlink.saturating_add(1);
        self.places
            .insert(target.ino, (quarantine, name.to_owned()));
        let content = self.tx.dirents(dir.ino)?;
        self.put_directory(target, &content)?;
        self.tx.put_dirents(dir.ino, &BTreeMap::new())?;
        self.put_directory(parent, &entries)
    }

    /// Put `tree` where `workspace` is, into the directory that is `shown` there already, if any,
    /// and is empty.
    fn show(
        &mut self,
        parent: &mut Workspaces,
        shown: Option<StoredInode>,
        workspace: &WorkspaceName,
        tree: Staged,
    ) -> Result<()> {
        let name = workspace.as_str().to_owned();
        let Some(mut dir) = shown else {
            let ino = self.add(tree, (parent.dir.ino, name.clone()))?;
            parent.entries.insert(name, ino);
            parent.dir.nlink = parent.dir.nlink.saturating_add(1);
            return Ok(());
        };
        let Content::Dir(children) = tree.content else {
            return Err(SpaceError::Validation {
                reason: format!("the tree of workspace '{workspace}' is not a directory"),
            });
        };
        assert_eq!(parent.entries.get(&name), Some(&dir.ino));
        dir.mode = tree.mode & MODE_MASK;
        self.fill(dir, children)
    }
}

/// The directory `ws` while its entries change.
struct Workspaces {
    dir: StoredInode,
    entries: BTreeMap<String, u64>,
}

impl SpaceVfs {
    /// Let `tree` take the place of a workspace, which can be written to from then on. What `and`
    /// stores is part of the same change.
    ///
    /// If this fails, the workspace stays as it was and is read-only. The old content is deleted,
    /// so a file that is still open in it is stale. The directory itself stays the same one,
    /// because programs may be inside it.
    pub fn publish_workspace(
        &self,
        tree: Staged,
        workspace: &WorkspaceName,
        and: impl FnOnce(&mut StoreTx<'_>) -> Result<()>,
    ) -> Result<()> {
        let _guard = self.lock_metadata();
        let change = self.replace_content(tree, workspace, and)?;
        // Nothing can be changed while the lock is held, so this lets nobody in early. But a
        // program that finds the workspace has to find it writable.
        self.allow_writes(workspace);
        let done = self.commit_change(change);
        if done.is_err() {
            self.forbid_writes(workspace);
        }
        done
    }

    /// Let `tree` take the place of a workspace, as [`SpaceVfs::publish_workspace`] does, but
    /// leave it read-only.
    pub fn show_workspace(
        &self,
        tree: Staged,
        workspace: &WorkspaceName,
        and: impl FnOnce(&mut StoreTx<'_>) -> Result<()>,
    ) -> Result<()> {
        let _guard = self.lock_metadata();
        self.forbid_writes(workspace);
        let change = self.replace_content(tree, workspace, and)?;
        self.commit_change(change)
    }

    fn replace_content(
        &self,
        tree: Staged,
        workspace: &WorkspaceName,
        and: impl FnOnce(&mut StoreTx<'_>) -> Result<()>,
    ) -> Result<TreeChange<'_>> {
        let mut change = self.begin_change(tree.count(), Room::Free)?;
        let ws_ino = self.dir_in(&mut change, &["ws"])?;
        let mut parent = change.workspaces(ws_ino)?;
        let shown = change.shown_workspace(&parent, workspace)?;
        if let Some(dir) = &shown {
            change.tx.delete_contents(dir.ino, change.now)?;
        }
        change.show(&mut parent, shown, workspace, tree)?;
        change.put_directory(parent.dir, &parent.entries)?;
        and(&mut change.tx)?;
        Ok(change)
    }

    /// Fence `workspace`, move its content as it is now to `ws/.quarantine/<name>`, and show
    /// `winner` in its place, or nothing if there is none. What `and` stores is part of the same
    /// change.
    ///
    /// If this fails, the workspace keeps its content and is read-only.
    pub fn quarantine_workspace(
        &self,
        workspace: &WorkspaceName,
        name: &str,
        winner: Option<Staged>,
        and: impl FnOnce(&mut StoreTx<'_>) -> Result<()>,
    ) -> Result<()> {
        self.fence_workspace(workspace);
        let _guard = self.lock_metadata();
        // One more for the directory that takes the old content.
        let count = winner.as_ref().map_or(0, Staged::count) + 1;
        // Edits must get out of the way of the other host's also on a full volume.
        let room = winner.as_ref().map_or(Room::Reserve, |_| Room::Free);
        let mut change = self.begin_change(count, room)?;
        let quarantine = self.dir_in(&mut change, &QUARANTINE_DIR)?;
        let ws_ino = self.dir_in(&mut change, &["ws"])?;
        let mut parent = change.workspaces(ws_ino)?;
        let shown = change.shown_workspace(&parent, workspace)?;
        if let Some(dir) = &shown {
            change.move_content(dir, quarantine, name)?;
        }
        match winner {
            Some(tree) => change.show(&mut parent, shown, workspace, tree)?,
            None => {
                if let Some(dir) = shown {
                    parent.entries.remove(workspace.as_str());
                    parent.dir.nlink = parent.dir.nlink.saturating_sub(1).max(2);
                    change.tx.delete_inode(dir.ino)?;
                }
            }
        }
        change.put_directory(parent.dir, &parent.entries)?;
        and(&mut change.tx)?;
        self.commit_change(change)
    }

    /// Begin a change that adds `count` objects. Needs the metadata lock.
    pub(super) fn begin_change(&self, count: u64, room: Room) -> Result<TreeChange<'_>> {
        let mut tx = self.store.begin(room)?;
        Ok(TreeChange {
            free: tx.alloc_inos(count)?,
            tx,
            now: self.store.next_monotonic_ns(),
            owner: (self.store.owner_uid(), self.store.owner_gid()),
            places: BTreeMap::new(),
            publishes: false,
        })
    }

    /// The directory at `path`, which the change creates if it is missing.
    pub(super) fn dir_in(&self, change: &mut TreeChange<'_>, path: &[&str]) -> Result<u64> {
        let (ino, created) = self.ensure_dir_in(&mut change.tx, path)?;
        change.places.extend(created);
        Ok(ino)
    }

    /// Store a change. If that fails, nothing has changed. Needs the metadata lock.
    fn commit_change(&self, change: TreeChange<'_>) -> Result<()> {
        let TreeChange { tx, places, .. } = change;
        // A program can ask for a new object as soon as it is stored.
        let added: Vec<u64> = places.keys().copied().collect();
        self.note_places(places);
        if let Err(err) = tx.commit() {
            self.forget_places(added);
            return Err(err);
        }
        // The new objects are in the map already. This forgets the old ones and finds the moved.
        // Without it, they are deleted or belong to a fenced workspace.
        if let Err(err) = self.rebuild_parent_map() {
            warn!(error = %err, "the paths of replaced files are still known");
        }
        Ok(())
    }

    /// Know where new objects are, whose names nobody has yet.
    pub(super) fn note_places(&self, places: ParentMap) {
        let parents = self.parent_map.write();
        let mut parents = parents.unwrap_or_else(PoisonError::into_inner);
        parents.extend(places);
    }

    /// Forget where objects were.
    pub(super) fn forget_places(&self, inos: impl IntoIterator<Item = u64>) {
        let (parents, links) = (self.parent_map.write(), self.extra_links.write());
        let mut parents = parents.unwrap_or_else(PoisonError::into_inner);
        let mut links = links.unwrap_or_else(PoisonError::into_inner);
        for ino in inos {
            parents.remove(&ino);
            links.remove(&ino);
        }
    }

    pub(super) fn lock_metadata(&self) -> MutexGuard<'_, ()> {
        // The lock guards no data of its own.
        self.meta_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Link count of a directory with `subdirs` directories in it.
fn dir_links(subdirs: usize) -> u32 {
    u32::try_from(subdirs).unwrap_or(u32::MAX).saturating_add(2)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{
        proto::{CreateHow3, FAttr3, NfsStat3, SAttr3},
        ChunkHydrator, ColdReadPolicy, EncryptedLocalStore, FetchIntent, OfflineChunkHydrator,
    };
    use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
    use space_core::model::{Blake3Digest, SpaceName};
    use std::{sync::Arc, time::Duration};
    use tokio::sync::Semaphore;

    const HOUR_NS: u64 = 3_600_000_000_000;
    const KEY: [u8; 32] = [7; 32];

    /// Nothing else is stored with a change.
    #[allow(clippy::unnecessary_wraps)] // The type is that of a change that can fail.
    fn alone(_: &mut StoreTx<'_>) -> Result<()> {
        Ok(())
    }

    fn served() -> (tempfile::TempDir, SpaceVfs, WorkspaceName) {
        served_from(Arc::new(OfflineChunkHydrator))
    }

    fn served_from(
        hydrator: Arc<dyn ChunkHydrator>,
    ) -> (tempfile::TempDir, SpaceVfs, WorkspaceName) {
        let dir = tempfile::tempdir().unwrap();
        let store = EncryptedLocalStore::open(dir.path(), KEY, 1024 * 1024).unwrap();
        let space = SpaceName::new("alpha").unwrap();
        // The same on every system, so that no test waits until the timeout.
        let policy = ColdReadPolicy {
            jukebox_window: Duration::from_secs(5),
            ..ColdReadPolicy::default()
        };
        let vfs = SpaceVfs::new(space, Arc::new(store), hydrator, policy).unwrap();
        (dir, vfs, WorkspaceName::new("dev").unwrap())
    }

    fn inline(content: &[u8]) -> InodePayload {
        let data_b64 = B64.encode(content);
        InodePayload::Inline { data_b64 }
    }

    /// A directory with a file for each of `names`, which all hold `old`.
    fn tree(names: &[&str]) -> Staged {
        let file = |name: &&str| {
            let file = Staged::file(0o644, 3, inline(b"old"), None).unwrap();
            ((*name).to_owned(), file)
        };
        Staged::dir(0o755, names.iter().map(file).collect())
    }

    fn sub_tree(name: &str, child: Staged) -> Staged {
        Staged::dir(0o755, BTreeMap::from([(name.to_owned(), child)]))
    }

    fn at(vfs: &SpaceVfs, path: &str) -> Option<(u64, FAttr3)> {
        let ino = vfs.lookup_rel_path(path).unwrap()?;
        Some((ino, vfs.getattr(ino).unwrap()))
    }

    async fn content(vfs: &SpaceVfs, path: &str) -> Vec<u8> {
        let (ino, _) = at(vfs, path).unwrap();
        vfs.read(ino, 0, 1_000).await.unwrap().data
    }

    #[tokio::test]
    async fn a_workspace_appears_complete_and_writable() {
        let (_dir, vfs, dev) = served();
        let before = at(&vfs, "ws").unwrap().1;
        let nested = sub_tree("src", tree(&["a", "b"]));
        vfs.publish_workspace(nested, &dev, alone).unwrap();
        let (parent, after) = at(&vfs, "ws").unwrap();
        assert!(after.mtime != before.mtime && after.ctime != before.ctime);
        assert_eq!(after.nlink, before.nlink + 1);
        let (dir, attributes) = at(&vfs, "ws/dev").unwrap();
        assert_eq!(attributes.nlink, 3);
        assert_eq!(vfs.lookup(parent, "dev").unwrap().0, dir);
        assert_eq!(content(&vfs, "ws/dev/src/b").await, b"old");
        let (file, _) = at(&vfs, "ws/dev/src/b").unwrap();
        vfs.write(file, 0, b"new").await.unwrap();
        assert_eq!(content(&vfs, "ws/dev/src/b").await, b"new");
    }

    #[tokio::test]
    async fn new_content_moves_the_times_and_makes_old_handles_stale() {
        let (_dir, vfs, dev) = served();
        let first = sub_tree("src", tree(&["gone", "same"]));
        vfs.publish_workspace(first, &dev, alone).unwrap();
        let (dir, before) = at(&vfs, "ws/dev").unwrap();
        let (old_dir, _) = at(&vfs, "ws/dev/src").unwrap();
        let (old, _) = at(&vfs, "ws/dev/src/same").unwrap();
        vfs.write(old, 0, b"edited").await.unwrap();
        vfs.release_workspace_lease(&dev);

        let second = sub_tree("src", tree(&["same", "added"]));
        vfs.publish_workspace(second, &dev, alone).unwrap();
        let (kept, after) = at(&vfs, "ws/dev").unwrap();
        assert_eq!(kept, dir, "a program inside the directory stays there");
        assert_ne!(after.mtime, before.mtime);
        assert!(at(&vfs, "ws/dev/src/gone").is_none());
        assert_eq!(content(&vfs, "ws/dev/src/same").await, b"old");

        let stale = NfsStat3::Stale;
        assert_eq!(vfs.getattr(old).unwrap_err(), stale);
        assert_eq!(vfs.read(old, 0, 9).await.unwrap_err().0, stale);
        assert_eq!(vfs.write(old, 0, b"x").await.unwrap_err().0, stale);
        // At the root of the mount, anyone may write to a directory of this name.
        let shared = vfs.mkdir(old_dir, "shared", SAttr3::default());
        assert_eq!(shared.unwrap_err().0, stale);
        let left = std::fs::read_dir(vfs.store().upper_dir()).unwrap().count();
        assert_eq!(left, 0, "the edits of the old file are still on the disk");
        let (new, _) = at(&vfs, "ws/dev/src/same").unwrap();
        vfs.write(new, 0, b"x").await.unwrap();

        vfs.release_workspace_lease(&dev);
        vfs.publish_workspace(tree(&[]), &dev, alone).unwrap();
        assert!(at(&vfs, "ws/dev/src").is_none());
        assert_eq!(at(&vfs, "ws/dev").unwrap().1.nlink, 2);
    }

    #[tokio::test]
    async fn a_file_with_another_name_outside_the_workspace_is_kept() {
        let (_dir, vfs, dev) = served();
        vfs.publish_workspace(tree(&["a"]), &dev, alone).unwrap();
        let (dir, _) = at(&vfs, "ws/dev").unwrap();
        let (file, _) = at(&vfs, "ws/dev/a").unwrap();
        vfs.link(file, dir, "b").unwrap();
        let (worktrees, _) = at(&vfs, "repo/.git/worktrees").unwrap();
        let git = vfs.mkdir(worktrees, "dev", SAttr3::default()).unwrap().ino;
        vfs.link(file, git, "c").unwrap();

        vfs.publish_workspace(tree(&["a"]), &dev, alone).unwrap();
        let (kept, attributes) = at(&vfs, "repo/.git/worktrees/dev/c").unwrap();
        assert_eq!((kept, attributes.nlink), (file, 1));
        assert_ne!(at(&vfs, "ws/dev/a").unwrap().0, file);
        vfs.write(file, 0, b"x").await.unwrap();
    }

    #[tokio::test]
    async fn a_change_that_cannot_be_stored_shows_nothing_and_lets_nobody_write() {
        let (_dir, vfs, dev) = served();
        let ws_ino = at(&vfs, "ws").unwrap().0;
        for shown in [false, true] {
            assert_eq!(at(&vfs, "ws/dev").is_some(), shown);
            let before = at(&vfs, "ws").unwrap().1;
            let failing = |_: &mut StoreTx<'_>| Err(SpaceError::AccessChanged);
            let published = vfs.publish_workspace(tree(&["new"]), &dev, failing);
            assert!(matches!(published, Err(SpaceError::AccessChanged)));
            let moved = vfs.quarantine_workspace(&dev, "dev@epoch-3", None, failing);
            assert!(matches!(moved, Err(SpaceError::AccessChanged)));
            assert_eq!(at(&vfs, "ws").unwrap().1, before);
            assert!(at(&vfs, "ws/dev/new").is_none());
            assert!(at(&vfs, "ws/.quarantine/dev@epoch-3").is_none());
            assert_eq!(at(&vfs, "ws/dev/old").is_some(), shown);
            let refused = vfs.mkdir(ws_ino, "dev", SAttr3::default());
            assert_eq!(refused.unwrap_err().0, NfsStat3::RoFs);

            vfs.publish_workspace(tree(&["old"]), &dev, alone).unwrap();
            vfs.release_workspace_lease(&dev);
        }
    }

    #[tokio::test]
    async fn a_shown_workspace_is_read_only() {
        let (_dir, vfs, dev) = served();
        vfs.publish_workspace(tree(&["mine"]), &dev, alone).unwrap();
        vfs.quarantine_workspace(&dev, "dev@epoch-3", None, alone)
            .unwrap();
        assert!(at(&vfs, "ws/dev").is_none());
        let mark = |tx: &mut StoreTx<'_>| tx.put_meta("shown", b"yes");
        vfs.show_workspace(tree(&["theirs"]), &dev, mark).unwrap();
        let (theirs, _) = at(&vfs, "ws/dev/theirs").unwrap();
        let refused = vfs.write(theirs, 0, b"x").await.unwrap_err();
        assert_eq!(refused.0, NfsStat3::RoFs);
        let marked = vfs.store().get_meta("shown").unwrap();
        assert_eq!(marked.as_deref(), Some(&b"yes"[..]));
    }

    #[tokio::test]
    async fn a_fenced_workspace_moves_to_quarantine_as_it_is() {
        for wins in [true, false] {
            let (_dir, vfs, dev) = served();
            vfs.publish_workspace(sub_tree("src", tree(&["a"])), &dev, alone)
                .unwrap();
            let (dir, _) = at(&vfs, "ws/dev").unwrap();
            let (edited, _) = at(&vfs, "ws/dev/src/a").unwrap();
            vfs.write(edited, 0, b"mine").await.unwrap();

            let winner = wins.then(|| tree(&["theirs"]));
            vfs.quarantine_workspace(&dev, "dev@epoch-3", winner, alone)
                .unwrap();
            let kept = "ws/.quarantine/dev@epoch-3/src/a";
            assert_eq!(content(&vfs, kept).await, b"mine");
            assert_eq!(at(&vfs, kept).unwrap().0, edited);
            let refused = vfs.write(edited, 0, b"late").await.unwrap_err();
            assert_eq!(refused.0, NfsStat3::RoFs);
            assert_eq!(at(&vfs, "ws/dev/theirs").is_some(), wins);
            assert_eq!(at(&vfs, "ws/dev").map(|(ino, _)| ino), wins.then_some(dir));

            // What was open before must not become writable with the next attach.
            vfs.publish_workspace(tree(&["next"]), &dev, alone).unwrap();
            let refused = vfs.write(edited, 0, b"late").await.unwrap_err();
            assert_eq!(refused.0, NfsStat3::RoFs);
            assert_eq!(content(&vfs, kept).await, b"mine");
        }
    }

    #[tokio::test]
    async fn a_quarantined_tree_is_never_replaced() {
        let (_dir, vfs, dev) = served();
        vfs.publish_workspace(tree(&["first"]), &dev, alone)
            .unwrap();
        vfs.quarantine_workspace(&dev, "dev@epoch-3", None, alone)
            .unwrap();
        vfs.publish_workspace(tree(&["second"]), &dev, alone)
            .unwrap();
        let again = vfs.quarantine_workspace(&dev, "dev@epoch-3", Some(tree(&["theirs"])), alone);
        assert!(matches!(again, Err(SpaceError::AlreadyExists { .. })));
        assert!(at(&vfs, "ws/.quarantine/dev@epoch-3/first").is_some());
        let (second, _) = at(&vfs, "ws/dev/second").unwrap();
        let refused = vfs.write(second, 0, b"x").await.unwrap_err();
        assert_eq!(refused.0, NfsStat3::RoFs);
    }

    #[test]
    fn times_of_a_directory_move_also_when_the_clock_goes_back() {
        let (_dir, vfs, dev) = served();
        vfs.publish_workspace(tree(&[]), &dev, alone).unwrap();
        let (ino, _) = at(&vfs, "ws/dev").unwrap();
        let mut dir = vfs.store().get_inode(ino).unwrap().unwrap();
        dir.ctime_ns += HOUR_NS;
        dir.mtime_ns = dir.ctime_ns;
        let mut tx = vfs.store().begin(Room::Free).unwrap();
        tx.put_inode(&dir).unwrap();
        tx.commit().unwrap();
        for step in 0..3 {
            let before = vfs.store().get_inode(ino).unwrap().unwrap();
            if step == 1 {
                vfs.seed_remote_file("ws/dev/a", 0o644, 3, inline(b"old"), None, false)
                    .unwrap();
            } else {
                vfs.publish_workspace(tree(&["b"]), &dev, alone).unwrap();
            }
            let after = vfs.store().get_inode(ino).unwrap().unwrap();
            assert!(after.mtime_ns > before.mtime_ns && after.ctime_ns > before.ctime_ns);
        }
    }

    #[test]
    fn what_a_file_cannot_be_is_not_staged() {
        assert!(Staged::file(0o644, FILE_BYTES_MAX + 1, inline(b""), None).is_err());
        assert!(Staged::file(0o644, FILE_BYTES_MAX, inline(b""), None).is_ok());
        assert!(Staged::symlink(0o777, String::new()).is_err());
    }

    /// Gives out `b"old"` for each permit that a test adds.
    struct Gated {
        asked: Semaphore,
        permits: Semaphore,
    }

    #[async_trait::async_trait]
    impl ChunkHydrator for Gated {
        async fn fetch_chunk(&self, _: &Blake3Digest, _: &FetchIntent) -> Result<Option<Vec<u8>>> {
            self.asked.add_permits(1);
            self.permits.acquire().await.unwrap().forget();
            Ok(Some(b"old".to_vec()))
        }
    }

    /// A served workspace with one cold file `a`, which holds `old`.
    fn cold_file() -> (tempfile::TempDir, Arc<SpaceVfs>, Arc<Gated>, u64) {
        let gated = Arc::new(Gated {
            asked: Semaphore::new(0),
            permits: Semaphore::new(0),
        });
        let (dir, vfs, dev) = served_from(gated.clone());
        let blake3 = Blake3Digest::hash(b"old");
        let cold = Staged::file(0o644, 3, InodePayload::SingleChunk { blake3 }, None).unwrap();
        vfs.publish_workspace(sub_tree("a", cold), &dev, alone)
            .unwrap();
        let (file, _) = at(&vfs, "ws/dev/a").unwrap();
        (dir, Arc::new(vfs), gated, file)
    }

    /// Wait until one change of `file` waits for its content, and another one for the first.
    async fn two_changes_wait(vfs: &SpaceVfs, gated: &Gated, file: u64) {
        gated.asked.acquire().await.unwrap().forget();
        while vfs.inode_locks().users(file) < 2 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn a_change_that_waited_for_content_is_refused_after_the_release() {
        let (_dir, vfs, gated, file) = cold_file();
        let writer = vfs.clone();
        let write = tokio::spawn(async move { writer.write(file, 0, b"new").await });
        let cutter = vfs.clone();
        let shorter = SAttr3 {
            size: Some(1),
            ..SAttr3::default()
        };
        let cut = tokio::spawn(async move { cutter.setattr(file, shorter, None).await });
        two_changes_wait(&vfs, &gated, file).await;
        vfs.release_workspace_lease(&WorkspaceName::new("dev").unwrap());
        gated.permits.add_permits(3);
        assert_eq!(write.await.unwrap().unwrap_err().0, NfsStat3::RoFs);
        assert_eq!(cut.await.unwrap().unwrap_err().0, NfsStat3::RoFs);
        assert_eq!(content(&vfs, "ws/dev/a").await, b"old");
    }

    #[tokio::test]
    async fn changes_at_once_to_a_cold_file_are_all_kept() {
        let (_dir, vfs, gated, file) = cold_file();
        let writes = [(0, b"N"), (2, b"W")].map(|(offset, data)| {
            let vfs = vfs.clone();
            tokio::spawn(async move { vfs.write(file, offset, data).await })
        });
        two_changes_wait(&vfs, &gated, file).await;
        // The one that asked first ends first, and the other must not undo it.
        gated.permits.add_permits(1);
        for write in writes {
            write.await.unwrap().unwrap();
        }
        assert_eq!(content(&vfs, "ws/dev/a").await, b"NlW");
    }

    #[tokio::test]
    async fn a_file_whose_content_cannot_be_read_is_not_overwritten() {
        let (_dir, vfs, dev) = served();
        let blake3 = Blake3Digest::hash(b"old");
        let cold = Staged::file(0o644, 3, InodePayload::SingleChunk { blake3 }, None).unwrap();
        vfs.publish_workspace(sub_tree("a", cold), &dev, alone)
            .unwrap();
        let (dir, _) = at(&vfs, "ws/dev").unwrap();
        let sized = SAttr3 {
            size: Some(2),
            ..SAttr3::default()
        };
        let refused = vfs.create(dir, "a", CreateHow3::Unchecked(sized)).await;
        assert_eq!(refused.unwrap_err().0, NfsStat3::Jukebox);
        assert_eq!(at(&vfs, "ws/dev/a").unwrap().1.size, 3);
    }

    #[tokio::test]
    async fn only_a_directory_can_take_the_place_of_a_workspace() {
        let (_dir, vfs, dev) = served();
        vfs.publish_workspace(tree(&[]), &dev, alone).unwrap();
        let (ws, _) = at(&vfs, "ws").unwrap();
        vfs.rmdir(ws, "dev").unwrap();
        let file = CreateHow3::Unchecked(SAttr3::default());
        let refused = vfs.create(ws, "dev", file).await.unwrap_err().0;
        assert_eq!(refused, NfsStat3::Acces);
        let refused = vfs.symlink(ws, "dev", "x", SAttr3::default());
        assert_eq!(refused.unwrap_err().0, NfsStat3::Acces);
        let dir = vfs.mkdir(ws, "dev", SAttr3::default()).unwrap().ino;
        let file = CreateHow3::Unchecked(SAttr3::default());
        let file = vfs.create(dir, "a", file).await.unwrap().ino;
        let other = WorkspaceName::new("other").unwrap();
        vfs.activate_workspace_lease(&other).unwrap();
        vfs.rmdir(ws, "other").unwrap();
        let refused = vfs.rename(dir, "a", ws, "other").unwrap_err().0;
        assert_eq!(refused, NfsStat3::Acces);
        assert!(vfs.link(file, ws, "other").is_err());
    }
}
