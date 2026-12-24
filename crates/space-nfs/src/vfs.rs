//! Virtual filesystem engine enforcing `kleya-space` four-slice rules, `CREATE3 EXCLUSIVE`
//! idempotency, exact `wcc_data`, virtual `allowed_signers`, and cold-chunk hydration.

mod artifacts;
mod capture;
mod claims;
mod contributed;
mod edit_times;
mod keep;
mod links;
mod marks;
mod meta_lock;
mod reclaim;

pub use {
    capture::{Capture, HeldFile},
    contributed::{NewObject, SharedChange},
    edit_times::EditTimes,
    keep::{Kept, RemoteFile},
    marks::UnflushedContent,
    reclaim::{FlushedFile, Reclaimed},
};

use crate::{
    claims::SharedClaims,
    flights::{in_order, ChunkFlights, ChunkHydrator, ColdReadPolicy, Unavailable},
    gate::{LeaseGate, Writes},
    inode_locks::{ExclusiveInodeLock, InodeLocks},
    limits::CREATE_ATTEMPTS_MAX,
    proto::{access3, CreateHow3, FAttr3, FType3, NfsStat3, SAttr3, WccData},
    readahead::ReadAhead,
    siblings::Siblings,
    storage::{
        EncryptedLocalStore, Room, StoreTx, StoredInode, ROOT_INO, VIRTUAL_ALLOWED_SIGNERS_INO,
    },
    volume::is_out_of_space,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use meta_lock::MetaLock;
use space_core::{
    access::Revocations,
    artifacts::is_removed,
    crypto::format_allowed_signers,
    limits::{FILE_BYTES_MAX, FILE_NAME_BYTES_MAX, HYDRATION_FILE_INFLIGHT_MAX, MODE_MASK},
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
        Arc, PoisonError, RwLock,
    },
};
use tokio::sync::watch;

mod staging;

use claims::Place;

pub use staging::Staged;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteKind {
    CreateOrMutate,
    /// A change to a directory that succeeds for one program only, such as an exclusive creation.
    Exclusive,
    ModifyInPlace,
    /// No change yet. The answer is not to depend on what the [`LeaseGate`] says at the moment.
    Permission,
}

fn validate_entry_name(name: &str) -> std::result::Result<(), NfsStat3> {
    if name.len() > FILE_NAME_BYTES_MAX {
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

/// Fetch an inode in a transaction, or say why the operation cannot go on.
fn load_or_wcc(
    tx: &StoreTx<'_>,
    ino: u64,
) -> std::result::Result<StoredInode, (NfsStat3, WccData)> {
    let empty = WccData {
        before: None,
        after: None,
    };
    tx.inode(ino)
        .map_err(|_| (NfsStat3::Io, empty))?
        .ok_or((NfsStat3::Stale, empty))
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

/// Directory and name of each inode.
type ParentMap = BTreeMap<u64, (u64, String)>;

/// Core `NFSv3` virtual filesystem backed by [`EncryptedLocalStore`].
pub struct SpaceVfs {
    space_name: SpaceName,
    store: Arc<EncryptedLocalStore>,
    flights: ChunkFlights,
    ignore: RwLock<SpaceIgnore>,
    active_leases: RwLock<BTreeSet<WorkspaceName>>,
    fenced_workspaces: RwLock<BTreeSet<WorkspaceName>>,
    /// Asked before each change to a leased workspace.
    gate: Option<Arc<dyn LeaseGate>>,
    /// The files in `shared/claims/`.
    claims: Option<Arc<dyn SharedClaims>>,
    holds_replies: bool,
    online: AtomicBool,
    allowed_signers: RwLock<(Vec<u8>, u64)>,
    parent_map: RwLock<ParentMap>,
    extra_links: RwLock<BTreeMap<u64, Vec<(u64, String)>>>,
    siblings: Siblings,
    readahead: ReadAhead,
    mount_root: RwLock<Option<String>>,
    /// Orders the changes of one file, some of which wait for its remote content.
    inode_locks: InodeLocks,
    meta_lock: MetaLock,
    edit_clock: edit_times::EditClock,
    reclaim: reclaim::Reclaim,
    /// Git packs that come from other hosts, so that writing them is no edit.
    foreign_packs: Mutex<BTreeSet<String>>,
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
        let flights = ChunkFlights::new(Arc::clone(&store), hydrator, cold_policy);
        let meta_lock = MetaLock::new(&store);
        let vfs = Self {
            space_name,
            store,
            flights,
            ignore: RwLock::new(SpaceIgnore::with_defaults()),
            active_leases: RwLock::new(BTreeSet::new()),
            fenced_workspaces: RwLock::new(BTreeSet::new()),
            gate: None,
            claims: None,
            holds_replies: cold_policy.holds_replies(),
            online: AtomicBool::new(true),
            allowed_signers: RwLock::new((Vec::new(), now_ns)),
            parent_map: RwLock::new(BTreeMap::new()),
            extra_links: RwLock::new(BTreeMap::new()),
            siblings: Siblings::default(),
            readahead: ReadAhead::default(),
            mount_root: RwLock::new(None),
            inode_locks: InodeLocks::default(),
            meta_lock,
            edit_clock: edit_times::EditClock::default(),
            reclaim: reclaim::Reclaim::default(),
            foreign_packs: Mutex::default(),
        };
        vfs.ensure_skeleton()?;
        vfs.uncover_local_claims()?;
        vfs.rebuild_parent_map()?;
        Ok(vfs)
    }

    /// Ask `gate` before each change to a leased workspace.
    #[must_use]
    pub fn with_lease_gate(mut self, gate: Arc<dyn LeaseGate>) -> Self {
        self.gate = Some(gate);
        self
    }

    /// Whether workspaces are held up, if a change to one is to wait for the end of that and not
    /// to be put off with `NFS3ERR_JUKEBOX`.
    pub(crate) fn holds_to_wait_for(&self) -> Option<watch::Receiver<bool>> {
        let gate = self.gate.as_ref().filter(|_| self.holds_replies);
        gate.map(|gate| gate.holds())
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
    /// The removal of a file does not wait for its lock. The inode and its extents go in one
    /// transaction, so a holder that still finds the inode after it has read extents has read all
    /// of them.
    #[must_use]
    pub const fn inode_locks(&self) -> &InodeLocks {
        &self.inode_locks
    }

    /// The flights that bring this Space's cold chunks.
    #[must_use]
    pub const fn flights(&self) -> &ChunkFlights {
        &self.flights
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

    /// Fence a workspace that another host has taken: it is read-only from now on.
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

    /// Note whether the object store can be reached. While it cannot, what is to succeed on one
    /// host only fails in `shared/`.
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
        let mut tx = self.store.begin(Room::Free)?;
        let now_ns = self.store.next_monotonic_ns();
        let ino = tx.alloc_ino()?;
        let mut inode = self.new_inode(ino, FType3::Reg, mode, now_ns);
        inode.size = size;
        inode.remote_payload = Some(payload);
        inode.remote_manifest = manifest.map(Arc::new);
        inode.artifact_published = artifact_published;
        tx.put_inode(&inode)?;
        let mut entries = tx.dirents(parent_ino)?;
        entries.insert(name.to_owned(), ino);
        self.touch_directory(&mut tx, parent_ino, |_| {})?;
        tx.put_dirents(parent_ino, &entries)?;
        tx.commit()?;
        if let Ok(mut pm) = self.parent_map.write() {
            pm.insert(ino, (parent_ino, name.to_owned()));
        }
        Ok(ino)
    }

    /// Change a directory, and say so in its times. Needs the metadata lock.
    fn touch_directory(
        &self,
        tx: &mut StoreTx<'_>,
        ino: u64,
        change: impl FnOnce(&mut StoredInode),
    ) -> Result<()> {
        if let Some(mut dir) = tx.inode(ino)? {
            assert_eq!(dir.ftype, FType3::Dir);
            change(&mut dir);
            let now = self.store.next_monotonic_ns();
            let now = now.max(dir.ctime_ns.saturating_add(1));
            dir.mtime_ns = now;
            dir.ctime_ns = now;
            tx.put_inode(&dir)?;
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
        let mut tx = self.store.begin(Room::Free)?;
        self.touch_directory(&mut tx, dir_ino, |dir| dir.mode = mode & MODE_MASK)?;
        tx.commit()?;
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
        let mut tx = self.store.begin(Room::Reserve)?;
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
            self.ensure_dir_in(&mut tx, path)?;
        }
        tx.commit()
    }

    fn new_inode(&self, ino: u64, ftype: FType3, mode: u32, now_ns: u64) -> StoredInode {
        let owner = (self.store.owner_uid(), self.store.owner_gid());
        StoredInode::new(ino, ftype, mode, owner, now_ns)
    }

    fn ensure_dir_path(&self, segments: &[&str]) -> Result<u64> {
        let _guard = self
            .meta_lock
            .lock()
            .map_err(|_| SpaceError::Io(std::io::Error::other("meta_lock poisoned")))?;
        let mut tx = self.store.begin(Room::Reserve)?;
        let (dir_ino, made) = self.ensure_dir_in(&mut tx, segments)?;
        tx.commit()?;
        if let Ok(mut pm) = self.parent_map.write() {
            pm.extend(made);
        }
        Ok(dir_ino)
    }

    /// Create what is missing of a directory path. Returns the inode of its last part, and where
    /// each new directory is.
    fn ensure_dir_in(&self, tx: &mut StoreTx<'_>, segments: &[&str]) -> Result<(u64, ParentMap)> {
        let mut made = BTreeMap::new();
        let mut cur = ROOT_INO;
        for seg in segments {
            let mut entries = tx.dirents(cur)?;
            if let Some(&child) = entries.get(*seg) {
                cur = child;
                continue;
            }
            let now = self.store.next_monotonic_ns();
            let child_ino = tx.alloc_ino()?;
            tx.put_inode(&self.new_inode(child_ino, FType3::Dir, 0o755, now))?;
            tx.put_dirents(child_ino, &BTreeMap::new())?;
            entries.insert((*seg).to_owned(), child_ino);
            tx.put_dirents(cur, &entries)?;
            if let Some(mut parent) = tx.inode(cur)? {
                parent.nlink = parent.nlink.saturating_add(1);
                parent.mtime_ns = now;
                parent.ctime_ns = now;
                tx.put_inode(&parent)?;
            }
            made.insert(child_ino, (cur, (*seg).to_owned()));
            cur = child_ino;
        }
        Ok((cur, made))
    }

    fn rebuild_parent_map(&self) -> Result<()> {
        let mut stack = vec![ROOT_INO];
        let mut map = BTreeMap::new();
        let mut extras: BTreeMap<u64, Vec<(u64, String)>> = BTreeMap::new();
        let mut flushed = BTreeMap::new();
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
                    } else if child.is_flushed() {
                        flushed.insert(child_ino, child.ctime_ns);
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
        self.reclaim.replace_flushed(flushed);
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

    fn check_workspace_writable(
        &self,
        ws: &WorkspaceName,
        kind: WriteKind,
    ) -> std::result::Result<(), NfsStat3> {
        let leased = self.active_leases.read().is_ok_and(|g| g.contains(ws));
        let fenced = self.fenced_workspaces.read().is_ok_and(|g| g.contains(ws));
        if !leased || fenced {
            return Err(NfsStat3::RoFs);
        }
        let gate = self.gate.as_ref();
        let gate = gate.filter(|_| kind != WriteKind::Permission);
        let writes = gate.map(|gate| gate.writes(ws));
        match writes.unwrap_or(Writes::Allowed) {
            Writes::Allowed => Ok(()),
            Writes::Held => Err(NfsStat3::Jukebox),
            Writes::Refused => Err(NfsStat3::RoFs),
        }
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
            | SliceRoute::ContributionReadOnly
            | SliceRoute::RootVirtual
            | SliceRoute::Coord {
                read_only_virtual: true,
                ..
            } => Err(NfsStat3::RoFs),
            SliceRoute::Coord {
                is_shared: true, ..
            } => {
                if kind == WriteKind::Exclusive && !self.is_online() {
                    Err(NfsStat3::Io)
                } else {
                    Ok(())
                }
            }
            SliceRoute::Coord { .. } | SliceRoute::UnionCas { .. } => Ok(()),
            SliceRoute::LeasedWorkspace(ws) | SliceRoute::LocalScratch(ws) => {
                self.check_workspace_writable(&ws, kind)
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

    fn begin_or_wcc(&self, room: Room) -> std::result::Result<StoreTx<'_>, (NfsStat3, WccData)> {
        let empty = WccData {
            before: None,
            after: None,
        };
        let begun = self.store.begin(room);
        begun.map_err(|err| (change_failed(&err), empty))
    }

    /// `NFSPROC3_GETATTR`
    pub fn getattr(&self, ino: u64) -> std::result::Result<FAttr3, NfsStat3> {
        if ino == VIRTUAL_ALLOWED_SIGNERS_INO {
            return Ok(self.virtual_allowed_signers_attr());
        }
        if let Some(found) = self.claims_getattr(ino) {
            return found;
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
        if let Some(found) = self.claims_access(ino) {
            return found.map(|(allowed, attr)| (requested & allowed, attr));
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
        let names = self.names_of(ino);
        // Linux keeps a refusal until the file changes, and would go on refusing to open it once
        // a pause has ended. So only the change itself is told of a hold or a pause.
        let writable = self.check_names(&names, WriteKind::Permission).is_ok()
            || matches!(
                names[0].as_str(),
                "" | "repo"
                    | "ws"
                    | "repo/.git"
                    | "repo/.git/worktrees"
                    | "repo/.jj"
                    | "repo/.jj/repo"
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
        if let Some(found) = self.claims_lookup(dir_ino, name) {
            return found;
        }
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
        if Self::is_claims_object(ino) {
            return Err((NfsStat3::Inval, self.getattr(ino).ok()));
        }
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

    fn parent_of(&self, ino: u64) -> Option<(u64, String)> {
        let parents = self.parent_map.read();
        let parents = parents.unwrap_or_else(PoisonError::into_inner);
        parents.get(&ino).cloned()
    }

    /// Queue other files of the directory if this read of `file_ino` makes them likely to be read.
    /// Called before the read asks for its own chunk `digest`, so that its request can bring them
    /// as well.
    fn prefetch_siblings(&self, file_ino: u64, digest: &Blake3Digest) {
        let is_cold = !self.store.has_cached_chunk(digest);
        let Some((directory, name)) = self.parent_of(file_ino) else {
            return;
        };
        let parent = (directory, name.as_str());
        let mut chunks = self.siblings.note(&self.store, parent, file_ino, is_cold);
        // Packlets have them in this order, so that the first request can bring many of them.
        chunks.sort_unstable();
        if is_cold {
            self.flights.prefetch_behind(digest, &chunks);
        } else {
            self.flights.prefetch(&chunks);
        }
    }

    /// Queue the chunks that will be needed next if the file is read from start to end.
    fn read_ahead(&self, inode: &StoredInode, offset: u64, count: usize) {
        let Some(manifest) = inode.remote_manifest.as_deref() else {
            return;
        };
        let end = offset.saturating_add(count as u64).min(inode.size);
        let first = manifest.partition_point(|chunk| chunk.offset + u64::from(chunk.len) <= offset);
        let behind = manifest.partition_point(|chunk| chunk.offset < end);
        if first >= behind {
            return;
        }
        let read = first..behind;
        let next = self.readahead.note(inode.ino, read, end, manifest.len());
        let next = manifest[next].iter().map(|chunk| chunk.blake3);
        let missing: Vec<Blake3Digest> = next
            .filter(|digest| !self.store.has_cached_chunk(digest))
            .collect();
        self.flights.prefetch(&missing);
    }

    async fn hydrate_chunk(
        &self,
        file_ino: u64,
        digest: &Blake3Digest,
    ) -> std::result::Result<Arc<Vec<u8>>, NfsStat3> {
        self.prefetch_siblings(file_ino, digest);
        let read = self.flights.read(digest).await;
        let chunk = read.map_err(|unavailable| match unavailable {
            Unavailable::NotYet => NfsStat3::Jukebox,
            Unavailable::Missing | Unavailable::Failed(_) => {
                // The other files may not have come either.
                if let Some((directory, _)) = self.parent_of(file_ino) {
                    self.siblings.forget(directory);
                }
                NfsStat3::Io
            }
        })?;
        Ok(chunk.bytes)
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
        if let Some(read) = self.claims_read(ino, offset, count) {
            return read;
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

        let read = self.store.read_local(ino, offset, count as usize);
        let read = read.map_err(|_| (NfsStat3::Io, Some(attr)))?;
        let (inode, local) = read.ok_or((NfsStat3::Stale, None))?;
        let attr = inode.to_fattr3();
        let data = if let Some(data) = local {
            data
        } else {
            self.read_ahead(&inode, offset, count as usize);
            self.read_remote_payload(&inode, offset, count as usize)
                .await
                .map_err(|e| (e, Some(attr)))?
        };
        let eof = offset.saturating_add(data.len() as u64) >= inode.size;
        Ok(ReadResult { attr, data, eof })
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
                let mut slices = slices.into_iter();
                let next = || {
                    let slice = slices.next()?;
                    Some(async move {
                        let chunk = self.hydrate_chunk(inode.ino, &slice.blake3).await?;
                        Ok((chunk, slice))
                    })
                };
                in_order(HYDRATION_FILE_INFLIGHT_MAX, next, |(chunk, slice)| {
                    let end = slice.in_chunk_offset + slice.copy_len;
                    let part = chunk.get(slice.in_chunk_offset..end);
                    out.extend_from_slice(part.ok_or(NfsStat3::Io)?);
                    Ok(())
                })
                .await?;
                Ok(out)
            }
            _ => Err(NfsStat3::Io),
        }
    }

    /// Fetch the content of a remote file, for a change that needs all of it. Returns `None` if
    /// the content is local already.
    ///
    /// The change itself then stores it, so the file stays remote until that is committed. Only
    /// this method waits while the inode is locked, and nothing has been changed by then.
    async fn fetch_remote_content(
        &self,
        lock: &ExclusiveInodeLock,
    ) -> std::result::Result<Option<Vec<u8>>, NfsStat3> {
        let inode = self.store.get_inode(lock.ino());
        let inode = inode.map_err(|_| NfsStat3::Io)?.ok_or(NfsStat3::Stale)?;
        assert_eq!(inode.ino, lock.ino());
        if !inode.is_remote() {
            return Ok(None);
        }
        let full_len = usize::try_from(inode.size).map_err(|_| NfsStat3::FBig)?;
        let _wait = lock.wait_long();
        let content = self.read_remote_payload(&inode, 0, full_len).await?;
        if content.len() != full_len {
            return Err(NfsStat3::Io);
        }
        Ok(Some(content))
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

    /// Delete what the extents of `inode` hold beyond its size or beyond `new_size`, before the
    /// file gets that size.
    ///
    /// A failed transaction leaves nothing there. Should anything else have, it must read as zeros
    /// once the file grows.
    fn cut_extents(
        tx: &mut StoreTx<'_>,
        inode: &StoredInode,
        new_size: u64,
    ) -> std::result::Result<(), NfsStat3> {
        assert_eq!(inode.ftype, FType3::Reg);
        let end = new_size.min(inode.size);
        let cut = tx.truncate_extents(inode.ino, end);
        cut.map(drop).map_err(|err| change_failed(&err))
    }

    /// Commit a new object with its entry in `dir`, whose other `entries` are given.
    fn commit_new(
        &self,
        mut tx: StoreTx<'_>,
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
        let mut store = || {
            tx.put_inode(new)?;
            if new.ftype == FType3::Dir {
                tx.put_dirents(new.ino, &BTreeMap::new())?;
            }
            tx.put_dirents(dir.ino, &entries)?;
            tx.put_inode(dir)
        };
        let rel = self.rel_path_for(dir.ino, Some(name));
        let stored = store().and_then(|()| self.commit_edit(tx, &[&rel]));
        stored.map_err(|err| {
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
    ) -> std::result::Result<(StoredInode, Vec<String>, WccData), (NfsStat3, WccData)> {
        let inode = self.load_inode_or_wcc(ino)?;
        let err_wcc = unchanged(&inode);
        if inode.ftype != FType3::Reg {
            return Err((NfsStat3::IsDir, err_wcc));
        }
        if inode.artifact_published {
            return Err((NfsStat3::RoFs, err_wcc));
        }
        let names = self.names_of(ino);
        self.check_change_allowed(&names)
            .map_err(|stat| (stat, err_wcc))?;
        checked_file_size(offset.checked_add(len as u64)).map_err(|stat| (stat, err_wcc))?;
        Ok((inode, names, err_wcc))
    }

    /// `NFSPROC3_WRITE`
    pub async fn write(
        &self,
        ino: u64,
        offset: u64,
        data: &[u8],
    ) -> std::result::Result<WriteResult, (NfsStat3, WccData)> {
        match self.write_once(ino, offset, data).await {
            Err((NfsStat3::NoSpc, _)) if self.reclaim_at_once(data.len() as u64, Some(ino)) => {
                self.write_once(ino, offset, data).await
            }
            done => done,
        }
    }

    async fn write_once(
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
        if let Some(written) = self.claims_write(ino, offset, data).await {
            return written;
        }
        let lock = self.inode_locks.exclusive(ino).await;
        let (_, _, err_wcc) = self.check_write(ino, offset, data.len())?;
        let content = self.fetch_remote_content(&lock).await;
        let content = content.map_err(|stat| (stat, err_wcc))?;

        let _guard = self.meta_lock.lock().map_err(|_| (NfsStat3::Io, err_wcc))?;
        let (mut current, names, err_wcc) = self.check_write(ino, offset, data.len())?;
        assert!(content.is_some() || !current.is_remote());
        let payload = self.maybe_normalize_git_worktree_bytes(&names[0], offset, data);
        let written_len = payload.len();
        let reported_len = u32::try_from(data.len()).unwrap_or(u32::MAX);

        let mut tx = self
            .store
            .begin(Room::Free)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        // Extents that a remote file has are not its content.
        tx.write_whole(ino, content.as_deref())
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let pre_wcc = current.to_fattr3().to_wcc_attr();

        if payload.len() != data.len() && offset == 0 {
            tx.truncate_extents(ino, payload.len() as u64)
                .map_err(|err| (change_failed(&err), err_wcc))?;
            current.size = payload.len() as u64;
        }
        if offset > current.size {
            Self::cut_extents(&mut tx, &current, offset).map_err(|stat| (stat, err_wcc))?;
        }
        tx.write_extents(ino, offset, &payload)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let end_off = offset.saturating_add(written_len as u64);
        assert!(end_off <= FILE_BYTES_MAX);
        if written_len > 0 && end_off > current.size {
            current.size = end_off;
        }
        let now = self.store.next_monotonic_ns();
        current.change_content(now);
        current.mtime_ns = now;
        current.ctime_ns = now;
        tx.put_inode(&current)
            .and_then(|()| self.commit_edit(tx, &names))
            .map_err(|err| (change_failed(&err), err_wcc))?;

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
    ) -> std::result::Result<(StoredInode, Vec<String>, WccData), (NfsStat3, WccData)> {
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
        let names = self.names_of(ino);
        self.check_change_allowed(&names).map_err(refused)?;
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
        Ok((inode, names, err_wcc))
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
        match self.setattr_once(ino, sattr, guard_ctime).await {
            Err((NfsStat3::NoSpc, _)) if self.reclaim_at_once(1, Some(ino)) => {
                self.setattr_once(ino, sattr, guard_ctime).await
            }
            done => done,
        }
    }

    async fn setattr_once(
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
        if let Some(set) = self.claims_setattr(ino, &sattr, guard_ctime).await {
            return set;
        }
        let lock = self.inode_locks.exclusive(ino).await;
        let (_, _, err_wcc) = self.check_setattr(ino, &sattr, guard_ctime)?;
        let content = if sattr.size.is_some_and(|size| size > 0) {
            let content = self.fetch_remote_content(&lock).await;
            content.map_err(|stat| (stat, err_wcc))?
        } else {
            None
        };
        let _guard = self.meta_lock.lock().map_err(|_| (NfsStat3::Io, err_wcc))?;
        let (mut current, names, err_wcc) = self.check_setattr(ino, &sattr, guard_ctime)?;
        assert!(
            content.is_some() || !current.is_remote() || sattr.size.is_none_or(|size| size == 0)
        );
        let mut tx = self
            .store
            .begin(Room::Reserve)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        // Extents that a remote file has are not its content.
        tx.write_whole(ino, content.as_deref())
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let pre_wcc = current.to_fattr3().to_wcc_attr();
        let now = self.store.next_monotonic_ns();

        if let Some(mode) = sattr.mode {
            current.mode = mode & MODE_MASK;
        }
        if let Some(new_size) = sattr.size {
            Self::cut_extents(&mut tx, &current, new_size).map_err(|stat| (stat, err_wcc))?;
            current.size = new_size;
            current.change_content(now);
            current.mtime_ns = now;
        }
        if let Some(at) = sattr.atime {
            current.atime_ns = at.map_or(now, crate::proto::NfsTime3::to_nanos);
        }
        if let Some(mt) = sattr.mtime {
            current.mtime_ns = mt.map_or(now, crate::proto::NfsTime3::to_nanos);
        }
        current.ctime_ns = now;
        tx.put_inode(&current)
            .and_then(|()| {
                if sattr.is_edit() {
                    self.commit_edit(tx, &names)
                } else {
                    tx.commit()
                }
            })
            .map_err(|err| (change_failed(&err), err_wcc))?;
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
        let wkind = match how {
            CreateHow3::Exclusive(_) | CreateHow3::Guarded(_) => WriteKind::Exclusive,
            CreateHow3::Unchecked(_) => WriteKind::CreateOrMutate,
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
                CreateHow3::Unchecked(_) => self
                    .check_change_allowed(&self.names_of(existing_ino))
                    .map_err(refused)?,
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
        match self.create_once(dir_ino, name, how).await {
            Err((NfsStat3::NoSpc, _)) if self.reclaim_at_once(1, None) => {
                self.create_once(dir_ino, name, how).await
            }
            done => done,
        }
    }

    async fn create_once(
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
        match self.claims_place(dir_ino, name) {
            Place::Elsewhere | Place::Shared => {}
            Place::ClaimsDir if matches!(how, CreateHow3::Unchecked(_)) => {
                return Err((NfsStat3::IsDir, none));
            }
            Place::ClaimsDir => return Err((NfsStat3::Exist, none)),
            Place::Claim => return self.claims_create(dir_ino, name, how).await,
        }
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
            let content = if size > 0 {
                match self.fetch_remote_content(&lock).await {
                    Ok(content) => content,
                    Err(NfsStat3::Stale) => continue,
                    Err(stat) => return Err((stat, err_wcc)),
                }
            } else {
                None
            };
            let _guard = self.meta_lock.lock().map_err(|_| (NfsStat3::Io, none))?;
            let target = self.check_create(dir_ino, name, how)?;
            if target.existing.as_ref().map(|inode| inode.ino) == Some(lock.ino()) {
                return self.commit_create(target, name, how, content.as_deref());
            }
            // The name stands for another file, or for none. That one is what the caller wants.
        }
        Err((NfsStat3::Jukebox, none))
    }

    /// Carry out a `CREATE3` that has been checked, under the same `meta_lock`. An existing file
    /// that gets a size is locked, and `content` is what it holds if that was remote.
    fn commit_create(
        &self,
        target: CreateTarget,
        name: &str,
        how: CreateHow3,
        content: Option<&[u8]>,
    ) -> std::result::Result<CreatedEntry, (NfsStat3, WccData)> {
        let dir_wcc = unchanged(&target.dir);
        match (target.existing, how) {
            (Some(existing), CreateHow3::Unchecked(sattr)) => self
                .update_existing(existing, &sattr, content)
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
        content: Option<&[u8]>,
    ) -> std::result::Result<StoredInode, NfsStat3> {
        assert_eq!(existing.ftype, FType3::Reg);
        let now = self.store.next_monotonic_ns();
        let mut tx = self
            .store
            .begin(Room::Reserve)
            .map_err(|err| change_failed(&err))?;
        if let Some(new_size) = sattr.size {
            assert!(content.is_some() || !existing.is_remote() || new_size == 0);
            tx.write_whole(existing.ino, content)
                .map_err(|err| change_failed(&err))?;
            Self::cut_extents(&mut tx, &existing, new_size)?;
            existing.size = new_size;
            existing.change_content(now);
        }
        if let Some(mode) = sattr.mode {
            existing.mode = mode & MODE_MASK;
        }
        existing.mtime_ns = now;
        existing.ctime_ns = now;
        let names = self.names_of(existing.ino);
        tx.put_inode(&existing)
            .and_then(|()| self.commit_edit(tx, &names))
            .map_err(|err| change_failed(&err))?;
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
        let mut tx = self
            .store
            .begin(Room::Free)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let new_ino = tx
            .alloc_ino()
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let (mode, size, verf) = match how {
            CreateHow3::Unchecked(s) | CreateHow3::Guarded(s) => {
                (s.mode.unwrap_or(0o644), s.size.unwrap_or(0), None)
            }
            CreateHow3::Exclusive(v) => (0o644, 0, Some(v)),
        };
        let mut new_inode = self.new_inode(new_ino, FType3::Reg, mode, now);
        new_inode.size = size;
        new_inode.createverf = verf;
        new_inode.change_content(now);
        dir.mtime_ns = now;
        dir.ctime_ns = now;
        self.commit_new(tx, &new_inode, &dir, entries, name)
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
    pub fn mkdir(
        &self,
        dir_ino: u64,
        name: &str,
        sattr: SAttr3,
    ) -> std::result::Result<CreatedEntry, (NfsStat3, WccData)> {
        match self.mkdir_once(dir_ino, name, sattr) {
            Err((NfsStat3::NoSpc, _)) if self.reclaim_at_once(1, None) => {
                self.mkdir_once(dir_ino, name, sattr)
            }
            done => done,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn mkdir_once(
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
        self.refuse_in_claims(dir_ino, name)
            .map_err(|stat| (stat, WccData::NONE))?;
        let _guard = self.meta_lock.lock().map_err(|_| {
            (
                NfsStat3::Io,
                WccData {
                    before: None,
                    after: None,
                },
            )
        })?;
        let mut tx = self.begin_or_wcc(Room::Free)?;
        let mut dir = load_or_wcc(&tx, dir_ino)?;
        let pre_dir = dir.to_fattr3();
        let err_wcc = WccData {
            before: Some(pre_dir.to_wcc_attr()),
            after: Some(pre_dir),
        };
        if dir.ftype != FType3::Dir {
            return Err((NfsStat3::NotDir, err_wcc));
        }
        let target_rel = self.rel_path_for(dir_ino, Some(name));
        if let Err(stat) = self.check_write_allowed(&target_rel, WriteKind::Exclusive) {
            return Err((stat, err_wcc));
        }
        let entries = tx
            .dirents(dir_ino)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        if entries.contains_key(name) {
            return Err((NfsStat3::Exist, err_wcc));
        }
        let now = self.store.next_monotonic_ns();
        let new_ino = tx
            .alloc_ino()
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let mode = sattr.mode.unwrap_or(0o755);
        let new_dir = self.new_inode(new_ino, FType3::Dir, mode, now);
        dir.nlink = dir.nlink.saturating_add(1);
        dir.mtime_ns = now;
        dir.ctime_ns = now;
        self.commit_new(tx, &new_dir, &dir, entries, name)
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
    pub fn symlink(
        &self,
        dir_ino: u64,
        name: &str,
        target: &str,
        sattr: SAttr3,
    ) -> std::result::Result<CreatedEntry, (NfsStat3, WccData)> {
        match self.symlink_once(dir_ino, name, target, sattr) {
            Err((NfsStat3::NoSpc, _)) if self.reclaim_at_once(1, None) => {
                self.symlink_once(dir_ino, name, target, sattr)
            }
            done => done,
        }
    }

    #[allow(clippy::too_many_lines)]
    fn symlink_once(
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
        self.refuse_in_claims(dir_ino, name)
            .map_err(|stat| (stat, WccData::NONE))?;
        let _guard = self.meta_lock.lock().map_err(|_| {
            (
                NfsStat3::Io,
                WccData {
                    before: None,
                    after: None,
                },
            )
        })?;
        let mut tx = self.begin_or_wcc(Room::Free)?;
        let mut dir = load_or_wcc(&tx, dir_ino)?;
        let pre_dir = dir.to_fattr3();
        let err_wcc = WccData {
            before: Some(pre_dir.to_wcc_attr()),
            after: Some(pre_dir),
        };
        if dir.ftype != FType3::Dir {
            return Err((NfsStat3::NotDir, err_wcc));
        }
        let target_rel = self.rel_path_for(dir_ino, Some(name));
        if let Err(stat) = self.check_write_allowed(&target_rel, WriteKind::Exclusive) {
            return Err((stat, err_wcc));
        }
        let entries = tx
            .dirents(dir_ino)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        if entries.contains_key(name) {
            return Err((NfsStat3::Exist, err_wcc));
        }
        check_not_workspace_root(&target_rel).map_err(|stat| (stat, err_wcc))?;
        let now = self.store.next_monotonic_ns();
        let new_ino = tx
            .alloc_ino()
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let mode = sattr.mode.unwrap_or(0o777);
        let mut lnk = self.new_inode(new_ino, FType3::Lnk, mode, now);
        lnk.size = target.len() as u64;
        lnk.symlink_target = Some(target.to_owned());
        dir.mtime_ns = now;
        dir.ctime_ns = now;
        self.commit_new(tx, &lnk, &dir, entries, name)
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
    pub async fn remove(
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
        if let Place::ClaimsDir | Place::Claim = self.claims_place(dir_ino, name) {
            return self.claims_remove(dir_ino, name).await;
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
        let mut tx = self.begin_or_wcc(Room::Reserve)?;
        let mut dir = load_or_wcc(&tx, dir_ino)?;
        let pre_dir = dir.to_fattr3();
        let err_wcc = WccData {
            before: Some(pre_dir.to_wcc_attr()),
            after: Some(pre_dir),
        };
        if dir.ftype != FType3::Dir {
            return Err((NfsStat3::NotDir, err_wcc));
        }
        let target_rel = self.rel_path_for(dir_ino, Some(name));
        if let Err(stat) = self.check_write_allowed(&target_rel, WriteKind::Exclusive) {
            return Err((stat, err_wcc));
        }
        let mut entries = tx
            .dirents(dir_ino)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let Some(&child_ino) = entries.get(name) else {
            return Err((NfsStat3::NoEnt, err_wcc));
        };
        let mut child = tx
            .inode(child_ino)
            .map_err(|err| (change_failed(&err), err_wcc))?
            .ok_or((NfsStat3::NoEnt, err_wcc))?;
        if child.ftype == FType3::Dir {
            return Err((NfsStat3::IsDir, err_wcc));
        }
        // The name that a client keeps for a program goes when the program closes the file.
        let is_kept = !is_removed(name) && !contributed::is_in_conflict_copy(&target_rel);
        if child.artifact_published && is_kept {
            return Err((NfsStat3::RoFs, err_wcc));
        }
        entries.remove(name);
        tx.put_dirents(dir_ino, &entries)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let now = self.store.next_monotonic_ns();
        child.nlink = child.nlink.saturating_sub(1);
        if child.nlink == 0 {
            tx.delete_inode(child_ino)
                .map_err(|err| (change_failed(&err), err_wcc))?;
        } else {
            child.ctime_ns = now;
            tx.put_inode(&child)
                .map_err(|err| (change_failed(&err), err_wcc))?;
        }
        dir.mtime_ns = now;
        dir.ctime_ns = now;
        tx.put_inode(&dir)
            .and_then(|()| self.commit_edit(tx, &[&target_rel]))
            .map_err(|err| (change_failed(&err), err_wcc))?;
        self.unlink_parent_ref(child_ino, dir_ino, name, child.nlink == 0);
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
        match self.claims_place(dir_ino, name) {
            Place::Elsewhere => {}
            Place::Shared => return Err((NfsStat3::NotEmpty, WccData::NONE)),
            Place::ClaimsDir => return Err((NfsStat3::Perm, WccData::NONE)),
            Place::Claim => return Err((NfsStat3::NotDir, WccData::NONE)),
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
        let mut tx = self.begin_or_wcc(Room::Reserve)?;
        let mut dir = load_or_wcc(&tx, dir_ino)?;
        let pre_dir = dir.to_fattr3();
        let err_wcc = WccData {
            before: Some(pre_dir.to_wcc_attr()),
            after: Some(pre_dir),
        };
        if dir.ftype != FType3::Dir {
            return Err((NfsStat3::NotDir, err_wcc));
        }
        let target_rel = self.rel_path_for(dir_ino, Some(name));
        if let Err(stat) = self.check_write_allowed(&target_rel, WriteKind::Exclusive) {
            return Err((stat, err_wcc));
        }
        let mut entries = tx
            .dirents(dir_ino)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let Some(&child_ino) = entries.get(name) else {
            return Err((NfsStat3::NoEnt, err_wcc));
        };
        let child = tx
            .inode(child_ino)
            .map_err(|err| (change_failed(&err), err_wcc))?
            .ok_or((NfsStat3::NoEnt, err_wcc))?;
        if child.ftype != FType3::Dir {
            return Err((NfsStat3::NotDir, err_wcc));
        }
        let child_entries = tx
            .dirents(child_ino)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        if !child_entries.is_empty() {
            return Err((NfsStat3::NotEmpty, err_wcc));
        }
        entries.remove(name);
        tx.put_dirents(dir_ino, &entries)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        tx.delete_inode(child_ino)
            .map_err(|err| (change_failed(&err), err_wcc))?;
        let now = self.store.next_monotonic_ns();
        dir.nlink = dir.nlink.saturating_sub(1).max(2);
        dir.mtime_ns = now;
        dir.ctime_ns = now;
        tx.put_inode(&dir)
            .and_then(|()| self.commit_edit(tx, &[&target_rel]))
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
        for (dir_ino, name) in [(from_dir_ino, from_name), (to_dir_ino, to_name)] {
            if self.claims_place(dir_ino, name) != Place::Elsewhere {
                return Err((NfsStat3::Perm, empty_wcc, empty_wcc));
            }
        }
        let _guard = self
            .meta_lock
            .lock()
            .map_err(|_| (NfsStat3::Io, empty_wcc, empty_wcc))?;
        let mut tx = self
            .store
            .begin(Room::Reserve)
            .map_err(|err| (change_failed(&err), empty_wcc, empty_wcc))?;
        let mut from_dir = tx
            .inode(from_dir_ino)
            .map_err(|err| (change_failed(&err), empty_wcc, empty_wcc))?
            .ok_or((NfsStat3::Stale, empty_wcc, empty_wcc))?;
        let mut to_dir = tx
            .inode(to_dir_ino)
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
        if let Err(stat) = self.check_write_allowed(&from_rel, WriteKind::Exclusive) {
            return Err((stat, err_from, err_to));
        }
        if let Err(stat) = self.check_write_allowed(&to_rel, WriteKind::Exclusive) {
            return Err((stat, err_from, err_to));
        }

        let mut from_entries = tx
            .dirents(from_dir_ino)
            .map_err(|err| (change_failed(&err), err_from, err_to))?;
        let Some(&moved_ino) = from_entries.get(from_name) else {
            return Err((NfsStat3::NoEnt, err_from, err_to));
        };
        let mut moved_inode = tx
            .inode(moved_ino)
            .map_err(|err| (change_failed(&err), err_from, err_to))?
            .ok_or((NfsStat3::NoEnt, err_from, err_to))?;

        if moved_inode.ftype == FType3::Dir && self.is_same_or_descendant(moved_ino, to_dir_ino) {
            return Err((NfsStat3::Inval, err_from, err_to));
        }

        let mut to_entries = if from_dir_ino == to_dir_ino {
            from_entries.clone()
        } else {
            tx.dirents(to_dir_ino)
                .map_err(|err| (change_failed(&err), err_from, err_to))?
        };
        // Two names of one file, or the same name twice: both stay (RFC 1813, section 3.3.14).
        if to_entries.get(to_name) == Some(&moved_ino) {
            return Ok((err_from, err_to));
        }
        if moved_inode.artifact_published {
            if from_dir_ino != to_dir_ino || !is_removed(to_name) {
                return Err((NfsStat3::RoFs, err_from, err_to));
            }
            return self
                .keep_for_reader(tx, from_dir, from_entries, moved_inode, to_name)
                .map(|dir_wcc| (dir_wcc, dir_wcc))
                .map_err(|stat| (stat, err_from, err_to));
        }
        if moved_inode.ftype != FType3::Dir {
            check_not_workspace_root(&to_rel).map_err(|stat| (stat, err_from, err_to))?;
        }

        // Handle overwriting an existing destination entry.
        let mut overwritten = None;
        if let Some(&existing_ino) = to_entries.get(to_name) {
            assert_ne!(existing_ino, moved_ino);
            if let Some(mut existing) = tx
                .inode(existing_ino)
                .map_err(|err| (change_failed(&err), err_from, err_to))?
            {
                if existing.ftype == FType3::Dir {
                    if moved_inode.ftype != FType3::Dir {
                        return Err((NfsStat3::IsDir, err_from, err_to));
                    }
                    let sub = tx
                        .dirents(existing_ino)
                        .map_err(|err| (change_failed(&err), err_from, err_to))?;
                    if !sub.is_empty() {
                        return Err((NfsStat3::NotEmpty, err_from, err_to));
                    }
                    existing.nlink = 0;
                } else {
                    if moved_inode.ftype == FType3::Dir {
                        return Err((NfsStat3::NotDir, err_from, err_to));
                    }
                    existing.nlink = existing.nlink.saturating_sub(1);
                }
                let stored = if existing.nlink == 0 {
                    tx.delete_inode(existing_ino)
                } else {
                    tx.put_inode(&existing)
                };
                stored.map_err(|err| (change_failed(&err), err_from, err_to))?;
                overwritten = Some((existing_ino, existing.nlink == 0));
            }
        }

        let now = self.store.next_monotonic_ns();
        if from_dir_ino == to_dir_ino {
            from_entries.remove(from_name);
            from_entries.insert(to_name.to_owned(), moved_ino);
            tx.put_dirents(from_dir_ino, &from_entries)
                .map_err(|err| (change_failed(&err), err_from, err_to))?;
            from_dir.mtime_ns = now;
            from_dir.ctime_ns = now;
            tx.put_inode(&from_dir)
                .map_err(|err| (change_failed(&err), err_from, err_to))?;
            to_dir = from_dir.clone();
        } else {
            from_entries.remove(from_name);
            to_entries.insert(to_name.to_owned(), moved_ino);
            tx.put_dirents(from_dir_ino, &from_entries)
                .map_err(|err| (change_failed(&err), err_from, err_to))?;
            tx.put_dirents(to_dir_ino, &to_entries)
                .map_err(|err| (change_failed(&err), err_from, err_to))?;
            if moved_inode.ftype == FType3::Dir {
                from_dir.nlink = from_dir.nlink.saturating_sub(1).max(2);
                to_dir.nlink = to_dir.nlink.saturating_add(1);
            }
            from_dir.mtime_ns = now;
            from_dir.ctime_ns = now;
            to_dir.mtime_ns = now;
            to_dir.ctime_ns = now;
            tx.put_inode(&from_dir)
                .map_err(|err| (change_failed(&err), err_from, err_to))?;
            tx.put_inode(&to_dir)
                .map_err(|err| (change_failed(&err), err_from, err_to))?;
        }

        moved_inode.ctime_ns = now;
        tx.put_inode(&moved_inode)
            .and_then(|()| self.publish_moved(&mut tx, &moved_inode, &from_rel, &to_rel))
            .and_then(|()| self.note_moved_content(&mut tx, &moved_inode, &from_rel, &to_rel))
            .and_then(|()| self.commit_edit(tx, &[&from_rel, &to_rel]))
            .map_err(|err| (change_failed(&err), err_from, err_to))?;
        if let Some((ino, is_gone)) = overwritten {
            self.unlink_parent_ref(ino, to_dir_ino, to_name, is_gone);
        }
        let (from, to) = ((from_dir_ino, from_name), (to_dir_ino, to_name));
        self.move_parent_ref(moved_ino, from, to);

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
        match self.link_once(file_ino, dir_ino, name) {
            Err((NfsStat3::NoSpc, _, _)) if self.reclaim_at_once(1, None) => {
                self.link_once(file_ino, dir_ino, name)
            }
            done => done,
        }
    }

    #[allow(clippy::result_large_err)]
    fn link_once(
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
        if Self::is_claims_object(file_ino) {
            return Err((NfsStat3::Perm, self.getattr(file_ino).ok(), empty_wcc));
        }
        self.refuse_in_claims(dir_ino, name)
            .map_err(|stat| (stat, None, empty_wcc))?;
        let _guard = self
            .meta_lock
            .lock()
            .map_err(|_| (NfsStat3::Io, None, empty_wcc))?;
        let mut tx = self
            .store
            .begin(Room::Free)
            .map_err(|err| (change_failed(&err), None, empty_wcc))?;
        let mut target = tx
            .inode(file_ino)
            .map_err(|err| (change_failed(&err), None, empty_wcc))?
            .ok_or((NfsStat3::Stale, None, empty_wcc))?;
        let mut dir = tx
            .inode(dir_ino)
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
        if let Err(stat) = self.check_write_allowed(&src_rel, WriteKind::Exclusive) {
            return Err((stat, Some(target.to_fattr3()), err_wcc));
        }
        if let Err(stat) = self.check_write_allowed(&dest_rel, WriteKind::Exclusive) {
            return Err((stat, Some(target.to_fattr3()), err_wcc));
        }
        let mut entries = tx
            .dirents(dir_ino)
            .map_err(|err| (change_failed(&err), Some(target.to_fattr3()), err_wcc))?;
        if entries.contains_key(name) {
            return Err((NfsStat3::Exist, Some(target.to_fattr3()), err_wcc));
        }
        check_not_workspace_root(&dest_rel)
            .map_err(|stat| (stat, Some(target.to_fattr3()), err_wcc))?;
        let now = self.store.next_monotonic_ns();
        target.nlink = target.nlink.saturating_add(1);
        target.ctime_ns = now;
        entries.insert(name.to_owned(), file_ino);
        dir.mtime_ns = now;
        dir.ctime_ns = now;
        tx.put_inode(&target)
            .map_err(|err| (change_failed(&err), Some(target.to_fattr3()), err_wcc))?;
        tx.put_dirents(dir_ino, &entries)
            .map_err(|err| (change_failed(&err), Some(target.to_fattr3()), err_wcc))?;
        tx.put_inode(&dir)
            .and_then(|()| self.commit_edit(tx, &[&dest_rel]))
            .map_err(|err| (change_failed(&err), Some(target.to_fattr3()), err_wcc))?;
        self.add_link(file_ino, dir_ino, name);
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
        if let Some(listed) = self.claims_readdir(dir_ino, cookie) {
            return listed;
        }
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

        let mut entries = self
            .store
            .get_dirents(dir_ino)
            .map_err(|_| (NfsStat3::Io, Some(dir_attr)))?;
        if let Some(claims) = self.claims_dir_entry(dir_ino) {
            entries.remove(&claims.name);
            all.push(claims);
        }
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
