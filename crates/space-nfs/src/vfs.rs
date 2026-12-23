//! Virtual filesystem engine enforcing `kleya-space` four-slice rules, `CREATE3 EXCLUSIVE`
//! idempotency, exact `wcc_data`, virtual `allowed_signers`, and cold-chunk hydration.

use crate::{
    cache::ChunkOrigin,
    inode_locks::{ExclusiveInodeLock, InodeLocks},
    limits::CREATE_ATTEMPTS_MAX,
    proto::{access3, CreateHow3, FAttr3, FType3, NfsStat3, SAttr3, WccData},
    storage::{
        EncryptedLocalStore, ObjectChanges, Room, StoredInode, ROOT_INO,
        VIRTUAL_ALLOWED_SIGNERS_INO,
    },
    volume::is_out_of_space,
};
use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    access::Revocations,
    crypto::format_allowed_signers,
    limits::{
        COLD_READ_JUKEBOX_SECONDS, COLD_READ_TIMEOUT_SECONDS, FILE_BYTES_MAX, MODE_MASK,
        PREFETCH_MAX_BYTES, PREFETCH_MAX_FILES,
    },
    merkle::chunks_for_range,
    model::{Blake3Digest, ChunkRef, CommitSigningCert, InodePayload, SpaceName, WorkspaceName},
    slices::{route_path, SliceRoute, SpaceIgnore},
    vcs::{normalize_worktree_backpointer, normalize_worktree_gitfile},
    Result, SpaceError,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock,
    },
    time::{Duration, Instant},
};
use tracing::warn;

mod local_copy;
mod staging;

use local_copy::LocalCopy;
pub use staging::Staged;

/// Asynchronous cold-chunk hydration source (implemented by `space-s3` + `space-daemon` mesh).
#[async_trait]
pub trait ChunkHydrator: Send + Sync {
    /// Attempt to fetch the verified plaintext for `digest`.
    ///
    /// Returning `Ok(None)` or `Err(_)` signals temporary unavailability (triggering
    /// `NFS3ERR_JUKEBOX` or a later reply up to `COLD_READ_JUKEBOX_SECONDS`, as
    /// [`ColdReadPolicy::default`] says, and `NFS3ERR_IO` at timeout).
    async fn fetch_chunk(&self, digest: &Blake3Digest) -> Result<Option<Vec<u8>>>;
}

/// Hydrator representing an offline / disconnected node with zero reachable peers or S3.
#[derive(Debug, Default, Clone, Copy)]
pub struct OfflineChunkHydrator;

#[async_trait]
impl ChunkHydrator for OfflineChunkHydrator {
    async fn fetch_chunk(&self, _digest: &Blake3Digest) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }
}

/// Configurable cold-read `NFS3ERR_JUKEBOX` / `NFS3ERR_IO` retry bounds.
#[derive(Debug, Clone, Copy)]
pub struct ColdReadPolicy {
    /// Initial window returning `NFS3ERR_JUKEBOX`. After it, the reply waits for the chunk.
    pub jukebox_window: Duration,
    /// Hard timeout ceiling returning `NFS3ERR_IO` (default `15 s`).
    pub timeout_window: Duration,
}

impl Default for ColdReadPolicy {
    /// Linux repeats a call every 5 s after `NFS3ERR_JUKEBOX`. Apple's client doubles its
    /// interval, beginning with 4 s, and so would notice a chunk only long after it has come.
    /// There the reply waits from the start.
    fn default() -> Self {
        let jukebox_seconds = if cfg!(target_os = "macos") {
            0
        } else {
            COLD_READ_JUKEBOX_SECONDS
        };
        Self {
            jukebox_window: Duration::from_secs(jukebox_seconds),
            timeout_window: Duration::from_secs(COLD_READ_TIMEOUT_SECONDS),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteKind {
    CreateOrMutate,
    ExclusiveOrRename,
    ModifyInPlace,
}

fn validate_entry_name(name: &str) -> std::result::Result<(), NfsStat3> {
    if name.len() > 255 {
        return Err(NfsStat3::NameTooLong);
    }
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\0') {
        return Err(NfsStat3::Inval);
    }
    Ok(())
}

/// Refuse anything but a directory at `ws/<name>`. A flush would find no files in it, and store
/// the workspace as empty.
fn check_not_workspace_root(rel_path: &str) -> std::result::Result<(), NfsStat3> {
    match rel_path.strip_prefix("ws/") {
        Some(name) if !name.contains('/') => Err(NfsStat3::Acces),
        _ => Ok(()),
    }
}

/// Status for a change that the local store has not made.
fn change_failed(err: &SpaceError) -> NfsStat3 {
    if is_out_of_space(err) {
        NfsStat3::NoSpc
    } else {
        NfsStat3::Io
    }
}

/// The size as a stored one, or `NFS3ERR_FBIG` if no file in a Space can be that large.
fn checked_file_size(size: Option<u64>) -> std::result::Result<u64, NfsStat3> {
    size.filter(|size| *size <= FILE_BYTES_MAX)
        .ok_or(NfsStat3::FBig)
}

/// Attributes that go with an error, for an object that the request has left as it was.
fn unchanged(inode: &StoredInode) -> WccData {
    let attr = inode.to_fattr3();
    WccData {
        before: Some(attr.to_wcc_attr()),
        after: Some(attr),
    }
}

/// What a `CREATE3` acts on.
struct CreateTarget {
    dir: StoredInode,
    entries: BTreeMap<String, u64>,
    /// The file that has the name already.
    existing: Option<StoredInode>,
}

/// Directory listing entry returned by [`SpaceVfs::readdir`].
#[derive(Debug, Clone)]
pub struct DirEntryItem {
    /// Entry inode number.
    pub ino: u64,
    /// Entry name (including `"."` and `".."`).
    pub name: String,
    /// Place in the listing. It depends on the name alone, so that a program that removes files
    /// while it lists them misses none.
    pub cookie: u64,
    /// Full attributes for `READDIRPLUS`.
    pub attr: FAttr3,
}

/// Return bundle for `CREATE3`, `MKDIR3`, and `SYMLINK3`.
#[derive(Debug, Clone)]
pub struct CreatedEntry {
    /// Newly created (or idempotently matched) child inode number.
    pub ino: u64,
    /// Post-operation child attributes.
    pub attr: FAttr3,
    /// Exact pre/post-operation parent directory `wcc_data`.
    pub dir_wcc: WccData,
}

/// Return bundle for `READ3`.
#[derive(Debug, Clone)]
pub struct ReadResult {
    /// Post-operation file attributes.
    pub attr: FAttr3,
    /// Read bytes.
    pub data: Vec<u8>,
    /// `true` when the read reached or passed EOF.
    pub eof: bool,
}

/// Return bundle for `WRITE3`.
#[derive(Debug, Clone)]
pub struct WriteResult {
    /// Exact pre/post-operation file `wcc_data`.
    pub file_wcc: WccData,
    /// Number of bytes written.
    pub count: u32,
}

/// Return bundle for `READDIR3` / `READDIRPLUS3`.
#[derive(Debug, Clone)]
pub struct ReadDirResult {
    /// Post-operation directory attributes.
    pub dir_attr: FAttr3,
    /// Filtered entries after the requested cookie.
    pub entries: Vec<DirEntryItem>,
    /// `true` when end of directory was reached.
    pub eof: bool,
}

/// First cookie of an entry with a name of its own. Those below are for `.`, `..` and
/// `allowed_signers`.
const NAME_COOKIE_MIN: u64 = 4;

/// Directories that a path is followed through. Deeper ones are read-only.
const PATH_DEPTH_MAX: usize = 128;

/// Cookie of a directory entry. It is below 2^63, because clients keep it as a signed offset.
fn name_cookie(name: &str) -> u64 {
    let mut start = [0; 8];
    blake3::Hasher::new()
        .update(name.as_bytes())
        .finalize_xof()
        .fill(&mut start);
    (u64::from_be_bytes(start) >> 1).max(NAME_COOKIE_MIN)
}

/// Core `NFSv3` virtual filesystem backed by [`EncryptedLocalStore`].
pub struct SpaceVfs {
    space_name: SpaceName,
    store: Arc<EncryptedLocalStore>,
    hydrator: Arc<dyn ChunkHydrator>,
    ignore: RwLock<SpaceIgnore>,
    active_leases: RwLock<BTreeSet<WorkspaceName>>,
    fenced_workspaces: RwLock<BTreeSet<WorkspaceName>>,
    online: AtomicBool,
    allowed_signers: RwLock<(Vec<u8>, u64)>,
    parent_map: RwLock<BTreeMap<u64, (u64, String)>>,
    extra_links: RwLock<BTreeMap<u64, Vec<(u64, String)>>>,
    prefetched_dirs: Mutex<BTreeSet<u64>>,
    cold_read_started: Mutex<BTreeMap<Blake3Digest, Instant>>,
    cold_policy: ColdReadPolicy,
    mount_root: RwLock<Option<String>>,
    /// Orders the changes of one file, some of which wait for its remote content.
    inode_locks: InodeLocks,
    /// Serializes metadata mutations so `wcc_data` pre/post snapshots are exact. It is taken after
    /// the lock of an inode and never held across an await.
    meta_lock: Mutex<()>,
}

impl SpaceVfs {
    /// Construct and initialize a [`SpaceVfs`] over `store` and `hydrator`.
    pub fn new(
        space_name: SpaceName,
        store: Arc<EncryptedLocalStore>,
        hydrator: Arc<dyn ChunkHydrator>,
        cold_policy: ColdReadPolicy,
    ) -> Result<Self> {
        let now_ns = store.next_monotonic_ns();
        let vfs = Self {
            space_name,
            store,
            hydrator,
            ignore: RwLock::new(SpaceIgnore::with_defaults()),
            active_leases: RwLock::new(BTreeSet::new()),
            fenced_workspaces: RwLock::new(BTreeSet::new()),
            online: AtomicBool::new(true),
            allowed_signers: RwLock::new((Vec::new(), now_ns)),
            parent_map: RwLock::new(BTreeMap::new()),
            extra_links: RwLock::new(BTreeMap::new()),
            prefetched_dirs: Mutex::new(BTreeSet::new()),
            cold_read_started: Mutex::new(BTreeMap::new()),
            cold_policy,
            mount_root: RwLock::new(None),
            inode_locks: InodeLocks::default(),
            meta_lock: Mutex::new(()),
        };
        vfs.ensure_skeleton()?;
        vfs.rebuild_parent_map()?;
        Ok(vfs)
    }

    /// Return the Space handle served by this VFS.
    #[must_use]
    pub const fn space_name(&self) -> &SpaceName {
        &self.space_name
    }

    /// Borrow the underlying [`EncryptedLocalStore`].
    #[must_use]
    pub const fn store(&self) -> &Arc<EncryptedLocalStore> {
        &self.store
    }

    /// Locks of the inodes. Whoever shares the lock of a file sees no change of its content.
    ///
    /// The removal of a file does not wait for its lock. The inode is deleted before the extents,
    /// so a holder that still finds the inode after it has read extents has read all of them.
    #[must_use]
    pub const fn inode_locks(&self) -> &InodeLocks {
        &self.inode_locks
    }

    /// Set the host mountpoint path so Git worktree absolute paths are normalized to relative form.
    pub fn set_mount_root(&self, mount_root: Option<String>) {
        if let Ok(mut g) = self.mount_root.write() {
            *g = mount_root;
        }
    }

    /// Mark a workspace as actively leased read-write on this host (and clear any prior fence).
    ///
    /// Its content has to be in place. [`SpaceVfs::publish_workspace`] does both for a workspace
    /// that is loaded from a snapshot.
    pub fn activate_workspace_lease(&self, workspace: &WorkspaceName) -> Result<()> {
        self.allow_writes(workspace);
        // Ensure `ws/<workspace>` directory exists.
        self.ensure_dir_path(&["ws", workspace.as_str()])?;
        Ok(())
    }

    /// Let programs write to a workspace, whose content has to be in place unless the caller holds
    /// the metadata lock.
    fn allow_writes(&self, workspace: &WorkspaceName) {
        if let Ok(mut fenced) = self.fenced_workspaces.write() {
            fenced.remove(workspace);
        }
        if let Ok(mut leases) = self.active_leases.write() {
            leases.insert(workspace.clone());
        }
    }

    fn forbid_writes(&self, workspace: &WorkspaceName) {
        if let Ok(mut leases) = self.active_leases.write() {
            leases.remove(workspace);
        }
    }

    /// Fence a workspace read-only (e.g. after HTTP `412` takeover or strict grace timeout).
    ///
    /// Changes in progress have ended when this returns, and later ones are refused.
    pub fn fence_workspace(&self, workspace: &WorkspaceName) {
        let _guard = self.lock_metadata();
        if let Ok(mut leases) = self.active_leases.write() {
            leases.remove(workspace);
        }
        if let Ok(mut fenced) = self.fenced_workspaces.write() {
            fenced.insert(workspace.clone());
        }
    }

    /// Release a workspace lease locally (becomes read-only to POSIX writers).
    ///
    /// Changes in progress have ended when this returns, and later ones are refused.
    pub fn release_workspace_lease(&self, workspace: &WorkspaceName) {
        let _guard = self.lock_metadata();
        self.forbid_writes(workspace);
    }

    /// Toggle simulated or real online connectivity (controls `/shared/` fail-closed claims).
    pub fn set_online(&self, online: bool) {
        self.online.store(online, Ordering::SeqCst);
    }

    /// Return whether S3/mesh coordination is currently online.
    #[must_use]
    pub fn is_online(&self) -> bool {
        self.online.load(Ordering::SeqCst)
    }

    /// Deterministically synthesize and publish `repo/.git/kleya-space/allowed_signers`
    /// from verified [`CommitSigningCert`] records and the revocations that may end their grants.
    pub fn update_allowed_signers(
        &self,
        certs: &[CommitSigningCert],
        access: &Revocations,
    ) -> Result<()> {
        let rendered = format_allowed_signers(certs, access)?;
        let ctime = self.store.next_monotonic_ns();
        if let Ok(mut g) = self.allowed_signers.write() {
            *g = (rendered.into_bytes(), ctime);
        }
        Ok(())
    }

    /// Seed a remote sparse file (`Inline`, `SingleChunk`, or `Chunked`) at a Space-relative path.
    pub fn seed_remote_file(
        &self,
        rel_path: &str,
        mode: u32,
        size: u64,
        payload: InodePayload,
        manifest: Option<Vec<ChunkRef>>,
        artifact_published: bool,
    ) -> Result<u64> {
        let segs: Vec<&str> = rel_path.split('/').filter(|s| !s.is_empty()).collect();
        if segs.is_empty() {
            return Err(SpaceError::Validation {
                reason: "seed_remote_file path cannot be empty".into(),
            });
        }
        let parent_ino = self.ensure_dir_path(&segs[..segs.len() - 1])?;
        let name = segs[segs.len() - 1];
        let _guard = self
            .meta_lock
            .lock()
            .map_err(|_| SpaceError::Io(std::io::Error::other("meta_lock poisoned")))?;
        let now_ns = self.store.next_monotonic_ns();
        let ino = self.store.alloc_ino()?;
        let inode = StoredInode {
            ino,
            ftype: FType3::Reg,
            mode: mode & MODE_MASK,
            nlink: 1,
            uid: self.store.owner_uid(),
            gid: self.store.owner_gid(),
            size,
            atime_ns: now_ns,
            mtime_ns: now_ns,
            ctime_ns: now_ns,
            createverf: None,
            symlink_target: None,
            remote_payload: Some(payload),
            remote_manifest: manifest,
            has_upper_extents: false,
            artifact_published,
        };
        self.store.put_inode(&inode, Room::Free)?;
        let mut entries = self.store.get_dirents(parent_ino)?;
        entries.insert(name.to_owned(), ino);
        self.store.put_dirents(parent_ino, &entries)?;
        self.touch_directory(parent_ino, |_| {})?;
        if let Ok(mut pm) = self.parent_map.write() {
            pm.insert(ino, (parent_ino, name.to_owned()));
        }
        Ok(ino)
    }

    /// Change a directory, and say so in its times. Needs the metadata lock, and its entries have
    /// to be stored before.
    fn touch_directory(&self, ino: u64, change: impl FnOnce(&mut StoredInode)) -> Result<()> {
        if let Some(mut dir) = self.store.get_inode(ino)? {
            assert_eq!(dir.ftype, FType3::Dir);
            change(&mut dir);
            let now = self.store.next_monotonic_ns();
            let now = now.max(dir.ctime_ns.saturating_add(1));
            dir.mtime_ns = now;
            dir.ctime_ns = now;
            self.store.put_inode(&dir, Room::Free)?;
        }
        Ok(())
    }

    /// Ensure a Space-relative directory path exists and update its mode bits.
    pub fn seed_remote_dir(&self, rel_path: &str, mode: u32) -> Result<u64> {
        let segs: Vec<&str> = rel_path.split('/').filter(|s| !s.is_empty()).collect();
        let dir_ino = self.ensure_dir_path(&segs)?;
        let _guard = self
            .meta_lock
            .lock()
            .map_err(|_| SpaceError::Io(std::io::Error::other("meta_lock poisoned")))?;
        self.touch_directory(dir_ino, |dir| dir.mode = mode & MODE_MASK)?;
        Ok(dir_ino)
    }

    /// Resolve a Space-relative path to its inode number if present.
    pub fn lookup_rel_path(&self, rel_path: &str) -> Result<Option<u64>> {
        let segs: Vec<&str> = rel_path.split('/').filter(|s| !s.is_empty()).collect();
        let mut cur = ROOT_INO;
        for seg in segs {
            let entries = self.store.get_dirents(cur)?;
            let Some(&next) = entries.get(seg) else {
                return Ok(None);
            };
            cur = next;
        }
        Ok(Some(cur))
    }

    fn ensure_skeleton(&self) -> Result<()> {
        if self.store.get_inode(ROOT_INO)?.is_none() {
            let now = self.store.next_monotonic_ns();
            let root = StoredInode {
                ino: ROOT_INO,
                ftype: FType3::Dir,
                mode: 0o755,
                nlink: 2,
                uid: self.store.owner_uid(),
                gid: self.store.owner_gid(),
                size: 4096,
                atime_ns: now,
                mtime_ns: now,
                ctime_ns: now,
                createverf: None,
                symlink_target: None,
                remote_payload: None,
                remote_manifest: None,
                has_upper_extents: false,
                artifact_published: false,
            };
            self.store.put_inode(&root, Room::Free)?;
            self.store.put_dirents(ROOT_INO, &BTreeMap::new())?;
        }
        for path in [
            &["repo"][..],
            &["repo", ".git"],
            &["repo", ".git", "objects"],
            &["repo", ".git", "refs"],
            &["repo", ".git", "refs", "heads"],
            &["repo", ".git", "worktrees"],
            &["repo", ".git", "kleya-space"],
            &["repo", ".jj"],
            &["repo", ".jj", "repo"],
            &["repo", ".jj", "repo", "store"],
            &["repo", ".jj", "repo", "op_store"],
            &["repo", ".jj", "repo", "index"],
            &["repo", ".jj", "repo", "workspace_store"],
            &["repo", ".jj", "repo", "op_heads"],
            &["repo", ".jj", "repo", "op_heads", "heads"],
            &["ws"],
            &["ws", ".quarantine"],
            &["artifacts"],
            &["shared"],
        ] {
            let _ = self.ensure_dir_path(path)?;
        }
        Ok(())
    }

    fn ensure_dir_path(&self, segments: &[&str]) -> Result<u64> {
        let _guard = self
            .meta_lock
            .lock()
            .map_err(|_| SpaceError::Io(std::io::Error::other("meta_lock poisoned")))?;
        let mut cur = ROOT_INO;
        for seg in segments {
            let mut entries = self.store.get_dirents(cur)?;
            if let Some(&child) = entries.get(*seg) {
                cur = child;
                continue;
            }
            let now = self.store.next_monotonic_ns();
            let child_ino = self.store.alloc_ino()?;
            let dir_inode = StoredInode {
                ino: child_ino,
                ftype: FType3::Dir,
                mode: 0o755,
                nlink: 2,
                uid: self.store.owner_uid(),
                gid: self.store.owner_gid(),
                size: 4096,
                atime_ns: now,
                mtime_ns: now,
                ctime_ns: now,
                createverf: None,
                symlink_target: None,
                remote_payload: None,
                remote_manifest: None,
                has_upper_extents: false,
                artifact_published: false,
            };
            self.store.put_inode(&dir_inode, Room::Free)?;
            self.store.put_dirents(child_ino, &BTreeMap::new())?;
            entries.insert((*seg).to_owned(), child_ino);
            self.store.put_dirents(cur, &entries)?;
            if let Some(mut parent) = self.store.get_inode(cur)? {
                parent.nlink = parent.nlink.saturating_add(1);
                parent.mtime_ns = now;
                parent.ctime_ns = now;
                self.store.put_inode(&parent, Room::Free)?;
            }
            if let Ok(mut pm) = self.parent_map.write() {
                pm.insert(child_ino, (cur, (*seg).to_owned()));
            }
            cur = child_ino;
        }
        Ok(cur)
    }

    fn rebuild_parent_map(&self) -> Result<()> {
        let mut stack = vec![ROOT_INO];
        let mut map = BTreeMap::new();
        let mut extras: BTreeMap<u64, Vec<(u64, String)>> = BTreeMap::new();
        while let Some(dir_ino) = stack.pop() {
            let entries = self.store.get_dirents(dir_ino)?;
            for (name, child_ino) in entries {
                if let Some(child) = self.store.get_inode(child_ino)? {
                    if let std::collections::btree_map::Entry::Vacant(e) = map.entry(child_ino) {
                        e.insert((dir_ino, name));
                    } else {
                        extras.entry(child_ino).or_default().push((dir_ino, name));
                    }
                    if child.ftype == FType3::Dir {
                        stack.push(child_ino);
                    }
                }
            }
        }
        if let Ok(mut pm) = self.parent_map.write() {
            *pm = map;
        }
        if let Ok(mut ex) = self.extra_links.write() {
            *ex = extras;
        }
        Ok(())
    }

    fn unlink_parent_ref(&self, ino: u64, dir_ino: u64, name: &str, final_unlink: bool) {
        if final_unlink {
            if let Ok(mut pm) = self.parent_map.write() {
                pm.remove(&ino);
            }
            if let Ok(mut ex) = self.extra_links.write() {
                ex.remove(&ino);
            }
            return;
        }
        if let (Ok(mut pm), Ok(mut ex)) = (self.parent_map.write(), self.extra_links.write()) {
            if pm
                .get(&ino)
                .is_some_and(|(p, n)| *p == dir_ino && n == name)
            {
                if let Some(links) = ex.get_mut(&ino) {
                    if let Some(replacement) = links.pop() {
                        pm.insert(ino, replacement);
                    }
                    if links.is_empty() {
                        ex.remove(&ino);
                    }
                }
            } else if let Some(links) = ex.get_mut(&ino) {
                links.retain(|(p, n)| !(*p == dir_ino && n == name));
                if links.is_empty() {
                    ex.remove(&ino);
                }
            }
        }
    }

    fn is_same_or_descendant(&self, ancestor_ino: u64, candidate_dir_ino: u64) -> bool {
        if ancestor_ino == candidate_dir_ino {
            return true;
        }
        let Ok(pm) = self.parent_map.read() else {
            return false;
        };
        let mut cur = candidate_dir_ino;
        let mut depth = 0usize;
        while cur != ROOT_INO && depth < PATH_DEPTH_MAX {
            if cur == ancestor_ino {
                return true;
            }
            if let Some((parent, _)) = pm.get(&cur) {
                cur = *parent;
                depth += 1;
            } else {
                break;
            }
        }
        cur == ancestor_ino
    }

    /// Path of an object, or of `leaf` in it. Empty, which is read-only, if the object has none.
    fn rel_path_for(&self, ino: u64, leaf: Option<&str>) -> String {
        if ino == VIRTUAL_ALLOWED_SIGNERS_INO {
            return space_core::slices::VIRTUAL_ALLOWED_SIGNERS_PATH.to_owned();
        }
        let mut parts: Vec<String> = Vec::new();
        if let Some(name) = leaf {
            parts.push(name.to_owned());
        }
        if let Ok(pm) = self.parent_map.read() {
            let mut cur = ino;
            let mut depth = 0usize;
            while cur != ROOT_INO {
                // An object without a path would seem to be at the root, where some names can be
                // written to. Its changes would never be stored.
                let Some((parent, seg)) = pm.get(&cur).filter(|_| depth < PATH_DEPTH_MAX) else {
                    return String::new();
                };
                parts.push(seg.clone());
                cur = *parent;
                depth += 1;
            }
        }
        parts.reverse();
        parts.join("/")
    }

    fn is_workspace_writable(&self, ws: &WorkspaceName) -> bool {
        let leased = self.active_leases.read().is_ok_and(|g| g.contains(ws));
        let fenced = self.fenced_workspaces.read().is_ok_and(|g| g.contains(ws));
        leased && !fenced
    }

    fn check_write_allowed(
        &self,
        rel_path: &str,
        kind: WriteKind,
    ) -> std::result::Result<(), NfsStat3> {
        let ignore = self
            .ignore
            .read()
            .map_or_else(|_| SpaceIgnore::with_defaults(), |g| g.clone());
        match route_path(rel_path, &ignore) {
            SliceRoute::ForbiddenRepoRoot => Err(NfsStat3::Acces),
            SliceRoute::QuarantineReadOnly
            | SliceRoute::RootVirtual
            | SliceRoute::Coord {
                read_only_virtual: true,
                ..
            } => Err(NfsStat3::RoFs),
            SliceRoute::Coord {
                is_shared: true, ..
            } => {
                if kind == WriteKind::ExclusiveOrRename && !self.is_online() {
                    Err(NfsStat3::Io)
                } else {
                    Ok(())
                }
            }
            SliceRoute::Coord { .. } | SliceRoute::UnionCas { .. } => Ok(()),
            SliceRoute::LeasedWorkspace(ws) | SliceRoute::LocalScratch(ws) => {
                if self.is_workspace_writable(&ws) {
                    Ok(())
                } else {
                    Err(NfsStat3::RoFs)
                }
            }
        }
    }

    fn virtual_allowed_signers_attr(&self) -> FAttr3 {
        let (size, ctime_ns) = self
            .allowed_signers
            .read()
            .map_or((0, 0), |g| (g.0.len() as u64, g.1));
        let t = crate::proto::NfsTime3::from_nanos(ctime_ns);
        FAttr3 {
            ftype: FType3::Reg,
            mode: 0o444,
            nlink: 1,
            uid: self.store.owner_uid(),
            gid: self.store.owner_gid(),
            size,
            used: size.div_ceil(4096).saturating_mul(4096),
            fileid: VIRTUAL_ALLOWED_SIGNERS_INO,
            atime: t,
            mtime: t,
            ctime: t,
        }
    }

    fn is_kleya_space_dir(&self, dir_ino: u64) -> bool {
        self.rel_path_for(dir_ino, None) == "repo/.git/kleya-space"
    }

    fn load_inode_or_wcc(&self, ino: u64) -> std::result::Result<StoredInode, (NfsStat3, WccData)> {
        let empty = WccData {
            before: None,
            after: None,
        };
        self.store
            .get_inode(ino)
            .map_err(|_| (NfsStat3::Io, empty))?
            .ok_or((NfsStat3::Stale, empty))
    }

    /// `NFSPROC3_GETATTR`
    pub fn getattr(&self, ino: u64) -> std::result::Result<FAttr3, NfsStat3> {
        if ino == VIRTUAL_ALLOWED_SIGNERS_INO {
            return Ok(self.virtual_allowed_signers_attr());
        }
        let inode = self
            .store
            .get_inode(ino)
            .map_err(|_| NfsStat3::Io)?
            .ok_or(NfsStat3::Stale)?;
        Ok(inode.to_fattr3())
    }

    /// `NFSPROC3_ACCESS`
    pub fn access(&self, ino: u64, requested: u32) -> std::result::Result<(u32, FAttr3), NfsStat3> {
        if ino == VIRTUAL_ALLOWED_SIGNERS_INO {
            let attr = self.virtual_allowed_signers_attr();
            return Ok((requested & access3::ALL_READ, attr));
        }
        let inode = self
            .store
            .get_inode(ino)
            .map_err(|_| NfsStat3::Io)?
            .ok_or(NfsStat3::Stale)?;
        let attr = inode.to_fattr3();
        if inode.artifact_published {
            return Ok((requested & access3::ALL_READ, attr));
        }
        let rel = self.rel_path_for(ino, None);
        let writable = self
            .check_write_allowed(&rel, WriteKind::CreateOrMutate)
            .is_ok()
            || matches!(
                rel.as_str(),
                "" | "repo" | "ws" | "repo/.git" | "repo/.jj" | "repo/.jj/repo"
            );
        let allowed = if writable {
            access3::ALL_RW
        } else {
            access3::ALL_READ
        };
        Ok((requested & allowed, attr))
    }

    /// `NFSPROC3_LOOKUP`
    pub fn lookup(
        &self,
        dir_ino: u64,
        name: &str,
    ) -> std::result::Result<(u64, FAttr3, FAttr3), (NfsStat3, Option<FAttr3>)> {
        let dir = self
            .store
            .get_inode(dir_ino)
            .map_err(|_| (NfsStat3::Io, None))?
            .ok_or((NfsStat3::Stale, None))?;
        let dir_attr = dir.to_fattr3();
        if dir.ftype != FType3::Dir {
            return Err((NfsStat3::NotDir, Some(dir_attr)));
        }
        if name == "." {
            return Ok((dir_ino, dir_attr, dir_attr));
        }
        if name == ".." {
            let parent_ino = if dir_ino == ROOT_INO {
                ROOT_INO
            } else {
                self.parent_map
                    .read()
                    .ok()
                    .and_then(|pm| pm.get(&dir_ino).map(|(p, _)| *p))
                    .unwrap_or(ROOT_INO)
            };
            let parent_attr = self.getattr(parent_ino).map_err(|e| (e, Some(dir_attr)))?;
            return Ok((parent_ino, parent_attr, dir_attr));
        }
        if name == "allowed_signers" && self.is_kleya_space_dir(dir_ino) {
            return Ok((
                VIRTUAL_ALLOWED_SIGNERS_INO,
                self.virtual_allowed_signers_attr(),
                dir_attr,
            ));
        }
        let entries = self
            .store
            .get_dirents(dir_ino)
            .map_err(|_| (NfsStat3::Io, Some(dir_attr)))?;
        let &child_ino = entries.get(name).ok_or((NfsStat3::NoEnt, Some(dir_attr)))?;
        let child_attr = self.getattr(child_ino).map_err(|e| (e, Some(dir_attr)))?;
        Ok((child_ino, child_attr, dir_attr))
    }

    /// `NFSPROC3_READLINK`
    pub fn readlink(
        &self,
        ino: u64,
    ) -> std::result::Result<(String, FAttr3), (NfsStat3, Option<FAttr3>)> {
        let inode = self
            .store
            .get_inode(ino)
            .map_err(|_| (NfsStat3::Io, None))?
            .ok_or((NfsStat3::Stale, None))?;
        let attr = inode.to_fattr3();
        if inode.ftype != FType3::Lnk {
            return Err((NfsStat3::Inval, Some(attr)));
        }
        let target = inode.symlink_target.ok_or((NfsStat3::Io, Some(attr)))?;
        Ok((target, attr))
    }

    fn maybe_spawn_directory_prefetch(&self, file_ino: u64) {
        let parent_ino = self
            .parent_map
            .read()
            .ok()
            .and_then(|pm| pm.get(&file_ino).map(|(p, _)| *p));
        let Some(dir_ino) = parent_ino else {
            return;
        };
        let should_trigger = self
            .prefetched_dirs
            .lock()
            .is_ok_and(|mut seen| seen.insert(dir_ino));
        if !should_trigger {
            return;
        }
        let Ok(entries) = self.store.get_dirents(dir_ino) else {
            return;
        };
        let mut batch: Vec<Blake3Digest> = Vec::new();
        let mut total_bytes: usize = 0;
        for (_, sibling_ino) in entries {
            if sibling_ino == file_ino || batch.len() >= PREFETCH_MAX_FILES {
                continue;
            }
            let Ok(Some(sib)) = self.store.get_inode(sibling_ino) else {
                continue;
            };
            if sib.has_upper_extents {
                continue;
            }
            if let Some(InodePayload::SingleChunk { blake3 }) = sib.remote_payload {
                let sz = usize::try_from(sib.size).unwrap_or(usize::MAX);
                if total_bytes.saturating_add(sz) > PREFETCH_MAX_BYTES {
                    continue;
                }
                if !self.store.has_cached_chunk(&blake3) {
                    total_bytes += sz;
                    batch.push(blake3);
                }
            }
        }
        if batch.is_empty() {
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let store = Arc::clone(&self.store);
            let hydrator = Arc::clone(&self.hydrator);
            handle.spawn(async move {
                for digest in batch {
                    if store.has_cached_chunk(&digest) {
                        continue;
                    }
                    if let Ok(Some(bytes)) = hydrator.fetch_chunk(&digest).await {
                        let _ = store.put_cached_chunk(&digest, &bytes, ChunkOrigin::Prefetch);
                    }
                }
            });
        }
    }

    async fn hydrate_chunk(
        &self,
        file_ino: u64,
        digest: &Blake3Digest,
    ) -> std::result::Result<Vec<u8>, NfsStat3> {
        if let Ok(Some(cached)) = self.store.get_cached_chunk(digest) {
            if let Ok(mut started) = self.cold_read_started.lock() {
                started.remove(digest);
            }
            return Ok(cached);
        }
        if let Ok(Some(bytes)) = self.hydrator.fetch_chunk(digest).await {
            if self
                .store
                .put_cached_chunk(digest, &bytes, ChunkOrigin::Read)
                .is_err()
            {
                return Err(NfsStat3::Io);
            }
            if let Ok(mut started) = self.cold_read_started.lock() {
                started.remove(digest);
            }
            self.maybe_spawn_directory_prefetch(file_ino);
            return Ok(bytes);
        }

        let first = if let Ok(mut started) = self.cold_read_started.lock() {
            *started.entry(*digest).or_insert_with(Instant::now)
        } else {
            Instant::now()
        };
        let elapsed = first.elapsed();
        if elapsed < self.cold_policy.jukebox_window {
            return Err(NfsStat3::Jukebox);
        }
        while first.elapsed() < self.cold_policy.timeout_window {
            let remaining = self
                .cold_policy
                .timeout_window
                .saturating_sub(first.elapsed());
            let step = remaining.min(Duration::from_millis(50));
            if step.is_zero() {
                break;
            }
            tokio::time::sleep(step).await;
            if let Ok(Some(bytes)) = self.hydrator.fetch_chunk(digest).await {
                if self
                    .store
                    .put_cached_chunk(digest, &bytes, ChunkOrigin::Read)
                    .is_err()
                {
                    return Err(NfsStat3::Io);
                }
                if let Ok(mut started) = self.cold_read_started.lock() {
                    started.remove(digest);
                }
                self.maybe_spawn_directory_prefetch(file_ino);
                return Ok(bytes);
            }
        }
        if let Ok(mut started) = self.cold_read_started.lock() {
            started.remove(digest);
        }
        Err(NfsStat3::Io)
    }

    /// `NFSPROC3_READ`
    pub async fn read(
        &self,
        ino: u64,
        offset: u64,
        count: u32,
    ) -> std::result::Result<ReadResult, (NfsStat3, Option<FAttr3>)> {
        if ino == VIRTUAL_ALLOWED_SIGNERS_INO {
            let attr = self.virtual_allowed_signers_attr();
            let data = self.allowed_signers.read().map_or_else(
                |_| Vec::new(),
                |g| {
                    let start = usize::try_from(offset).unwrap_or(g.0.len()).min(g.0.len());
                    let end = start.saturating_add(count as usize).min(g.0.len());
                    g.0[start..end].to_vec()
                },
            );
            let eof = offset.saturating_add(data.len() as u64) >= attr.size;
            return Ok(ReadResult { attr, data, eof });
        }

        let inode = self
            .store
            .get_inode(ino)
            .map_err(|_| (NfsStat3::Io, None))?
            .ok_or((NfsStat3::Stale, None))?;
        let attr = inode.to_fattr3();
        if inode.ftype != FType3::Reg {
            return Err((NfsStat3::IsDir, Some(attr)));
        }
        if offset >= inode.size || count == 0 {
            return Ok(ReadResult {
                attr,
                data: Vec::new(),
                eof: offset >= inode.size,
            });
        }

        if inode.has_upper_extents || inode.remote_payload.is_none() {
            return self.read_local(&inode, offset, count);
        }
        let data = self
            .read_remote_payload(&inode, offset, count as usize)
            .await
            .map_err(|e| (e, Some(attr)))?;
        let eof = offset.saturating_add(data.len() as u64) >= inode.size;
        Ok(ReadResult { attr, data, eof })
    }

    /// Read from the extents of a file at an `offset` within it.
    fn read_local(
        &self,
        inode: &StoredInode,
        offset: u64,
        count: u32,
    ) -> std::result::Result<ReadResult, (NfsStat3, Option<FAttr3>)> {
        assert!(offset < inode.size);
        let mut data = self
            .store
            .read_upper_range(inode.ino, offset, count as usize, inode.size)
            .map_err(|_| (NfsStat3::Io, Some(inode.to_fattr3())))?;
        // Extents that were deleted meanwhile, because the file was removed or got shorter, have
        // been read as zeros.
        let now = self
            .store
            .get_inode(inode.ino)
            .map_err(|_| (NfsStat3::Io, None))?
            .ok_or((NfsStat3::Stale, None))?;
        let size = now.size.min(inode.size);
        let left = usize::try_from(size.saturating_sub(offset)).unwrap_or(usize::MAX);
        data.truncate(left);
        Ok(ReadResult {
            attr: now.to_fattr3(),
            eof: offset.saturating_add(data.len() as u64) >= now.size,
            data,
        })
    }

    async fn read_remote_payload(
        &self,
        inode: &StoredInode,
        offset: u64,
        count: usize,
    ) -> std::result::Result<Vec<u8>, NfsStat3> {
        let avail = usize::try_from(inode.size.saturating_sub(offset)).unwrap_or(0);
        let to_read = count.min(avail);
        if to_read == 0 {
            return Ok(Vec::new());
        }
        match inode.remote_payload.as_ref() {
            Some(InodePayload::Inline { data_b64 }) => {
                let raw = B64.decode(data_b64).map_err(|_| NfsStat3::Io)?;
                let start = usize::try_from(offset).unwrap_or(raw.len()).min(raw.len());
                let end = start.saturating_add(to_read).min(raw.len());
                Ok(raw[start..end].to_vec())
            }
            Some(InodePayload::SingleChunk { blake3 }) => {
                let chunk = self.hydrate_chunk(inode.ino, blake3).await?;
                let start = usize::try_from(offset)
                    .unwrap_or(chunk.len())
                    .min(chunk.len());
                let end = start.saturating_add(to_read).min(chunk.len());
                Ok(chunk[start..end].to_vec())
            }
            Some(InodePayload::Chunked { .. }) => {
                let manifest = inode.remote_manifest.as_deref().ok_or(NfsStat3::Io)?;
                let slices = chunks_for_range(manifest, offset, to_read as u64);
                let mut out = Vec::with_capacity(to_read);
                for slice in slices {
                    let chunk = self.hydrate_chunk(inode.ino, &slice.blake3).await?;
                    let end = slice.in_chunk_offset + slice.copy_len;
                    let part = chunk.get(slice.in_chunk_offset..end).ok_or(NfsStat3::Io)?;
                    out.extend_from_slice(part);
                }
                Ok(out)
            }
            _ => Err(NfsStat3::Io),
        }
    }

    /// Copy the content of a remote file into its local extents, for a change that needs all of it.
    /// Returns `None` if the content is local already.
    ///
    /// Until the caller has committed its change, the file stays remote. Only this method waits
    /// while the inode is locked, and nothing has been changed by then.
    async fn copy_remote_content(
        &self,
        lock: &ExclusiveInodeLock,
    ) -> std::result::Result<Option<LocalCopy<'_>>, NfsStat3> {
        let inode = self.store.get_inode(lock.ino());
        let inode = inode.map_err(|_| NfsStat3::Io)?.ok_or(NfsStat3::Stale)?;
        assert_eq!(inode.ino, lock.ino());
        if !inode.is_remote() {
            return Ok(None);
        }
        let full_len = usize::try_from(inode.size).map_err(|_| NfsStat3::FBig)?;
        let content = self.read_remote_payload(&inode, 0, full_len).await?;
        if content.len() != full_len {
            return Err(NfsStat3::Io);
        }
        let copy = LocalCopy::write(&self.store, inode.ino, &content);
        copy.map(Some).map_err(|err| change_failed(&err))
    }

    fn maybe_normalize_git_worktree_bytes(
        &self,
        rel_path: &str,
        offset: u64,
        data: &[u8],
    ) -> Vec<u8> {
        if offset != 0 {
            return data.to_vec();
        }
        let Ok(Some(mount_root)) = self.mount_root.read().map(|g| g.clone()) else {
            return data.to_vec();
        };
        let Ok(text) = std::str::from_utf8(data) else {
            return data.to_vec();
        };
        if let Some(rest) = rel_path.strip_prefix("ws/") {
            if let Some(ws_str) = rest.strip_suffix("/.git") {
                if let Ok(ws) = WorkspaceName::new(ws_str) {
                    return normalize_worktree_gitfile(text, &mount_root, &ws).into_bytes();
                }
            }
        }
        if let Some(rest) = rel_path.strip_prefix("repo/.git/worktrees/") {
            if let Some(ws_str) = rest.strip_suffix("/gitdir") {
                if let Ok(ws) = WorkspaceName::new(ws_str) {
                    return normalize_worktree_backpointer(text, &mount_root, &ws).into_bytes();
                }
            }
        }
        data.to_vec()
    }

    /// Delete what the extents of `inode` hold beyond its size, before the file may grow.
    ///
    /// A change that failed when its inode was to be stored can have left bytes beyond the end of
    /// the file. If the file then grows, they must read as zeros.
    fn cut_extents(&self, inode: &StoredInode) -> std::result::Result<(), NfsStat3> {
        assert_eq!(inode.ftype, FType3::Reg);
        let cut = self.store.truncate_upper_extents(inode.ino, inode.size);
        cut.map(drop).map_err(|err| change_failed(&err))
    }

    /// Delete the extents beyond `size` after the inode has been stored with that size, or after
    /// it has been deleted.
    ///
    /// In this order a change that fails has lost nothing. What cannot be deleted now is deleted
    /// before the file grows again.
    fn drop_extents(&self, ino: u64, size: u64) {
        assert!(ino != ROOT_INO && ino != VIRTUAL_ALLOWED_SIGNERS_INO);
        if let Err(err) = self.store.truncate_upper_extents(ino, size) {
            warn!(ino, error = %err, "could not delete the data that a file no longer has");
        }
    }

    /// Store a new object with its entry in `dir`, in one step. `entries` are those of `dir`.
    fn commit_new(
        &self,
        new: &StoredInode,
        dir: &StoredInode,
        mut entries: BTreeMap<String, u64>,
        name: &str,
    ) -> std::result::Result<(), NfsStat3> {
        assert_ne!(new.ino, dir.ino);
        let replaced = entries.insert(name.to_owned(), new.ino);
        assert_eq!(replaced, None);
        // A program can ask for the new object as soon as it is stored.
        if let Ok(mut parents) = self.parent_map.write() {
            parents.insert(new.ino, (dir.ino, name.to_owned()));
        }
        let mut changes = ObjectChanges {
            inodes: vec![new.clone(), dir.clone()],
            dirents: vec![(dir.ino, entries)],
            removed: Vec::new(),
        };
        if new.ftype == FType3::Dir {
            changes.dirents.push((new.ino, BTreeMap::new()));
        }
        self.store.apply(&changes, Room::Free).map_err(|err| {
            if let Ok(mut parents) = self.parent_map.write() {
                parents.remove(&new.ino);
            }
            change_failed(&err)
        })
    }

    /// Whether a write of `len` bytes may change the file now. Returns the inode, its path, and
    /// the attributes for an error.
    ///
    /// A request that waits asks again afterwards, under `meta_lock`, before it changes anything.
    fn check_write(
        &self,
        ino: u64,
        offset: u64,
        len: usize,
    ) -> std::result::Result<(StoredInode, String, WccData), (NfsStat3, WccData)> {
        let inode = self.load_inode_or_wcc(ino)?;
        let err_wcc = unchanged(&inode);
        if inode.ftype != FType3::Reg {
            return Err((NfsStat3::IsDir, err_wcc));
        }
        if inode.artifact_published {
            return Err((NfsStat3::RoFs, err_wcc));
        }
        let rel = self.rel_path_for(ino, None);
        self.check_write_allowed(&rel, WriteKind::ModifyInPlace)
            .map_err(|stat| (stat, err_wcc))?;
        checked_file_size(offset.checked_add(len as u64)).map_err(|stat| (stat, err_wcc))?;
        Ok((inode, rel, err_wcc))
    }

    /// `NFSPROC3_WRITE`
    pub async fn write(
        &self,
        ino: u64,
        offset: u64,
        data: &[u8],
    ) -> std::result::Result<WriteResult, (NfsStat3, WccData)> {
        if ino == VIRTUAL_ALLOWED_SIGNERS_INO {
            let attr = self.virtual_allowed_signers_attr();
            return Err((
                NfsStat3::RoFs,
                WccData {
                    before: Some(attr.to_wcc_attr()),
                    after: Some(attr),
                },
            ));
        }
        let lock = self.inode_locks.exclusive(ino).await;
        let (_, _, err_wcc) = self.check_write(ino, offset, data.len())?;
        let copy = self.copy_remote_content(&lock).await;
        let copy = copy.map_err(|stat| (stat, err_wcc))?;

        let _guard = self.meta_lock.lock().map_err(|_| (NfsStat3::Io, err_wcc))?;
        let (mut current, rel, err_wcc) = self.check_write(ino, offset, data.len())?;
        assert!(copy.is_some() || !current.is_remote());
        let payload = self.maybe_normalize_git_worktree_bytes(&rel, offset, data);
        let written_len = payload.len();
        let reported_len = u32::try_from(data.len()).unwrap_or(u32::MAX);
        let pre_wcc = current.to_fattr3().to_wcc_attr();

        // A Git file that is rewritten for this mount is all that the file then holds.
        let is_rewritten = payload.len() != data.len();
        assert!(!is_rewritten || offset == 0);
        if offset > current.size {
            self.cut_extents(&current).map_err(|stat| (stat, err_wcc))?;
        }
        self.store
            .write_upper_range(ino, offset, &payload)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let end_off = offset.saturating_add(written_len as u64);
        assert!(end_off <= FILE_BYTES_MAX);
        if is_rewritten || (written_len > 0 && end_off > current.size) {
            current.size = end_off;
        }
        current.has_upper_extents = true;
        let now = self.store.next_monotonic_ns();
        current.mtime_ns = now;
        current.ctime_ns = now;
        if let Some(copy) = copy {
            copy.keep();
        }
        self.store
            .put_inode(&current, Room::Free)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        if is_rewritten {
            self.drop_extents(ino, current.size);
        }

        Ok(WriteResult {
            file_wcc: WccData {
                before: Some(pre_wcc),
                after: Some(current.to_fattr3()),
            },
            count: reported_len,
        })
    }

    /// Whether the attributes of `ino` may be set now. Returns the inode, and the attributes for
    /// an error. As with `check_write`, a request that waits asks again afterwards.
    fn check_setattr(
        &self,
        ino: u64,
        sattr: &SAttr3,
        guard_ctime: Option<crate::proto::NfsTime3>,
    ) -> std::result::Result<(StoredInode, WccData), (NfsStat3, WccData)> {
        let inode = self.load_inode_or_wcc(ino)?;
        let err_wcc = unchanged(&inode);
        let refused = |stat| (stat, err_wcc);
        if guard_ctime.is_some_and(|expected| inode.to_fattr3().ctime != expected) {
            return Err(refused(NfsStat3::NotSync));
        }
        if inode.artifact_published {
            return Err(refused(NfsStat3::RoFs));
        }
        let times = [sattr.atime.flatten(), sattr.mtime.flatten()];
        if times.iter().flatten().any(|t| t.nseconds >= 1_000_000_000) {
            return Err(refused(NfsStat3::Inval));
        }
        let rel = self.rel_path_for(ino, None);
        self.check_write_allowed(&rel, WriteKind::ModifyInPlace)
            .map_err(refused)?;
        let keeps_owner = sattr.uid.is_none_or(|uid| uid == inode.uid)
            && sattr.gid.is_none_or(|gid| gid == inode.gid);
        if !keeps_owner {
            return Err(refused(NfsStat3::Perm));
        }
        if let Some(size) = sattr.size {
            checked_file_size(Some(size)).map_err(refused)?;
            if inode.ftype != FType3::Reg {
                return Err(refused(NfsStat3::Inval));
            }
        }
        Ok((inode, err_wcc))
    }

    /// `NFSPROC3_SETATTR`
    ///
    /// Everything belongs to the owner of the mount, so a request that names another uid or gid
    /// is refused and changes nothing.
    pub async fn setattr(
        &self,
        ino: u64,
        sattr: SAttr3,
        guard_ctime: Option<crate::proto::NfsTime3>,
    ) -> std::result::Result<WccData, (NfsStat3, WccData)> {
        if ino == VIRTUAL_ALLOWED_SIGNERS_INO {
            let attr = self.virtual_allowed_signers_attr();
            return Err((
                NfsStat3::RoFs,
                WccData {
                    before: Some(attr.to_wcc_attr()),
                    after: Some(attr),
                },
            ));
        }
        let lock = self.inode_locks.exclusive(ino).await;
        let (_, err_wcc) = self.check_setattr(ino, &sattr, guard_ctime)?;
        let copy = if sattr.size.is_some_and(|size| size > 0) {
            let copy = self.copy_remote_content(&lock).await;
            copy.map_err(|stat| (stat, err_wcc))?
        } else {
            None
        };
        let _guard = self.meta_lock.lock().map_err(|_| (NfsStat3::Io, err_wcc))?;
        let (mut current, err_wcc) = self.check_setattr(ino, &sattr, guard_ctime)?;
        assert!(copy.is_some() || !current.is_remote() || sattr.size.is_none_or(|size| size == 0));
        let pre_wcc = current.to_fattr3().to_wcc_attr();
        let now = self.store.next_monotonic_ns();

        if let Some(mode) = sattr.mode {
            current.mode = mode & MODE_MASK;
        }
        let shrinks = sattr.size.is_some_and(|size| size < current.size);
        if let Some(new_size) = sattr.size {
            if !shrinks {
                self.cut_extents(&current).map_err(|stat| (stat, err_wcc))?;
            }
            current.size = new_size;
            current.has_upper_extents = true;
            current.mtime_ns = now;
        }
        if let Some(at) = sattr.atime {
            current.atime_ns = at.map_or(now, crate::proto::NfsTime3::to_nanos);
        }
        if let Some(mt) = sattr.mtime {
            current.mtime_ns = mt.map_or(now, crate::proto::NfsTime3::to_nanos);
        }
        current.ctime_ns = now;
        if let Some(copy) = copy {
            copy.keep();
        }
        self.store
            .put_inode(&current, Room::Reserve)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        if shrinks {
            self.drop_extents(ino, current.size);
        }
        Ok(WccData {
            before: Some(pre_wcc),
            after: Some(current.to_fattr3()),
        })
    }

    /// Look up what a `CREATE3` acts on, and whether it may do so now.
    fn check_create(
        &self,
        dir_ino: u64,
        name: &str,
        how: CreateHow3,
    ) -> std::result::Result<CreateTarget, (NfsStat3, WccData)> {
        let dir = self.load_inode_or_wcc(dir_ino)?;
        let err_wcc = unchanged(&dir);
        let refused = |stat| (stat, err_wcc);
        if dir.ftype != FType3::Dir {
            return Err(refused(NfsStat3::NotDir));
        }
        let target_rel = self.rel_path_for(dir_ino, Some(name));
        let wkind = if matches!(how, CreateHow3::Exclusive(_)) {
            WriteKind::ExclusiveOrRename
        } else {
            WriteKind::CreateOrMutate
        };
        self.check_write_allowed(&target_rel, wkind)
            .map_err(refused)?;
        let entries = self.store.get_dirents(dir_ino);
        let entries = entries.map_err(|_| refused(NfsStat3::Io))?;
        let mut existing = None;
        if let Some(&existing_ino) = entries.get(name) {
            let inode = self.store.get_inode(existing_ino).ok().flatten();
            let inode = inode.ok_or(refused(NfsStat3::Io))?;
            match how {
                // Idempotent retry with matching `createverf3` succeeds!
                CreateHow3::Exclusive(verf) if inode.createverf == Some(verf) => {}
                CreateHow3::Guarded(_) | CreateHow3::Exclusive(_) => {
                    return Err(refused(NfsStat3::Exist));
                }
                CreateHow3::Unchecked(_) if inode.ftype != FType3::Reg => {
                    return Err(refused(NfsStat3::IsDir));
                }
                CreateHow3::Unchecked(_) if inode.artifact_published => {
                    return Err(refused(NfsStat3::RoFs));
                }
                CreateHow3::Unchecked(_) => {}
            }
            existing = Some(inode);
        } else {
            check_not_workspace_root(&target_rel).map_err(refused)?;
        }
        Ok(CreateTarget {
            dir,
            entries,
            existing,
        })
    }

    /// `NFSPROC3_CREATE` with idempotent `CREATE3 EXCLUSIVE` (`createverf3`) support.
    pub async fn create(
        &self,
        dir_ino: u64,
        name: &str,
        how: CreateHow3,
    ) -> std::result::Result<CreatedEntry, (NfsStat3, WccData)> {
        let none = WccData {
            before: None,
            after: None,
        };
        validate_entry_name(name).map_err(|stat| (stat, none))?;
        let asked_size = match how {
            CreateHow3::Unchecked(sattr) | CreateHow3::Guarded(sattr) => sattr.size,
            CreateHow3::Exclusive(_) => None,
        };
        checked_file_size(Some(asked_size.unwrap_or(0))).map_err(|stat| (stat, none))?;
        if let (CreateHow3::Unchecked(sattr), Some(size)) = (how, asked_size) {
            return self.create_with_size(dir_ino, name, sattr, size).await;
        }
        let _guard = self.meta_lock.lock().map_err(|_| (NfsStat3::Io, none))?;
        let target = self.check_create(dir_ino, name, how)?;
        self.commit_create(target, name, how, None)
    }

    /// `UNCHECKED` `CREATE3` with a size, which changes the content of a file that exists.
    async fn create_with_size(
        &self,
        dir_ino: u64,
        name: &str,
        sattr: SAttr3,
        size: u64,
    ) -> std::result::Result<CreatedEntry, (NfsStat3, WccData)> {
        let how = CreateHow3::Unchecked(sattr);
        let none = WccData {
            before: None,
            after: None,
        };
        assert!(size <= FILE_BYTES_MAX && sattr.size == Some(size));
        for _ in 0..CREATE_ATTEMPTS_MAX {
            let (existing_ino, err_wcc) = {
                let _guard = self.meta_lock.lock().map_err(|_| (NfsStat3::Io, none))?;
                let target = self.check_create(dir_ino, name, how)?;
                match &target.existing {
                    Some(existing) => (existing.ino, unchanged(&target.dir)),
                    None => return self.commit_create(target, name, how, None),
                }
            };
            let lock = self.inode_locks.exclusive(existing_ino).await;
            let copy = if size > 0 {
                match self.copy_remote_content(&lock).await {
                    Ok(copy) => copy,
                    Err(NfsStat3::Stale) => continue,
                    Err(stat) => return Err((stat, err_wcc)),
                }
            } else {
                None
            };
            let _guard = self.meta_lock.lock().map_err(|_| (NfsStat3::Io, none))?;
            let target = self.check_create(dir_ino, name, how)?;
            if target.existing.as_ref().map(|inode| inode.ino) == Some(lock.ino()) {
                return self.commit_create(target, name, how, copy);
            }
            // The name stands for another file, or for none. That one is what the caller wants.
        }
        Err((NfsStat3::Jukebox, none))
    }

    /// Carry out a `CREATE3` that has been checked, under the same `meta_lock`. An existing file
    /// that gets a size is locked, and `copy` holds its content if that was remote.
    fn commit_create(
        &self,
        target: CreateTarget,
        name: &str,
        how: CreateHow3,
        copy: Option<LocalCopy<'_>>,
    ) -> std::result::Result<CreatedEntry, (NfsStat3, WccData)> {
        let dir_wcc = unchanged(&target.dir);
        match (target.existing, how) {
            (Some(existing), CreateHow3::Unchecked(sattr)) => self
                .update_existing(existing, &sattr, copy)
                .map_err(|stat| (stat, dir_wcc))
                .map(|existing| CreatedEntry {
                    ino: existing.ino,
                    attr: existing.to_fattr3(),
                    dir_wcc,
                }),
            (Some(existing), _) => {
                assert!(existing.createverf.is_some());
                Ok(CreatedEntry {
                    ino: existing.ino,
                    attr: existing.to_fattr3(),
                    dir_wcc,
                })
            }
            (None, _) => self.insert_new_file(target.dir, target.entries, name, how),
        }
    }

    /// Apply an `UNCHECKED` `CREATE3` to a file that exists.
    fn update_existing(
        &self,
        mut existing: StoredInode,
        sattr: &SAttr3,
        copy: Option<LocalCopy<'_>>,
    ) -> std::result::Result<StoredInode, NfsStat3> {
        assert_eq!(existing.ftype, FType3::Reg);
        let now = self.store.next_monotonic_ns();
        let shrinks = sattr.size.is_some_and(|size| size < existing.size);
        if let Some(new_size) = sattr.size {
            assert!(copy.is_some() || !existing.is_remote() || new_size == 0);
            if !shrinks {
                self.cut_extents(&existing)?;
            }
            existing.size = new_size;
            existing.has_upper_extents = true;
        }
        if let Some(mode) = sattr.mode {
            existing.mode = mode & MODE_MASK;
        }
        existing.mtime_ns = now;
        existing.ctime_ns = now;
        if let Some(copy) = copy {
            copy.keep();
        }
        self.store
            .put_inode(&existing, Room::Reserve)
            .map_err(|err| change_failed(&err))?;
        if shrinks {
            self.drop_extents(existing.ino, existing.size);
        }
        Ok(existing)
    }

    /// Create an empty file, or one of zeros if a size is asked for, under a name that is free.
    fn insert_new_file(
        &self,
        mut dir: StoredInode,
        entries: BTreeMap<String, u64>,
        name: &str,
        how: CreateHow3,
    ) -> std::result::Result<CreatedEntry, (NfsStat3, WccData)> {
        assert_eq!(dir.ftype, FType3::Dir);
        assert!(!entries.contains_key(name));
        let pre_dir = dir.to_fattr3();
        let err_wcc = unchanged(&dir);
        let now = self.store.next_monotonic_ns();
        let new_ino = self
            .store
            .alloc_ino()
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let (mode, size, verf) = match how {
            CreateHow3::Unchecked(s) | CreateHow3::Guarded(s) => {
                (s.mode.unwrap_or(0o644), s.size.unwrap_or(0), None)
            }
            CreateHow3::Exclusive(v) => (0o644, 0, Some(v)),
        };
        let new_inode = StoredInode {
            ino: new_ino,
            ftype: FType3::Reg,
            mode: mode & MODE_MASK,
            nlink: 1,
            uid: self.store.owner_uid(),
            gid: self.store.owner_gid(),
            size,
            atime_ns: now,
            mtime_ns: now,
            ctime_ns: now,
            createverf: verf,
            symlink_target: None,
            remote_payload: None,
            remote_manifest: None,
            has_upper_extents: true,
            artifact_published: false,
        };
        dir.mtime_ns = now;
        dir.ctime_ns = now;
        self.commit_new(&new_inode, &dir, entries, name)
            .map_err(|stat| (stat, err_wcc))?;
        Ok(CreatedEntry {
            ino: new_ino,
            attr: new_inode.to_fattr3(),
            dir_wcc: WccData {
                before: Some(pre_dir.to_wcc_attr()),
                after: Some(dir.to_fattr3()),
            },
        })
    }

    /// `NFSPROC3_MKDIR`
    #[allow(clippy::too_many_lines)]
    pub fn mkdir(
        &self,
        dir_ino: u64,
        name: &str,
        sattr: SAttr3,
    ) -> std::result::Result<CreatedEntry, (NfsStat3, WccData)> {
        if let Err(stat) = validate_entry_name(name) {
            return Err((
                stat,
                WccData {
                    before: None,
                    after: None,
                },
            ));
        }
        let _guard = self.meta_lock.lock().map_err(|_| {
            (
                NfsStat3::Io,
                WccData {
                    before: None,
                    after: None,
                },
            )
        })?;
        let mut dir = self.load_inode_or_wcc(dir_ino)?;
        let pre_dir = dir.to_fattr3();
        let err_wcc = WccData {
            before: Some(pre_dir.to_wcc_attr()),
            after: Some(pre_dir),
        };
        if dir.ftype != FType3::Dir {
            return Err((NfsStat3::NotDir, err_wcc));
        }
        let target_rel = self.rel_path_for(dir_ino, Some(name));
        if let Err(stat) = self.check_write_allowed(&target_rel, WriteKind::CreateOrMutate) {
            return Err((stat, err_wcc));
        }
        let entries = self
            .store
            .get_dirents(dir_ino)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        if entries.contains_key(name) {
            return Err((NfsStat3::Exist, err_wcc));
        }
        let now = self.store.next_monotonic_ns();
        let new_ino = self
            .store
            .alloc_ino()
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let new_dir = StoredInode {
            ino: new_ino,
            ftype: FType3::Dir,
            mode: sattr.mode.unwrap_or(0o755) & MODE_MASK,
            nlink: 2,
            uid: self.store.owner_uid(),
            gid: self.store.owner_gid(),
            size: 4096,
            atime_ns: now,
            mtime_ns: now,
            ctime_ns: now,
            createverf: None,
            symlink_target: None,
            remote_payload: None,
            remote_manifest: None,
            has_upper_extents: false,
            artifact_published: false,
        };
        dir.nlink = dir.nlink.saturating_add(1);
        dir.mtime_ns = now;
        dir.ctime_ns = now;
        self.commit_new(&new_dir, &dir, entries, name)
            .map_err(|stat| (stat, err_wcc))?;
        Ok(CreatedEntry {
            ino: new_ino,
            attr: new_dir.to_fattr3(),
            dir_wcc: WccData {
                before: Some(pre_dir.to_wcc_attr()),
                after: Some(dir.to_fattr3()),
            },
        })
    }

    /// `NFSPROC3_SYMLINK`
    #[allow(clippy::too_many_lines)]
    pub fn symlink(
        &self,
        dir_ino: u64,
        name: &str,
        target: &str,
        sattr: SAttr3,
    ) -> std::result::Result<CreatedEntry, (NfsStat3, WccData)> {
        if let Err(stat) = validate_entry_name(name) {
            return Err((
                stat,
                WccData {
                    before: None,
                    after: None,
                },
            ));
        }
        if target.is_empty() || target.contains('\0') {
            return Err((
                NfsStat3::Inval,
                WccData {
                    before: None,
                    after: None,
                },
            ));
        }
        let _guard = self.meta_lock.lock().map_err(|_| {
            (
                NfsStat3::Io,
                WccData {
                    before: None,
                    after: None,
                },
            )
        })?;
        let mut dir = self.load_inode_or_wcc(dir_ino)?;
        let pre_dir = dir.to_fattr3();
        let err_wcc = WccData {
            before: Some(pre_dir.to_wcc_attr()),
            after: Some(pre_dir),
        };
        if dir.ftype != FType3::Dir {
            return Err((NfsStat3::NotDir, err_wcc));
        }
        let target_rel = self.rel_path_for(dir_ino, Some(name));
        if let Err(stat) = self.check_write_allowed(&target_rel, WriteKind::CreateOrMutate) {
            return Err((stat, err_wcc));
        }
        let entries = self
            .store
            .get_dirents(dir_ino)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        if entries.contains_key(name) {
            return Err((NfsStat3::Exist, err_wcc));
        }
        check_not_workspace_root(&target_rel).map_err(|stat| (stat, err_wcc))?;
        let now = self.store.next_monotonic_ns();
        let new_ino = self
            .store
            .alloc_ino()
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let lnk = StoredInode {
            ino: new_ino,
            ftype: FType3::Lnk,
            mode: sattr.mode.unwrap_or(0o777) & MODE_MASK,
            nlink: 1,
            uid: self.store.owner_uid(),
            gid: self.store.owner_gid(),
            size: target.len() as u64,
            atime_ns: now,
            mtime_ns: now,
            ctime_ns: now,
            createverf: None,
            symlink_target: Some(target.to_owned()),
            remote_payload: None,
            remote_manifest: None,
            has_upper_extents: false,
            artifact_published: false,
        };
        dir.mtime_ns = now;
        dir.ctime_ns = now;
        self.commit_new(&lnk, &dir, entries, name)
            .map_err(|stat| (stat, err_wcc))?;
        Ok(CreatedEntry {
            ino: new_ino,
            attr: lnk.to_fattr3(),
            dir_wcc: WccData {
                before: Some(pre_dir.to_wcc_attr()),
                after: Some(dir.to_fattr3()),
            },
        })
    }

    /// `NFSPROC3_REMOVE`
    pub fn remove(
        &self,
        dir_ino: u64,
        name: &str,
    ) -> std::result::Result<WccData, (NfsStat3, WccData)> {
        if let Err(stat) = validate_entry_name(name) {
            return Err((
                stat,
                WccData {
                    before: None,
                    after: None,
                },
            ));
        }
        let _guard = self.meta_lock.lock().map_err(|_| {
            (
                NfsStat3::Io,
                WccData {
                    before: None,
                    after: None,
                },
            )
        })?;
        let mut dir = self.load_inode_or_wcc(dir_ino)?;
        let pre_dir = dir.to_fattr3();
        let err_wcc = WccData {
            before: Some(pre_dir.to_wcc_attr()),
            after: Some(pre_dir),
        };
        if dir.ftype != FType3::Dir {
            return Err((NfsStat3::NotDir, err_wcc));
        }
        let target_rel = self.rel_path_for(dir_ino, Some(name));
        if let Err(stat) = self.check_write_allowed(&target_rel, WriteKind::CreateOrMutate) {
            return Err((stat, err_wcc));
        }
        let mut entries = self
            .store
            .get_dirents(dir_ino)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let Some(&child_ino) = entries.get(name) else {
            return Err((NfsStat3::NoEnt, err_wcc));
        };
        let mut child = self
            .store
            .get_inode(child_ino)
            .map_err(|err| (change_failed(&err), err_wcc))?
            .ok_or((NfsStat3::NoEnt, err_wcc))?;
        if child.ftype == FType3::Dir {
            return Err((NfsStat3::IsDir, err_wcc));
        }
        if child.artifact_published {
            return Err((NfsStat3::RoFs, err_wcc));
        }
        entries.remove(name);
        let now = self.store.next_monotonic_ns();
        dir.mtime_ns = now;
        dir.ctime_ns = now;
        child.nlink = child.nlink.saturating_sub(1);
        child.ctime_ns = now;
        let is_last = child.nlink == 0;
        let mut changes = ObjectChanges {
            inodes: vec![dir.clone()],
            dirents: vec![(dir_ino, entries)],
            removed: Vec::new(),
        };
        if is_last {
            changes.removed.push(child_ino);
        } else {
            changes.inodes.push(child);
        }
        self.store
            .apply(&changes, Room::Reserve)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        if is_last {
            self.drop_extents(child_ino, 0);
        }
        self.unlink_parent_ref(child_ino, dir_ino, name, is_last);
        Ok(WccData {
            before: Some(pre_dir.to_wcc_attr()),
            after: Some(dir.to_fattr3()),
        })
    }

    /// `NFSPROC3_RMDIR`
    pub fn rmdir(
        &self,
        dir_ino: u64,
        name: &str,
    ) -> std::result::Result<WccData, (NfsStat3, WccData)> {
        if let Err(stat) = validate_entry_name(name) {
            return Err((
                stat,
                WccData {
                    before: None,
                    after: None,
                },
            ));
        }
        let _guard = self.meta_lock.lock().map_err(|_| {
            (
                NfsStat3::Io,
                WccData {
                    before: None,
                    after: None,
                },
            )
        })?;
        let mut dir = self.load_inode_or_wcc(dir_ino)?;
        let pre_dir = dir.to_fattr3();
        let err_wcc = WccData {
            before: Some(pre_dir.to_wcc_attr()),
            after: Some(pre_dir),
        };
        if dir.ftype != FType3::Dir {
            return Err((NfsStat3::NotDir, err_wcc));
        }
        let target_rel = self.rel_path_for(dir_ino, Some(name));
        if let Err(stat) = self.check_write_allowed(&target_rel, WriteKind::CreateOrMutate) {
            return Err((stat, err_wcc));
        }
        let mut entries = self
            .store
            .get_dirents(dir_ino)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let Some(&child_ino) = entries.get(name) else {
            return Err((NfsStat3::NoEnt, err_wcc));
        };
        let child = self
            .store
            .get_inode(child_ino)
            .map_err(|err| (change_failed(&err), err_wcc))?
            .ok_or((NfsStat3::NoEnt, err_wcc))?;
        if child.ftype != FType3::Dir {
            return Err((NfsStat3::NotDir, err_wcc));
        }
        let child_entries = self
            .store
            .get_dirents(child_ino)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        if !child_entries.is_empty() {
            return Err((NfsStat3::NotEmpty, err_wcc));
        }
        entries.remove(name);
        let now = self.store.next_monotonic_ns();
        dir.nlink = dir.nlink.saturating_sub(1).max(2);
        dir.mtime_ns = now;
        dir.ctime_ns = now;
        let changes = ObjectChanges {
            inodes: vec![dir.clone()],
            dirents: vec![(dir_ino, entries)],
            removed: vec![child_ino],
        };
        self.store
            .apply(&changes, Room::Reserve)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        if let Ok(mut pm) = self.parent_map.write() {
            pm.remove(&child_ino);
        }
        Ok(WccData {
            before: Some(pre_dir.to_wcc_attr()),
            after: Some(dir.to_fattr3()),
        })
    }

    /// `NFSPROC3_RENAME` returning exact `(fromdir_wcc, todir_wcc)` for cache invalidation.
    #[allow(clippy::too_many_lines, clippy::result_large_err)]
    pub fn rename(
        &self,
        from_dir_ino: u64,
        from_name: &str,
        to_dir_ino: u64,
        to_name: &str,
    ) -> std::result::Result<(WccData, WccData), (NfsStat3, WccData, WccData)> {
        let empty_wcc = WccData {
            before: None,
            after: None,
        };
        if let Err(stat) = validate_entry_name(from_name) {
            return Err((stat, empty_wcc, empty_wcc));
        }
        if let Err(stat) = validate_entry_name(to_name) {
            return Err((stat, empty_wcc, empty_wcc));
        }
        let _guard = self
            .meta_lock
            .lock()
            .map_err(|_| (NfsStat3::Io, empty_wcc, empty_wcc))?;
        let mut from_dir = self
            .store
            .get_inode(from_dir_ino)
            .map_err(|err| (change_failed(&err), empty_wcc, empty_wcc))?
            .ok_or((NfsStat3::Stale, empty_wcc, empty_wcc))?;
        let mut to_dir = self
            .store
            .get_inode(to_dir_ino)
            .map_err(|err| (change_failed(&err), empty_wcc, empty_wcc))?
            .ok_or((NfsStat3::Stale, empty_wcc, empty_wcc))?;
        let pre_from = from_dir.to_fattr3();
        let pre_to = to_dir.to_fattr3();
        let err_from = WccData {
            before: Some(pre_from.to_wcc_attr()),
            after: Some(pre_from),
        };
        let err_to = WccData {
            before: Some(pre_to.to_wcc_attr()),
            after: Some(pre_to),
        };

        let from_rel = self.rel_path_for(from_dir_ino, Some(from_name));
        let to_rel = self.rel_path_for(to_dir_ino, Some(to_name));
        if let Err(stat) = self.check_write_allowed(&from_rel, WriteKind::ExclusiveOrRename) {
            return Err((stat, err_from, err_to));
        }
        if let Err(stat) = self.check_write_allowed(&to_rel, WriteKind::ExclusiveOrRename) {
            return Err((stat, err_from, err_to));
        }

        let mut from_entries = self
            .store
            .get_dirents(from_dir_ino)
            .map_err(|err| (change_failed(&err), err_from, err_to))?;
        let Some(&moved_ino) = from_entries.get(from_name) else {
            return Err((NfsStat3::NoEnt, err_from, err_to));
        };
        let mut moved_inode = self
            .store
            .get_inode(moved_ino)
            .map_err(|err| (change_failed(&err), err_from, err_to))?
            .ok_or((NfsStat3::NoEnt, err_from, err_to))?;

        if moved_inode.artifact_published {
            return Err((NfsStat3::RoFs, err_from, err_to));
        }
        if moved_inode.ftype == FType3::Dir && self.is_same_or_descendant(moved_ino, to_dir_ino) {
            return Err((NfsStat3::Inval, err_from, err_to));
        }

        if from_dir_ino == to_dir_ino && from_name == to_name {
            return Ok((err_from, err_to));
        }
        if moved_inode.ftype != FType3::Dir {
            check_not_workspace_root(&to_rel).map_err(|stat| (stat, err_from, err_to))?;
        }

        let mut to_entries = if from_dir_ino == to_dir_ino {
            from_entries.clone()
        } else {
            self.store
                .get_dirents(to_dir_ino)
                .map_err(|err| (change_failed(&err), err_from, err_to))?
        };

        let mut changes = ObjectChanges::default();
        // What had the new name, and whether that was its last one.
        let mut replaced = None;
        if let Some(&existing_ino) = to_entries.get(to_name) {
            if existing_ino != moved_ino {
                if let Some(mut existing) = self
                    .store
                    .get_inode(existing_ino)
                    .map_err(|err| (change_failed(&err), err_from, err_to))?
                {
                    if existing.ftype == FType3::Dir {
                        if moved_inode.ftype != FType3::Dir {
                            return Err((NfsStat3::IsDir, err_from, err_to));
                        }
                        let sub = self
                            .store
                            .get_dirents(existing_ino)
                            .map_err(|err| (change_failed(&err), err_from, err_to))?;
                        if !sub.is_empty() {
                            return Err((NfsStat3::NotEmpty, err_from, err_to));
                        }
                        changes.removed.push(existing_ino);
                        replaced = Some((existing_ino, true));
                    } else {
                        if moved_inode.ftype == FType3::Dir {
                            return Err((NfsStat3::NotDir, err_from, err_to));
                        }
                        existing.nlink = existing.nlink.saturating_sub(1);
                        replaced = Some((existing_ino, existing.nlink == 0));
                        if existing.nlink == 0 {
                            changes.removed.push(existing_ino);
                        } else {
                            changes.inodes.push(existing);
                        }
                    }
                }
            }
        }

        let now = self.store.next_monotonic_ns();
        from_entries.remove(from_name);
        from_dir.mtime_ns = now;
        from_dir.ctime_ns = now;
        if from_dir_ino == to_dir_ino {
            from_entries.insert(to_name.to_owned(), moved_ino);
            to_dir = from_dir.clone();
        } else {
            to_entries.insert(to_name.to_owned(), moved_ino);
            if moved_inode.ftype == FType3::Dir {
                from_dir.nlink = from_dir.nlink.saturating_sub(1).max(2);
                to_dir.nlink = to_dir.nlink.saturating_add(1);
            }
            to_dir.mtime_ns = now;
            to_dir.ctime_ns = now;
            changes.inodes.push(to_dir.clone());
            changes.dirents.push((to_dir_ino, to_entries));
        }
        changes.inodes.push(from_dir.clone());
        changes.dirents.push((from_dir_ino, from_entries));

        // Publishing via atomic RENAME3 into `artifacts/` marks the file read-only (`NFS3ERR_ROFS`).
        if to_rel.starts_with("artifacts/") && moved_inode.ftype == FType3::Reg {
            moved_inode.artifact_published = true;
        }
        moved_inode.ctime_ns = now;
        changes.inodes.push(moved_inode);
        // All of it or nothing, so a rename that fails loses neither of the two files.
        self.store
            .apply(&changes, Room::Reserve)
            .map_err(|err| (change_failed(&err), err_from, err_to))?;
        if let Some((existing_ino, is_last)) = replaced {
            if is_last {
                self.drop_extents(existing_ino, 0);
            }
            self.unlink_parent_ref(existing_ino, to_dir_ino, to_name, is_last);
        }
        if let Ok(mut pm) = self.parent_map.write() {
            pm.insert(moved_ino, (to_dir_ino, to_name.to_owned()));
        }

        Ok((
            WccData {
                before: Some(pre_from.to_wcc_attr()),
                after: Some(from_dir.to_fattr3()),
            },
            WccData {
                before: Some(pre_to.to_wcc_attr()),
                after: Some(to_dir.to_fattr3()),
            },
        ))
    }

    /// `NFSPROC3_LINK` (hard links used natively by `git`).
    #[allow(clippy::result_large_err)]
    pub fn link(
        &self,
        file_ino: u64,
        dir_ino: u64,
        name: &str,
    ) -> std::result::Result<(FAttr3, WccData), (NfsStat3, Option<FAttr3>, WccData)> {
        let empty_wcc = WccData {
            before: None,
            after: None,
        };
        if let Err(stat) = validate_entry_name(name) {
            return Err((stat, None, empty_wcc));
        }
        if file_ino == VIRTUAL_ALLOWED_SIGNERS_INO {
            return Err((
                NfsStat3::RoFs,
                Some(self.virtual_allowed_signers_attr()),
                empty_wcc,
            ));
        }
        let _guard = self
            .meta_lock
            .lock()
            .map_err(|_| (NfsStat3::Io, None, empty_wcc))?;
        let mut target = self
            .store
            .get_inode(file_ino)
            .map_err(|err| (change_failed(&err), None, empty_wcc))?
            .ok_or((NfsStat3::Stale, None, empty_wcc))?;
        let mut dir = self
            .store
            .get_inode(dir_ino)
            .map_err(|err| (change_failed(&err), Some(target.to_fattr3()), empty_wcc))?
            .ok_or((NfsStat3::Stale, Some(target.to_fattr3()), empty_wcc))?;
        let pre_dir = dir.to_fattr3();
        let err_wcc = WccData {
            before: Some(pre_dir.to_wcc_attr()),
            after: Some(pre_dir),
        };
        if target.ftype == FType3::Dir {
            return Err((NfsStat3::IsDir, Some(target.to_fattr3()), err_wcc));
        }
        if target.artifact_published {
            return Err((NfsStat3::RoFs, Some(target.to_fattr3()), err_wcc));
        }
        if dir.ftype != FType3::Dir {
            return Err((NfsStat3::NotDir, Some(target.to_fattr3()), err_wcc));
        }
        let src_rel = self.rel_path_for(file_ino, None);
        let dest_rel = self.rel_path_for(dir_ino, Some(name));
        let ignore = self
            .ignore
            .read()
            .map_or_else(|_| SpaceIgnore::with_defaults(), |g| g.clone());
        if route_path(&src_rel, &ignore) != route_path(&dest_rel, &ignore) {
            return Err((NfsStat3::XDev, Some(target.to_fattr3()), err_wcc));
        }
        if let Err(stat) = self.check_write_allowed(&src_rel, WriteKind::CreateOrMutate) {
            return Err((stat, Some(target.to_fattr3()), err_wcc));
        }
        if let Err(stat) = self.check_write_allowed(&dest_rel, WriteKind::CreateOrMutate) {
            return Err((stat, Some(target.to_fattr3()), err_wcc));
        }
        let mut entries = self
            .store
            .get_dirents(dir_ino)
            .map_err(|err| (change_failed(&err), Some(target.to_fattr3()), err_wcc))?;
        if entries.contains_key(name) {
            return Err((NfsStat3::Exist, Some(target.to_fattr3()), err_wcc));
        }
        check_not_workspace_root(&dest_rel)
            .map_err(|stat| (stat, Some(target.to_fattr3()), err_wcc))?;
        let now = self.store.next_monotonic_ns();
        let pre_target = target.to_fattr3();
        target.nlink = target.nlink.saturating_add(1);
        target.ctime_ns = now;
        entries.insert(name.to_owned(), file_ino);
        dir.mtime_ns = now;
        dir.ctime_ns = now;
        let changes = ObjectChanges {
            inodes: vec![target.clone(), dir.clone()],
            dirents: vec![(dir_ino, entries)],
            removed: Vec::new(),
        };
        self.store
            .apply(&changes, Room::Free)
            .map_err(|err| (change_failed(&err), Some(pre_target), err_wcc))?;
        if let Ok(mut ex) = self.extra_links.write() {
            ex.entry(file_ino)
                .or_default()
                .push((dir_ino, name.to_owned()));
        }
        Ok((
            target.to_fattr3(),
            WccData {
                before: Some(pre_dir.to_wcc_attr()),
                after: Some(dir.to_fattr3()),
            },
        ))
    }

    /// `NFSPROC3_READDIR` / `NFSPROC3_READDIRPLUS` listing with `.` and `..` and virtual `allowed_signers`.
    pub fn readdir(
        &self,
        dir_ino: u64,
        cookie: u64,
    ) -> std::result::Result<ReadDirResult, (NfsStat3, Option<FAttr3>)> {
        let dir = self
            .store
            .get_inode(dir_ino)
            .map_err(|_| (NfsStat3::Io, None))?
            .ok_or((NfsStat3::Stale, None))?;
        let dir_attr = dir.to_fattr3();
        if dir.ftype != FType3::Dir {
            return Err((NfsStat3::NotDir, Some(dir_attr)));
        }

        let parent_ino = if dir_ino == ROOT_INO {
            ROOT_INO
        } else {
            self.parent_map
                .read()
                .ok()
                .and_then(|pm| pm.get(&dir_ino).map(|(p, _)| *p))
                .unwrap_or(ROOT_INO)
        };
        let parent_attr = self.getattr(parent_ino).unwrap_or(dir_attr);

        let mut all = Vec::new();
        all.push(DirEntryItem {
            ino: dir_ino,
            name: ".".to_owned(),
            cookie: 1,
            attr: dir_attr,
        });
        all.push(DirEntryItem {
            ino: parent_ino,
            name: "..".to_owned(),
            cookie: 2,
            attr: parent_attr,
        });

        if self.is_kleya_space_dir(dir_ino) {
            all.push(DirEntryItem {
                ino: VIRTUAL_ALLOWED_SIGNERS_INO,
                name: "allowed_signers".to_owned(),
                cookie: 3,
                attr: self.virtual_allowed_signers_attr(),
            });
        }

        let entries = self
            .store
            .get_dirents(dir_ino)
            .map_err(|_| (NfsStat3::Io, Some(dir_attr)))?;
        for (name, child_ino) in entries {
            if let Ok(attr) = self.getattr(child_ino) {
                all.push(DirEntryItem {
                    ino: child_ino,
                    cookie: name_cookie(&name),
                    name,
                    attr,
                });
            }
        }

        all.retain(|item| item.cookie > cookie);
        all.sort_unstable_by_key(|item| item.cookie);
        Ok(ReadDirResult {
            dir_attr,
            entries: all,
            eof: true,
        })
    }
}
