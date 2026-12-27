//! `k_local`-encrypted `redb` metadata store, `64 KiB` AEAD-sealed local upper extents,
//! and encrypted `NVMe` chunk LRU cache.

mod attribute_files;
mod copy;
mod decoded;
pub(crate) mod disk;
mod edits;
mod listings;
mod on_disk;
mod pins;
mod stable;
mod tx;
mod view;

pub use copy::{Advance, StoreFiles};
pub use edits::{EditLedger, EditMark, EditState};
pub(crate) use on_disk::TreeRecord;
pub use on_disk::{DiskTree, OnDisk};
pub use pins::ExtentPin;
pub use stable::{Change, SyncStats};
pub use tx::StoreTx;
pub(crate) use view::lacks_inode;
pub use view::{ExtentList, StoreView};

use crate::{
    cache::{CacheStats, ChunkCache, ChunkOrigin, CACHE_DIR},
    crash_point,
    limits::STORE_RESERVE_FILE_BYTES,
    proto::{FAttr3, FType3, NfsTime3, SAttr3, VERF3_LEN},
    reserve::Reserve,
    volume::{measure_volume_of, VolumeSpace},
};
use decoded::DecodedInodes;
use disk::Disk;
use pins::Pins;
use redb::{
    Database, Durability, ReadTransaction, ReadableTable, TableDefinition, WriteTransaction,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use space_core::{
    crypto::{open_local_blob, seal_local_blob},
    limits::{AEAD_KEY_BYTES, MODE_MASK},
    model::{Blake3Digest, ChunkRef, InodePayload},
    Result, SpaceError,
};
use stable::Stable;
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsString,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, PoisonError, RwLock, RwLockReadGuard, TryLockError,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::{Zeroize, Zeroizing};

const INODES_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("inodes");
const DIRENTS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("dirents");
const META_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
/// Records waiting to be stored in the bucket, by object key.
const JOURNAL_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("journal");

/// Version of each materialised upper extent, by inode and extent index. It is part of the name
/// of the extent's file. The rows are not encrypted, like the keys of the other tables.
const EXTENTS_TABLE: TableDefinition<(u64, u64), u64> = TableDefinition::new("extents");

/// File of the database. It exists only once the database has a root inode.
const DATABASE_FILE: &str = "meta.redb";
/// Read at once when two databases are compared, in bytes (1 MiB).
const COMPARE_BYTES: usize = 1_048_576;
/// Directory with a file for each extent.
const EXTENTS_DIR: &str = "upper";
/// Database that is still being created.
const DATABASE_FILE_NEW: &str = "meta.redb.new";
/// File whose space is given up when the volume is full.
const RESERVE_FILE: &str = "reserve";
/// Metadata value with the next free inode number.
const META_NEXT_INO: &str = "next_ino";
/// Metadata value with the [`EditLedger`].
const META_EDITS: &str = "edits";

/// Root inode number of a mounted Space.
pub const ROOT_INO: u64 = 1;
/// Reserved synthetic inode number for virtual read-only `repo/.git/kleya-space/allowed_signers`.
pub const VIRTUAL_ALLOWED_SIGNERS_INO: u64 = 2;
/// Reserved inode number of the directory `shared/claims`, which is not in the store.
pub const VIRTUAL_CLAIMS_DIR_INO: u64 = 3;
/// First dynamically allocated inode number.
pub const FIRST_DYNAMIC_INO: u64 = 16;

/// Whether snapshots of a workspace of this host have to hold a file that is stored elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Contributed {
    /// Nothing that this host contributes itself is known to need it.
    Unneeded,
    /// Something needs it. The other host can drop it at any time, so this one stores it as well.
    Needed,
    /// The slices that all hosts share hold it.
    Shared,
}

/// Persisted inode metadata (always AEAD-sealed under `k_local` inside `redb`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredInode {
    /// Unique inode number (`fileid`).
    pub ino: u64,
    /// `NFSv3` file type (`Reg`, `Dir`, `Lnk`).
    pub ftype: FType3,
    /// POSIX permission bits (`0o1777`).
    pub mode: u32,
    /// Hard link count.
    pub nlink: u32,
    /// Owner UID.
    pub uid: u32,
    /// Owner GID.
    pub gid: u32,
    /// Logical file size in bytes.
    pub size: u64,
    /// Access timestamp in nanoseconds since Unix epoch.
    pub atime_ns: u64,
    /// Modification timestamp in nanoseconds since Unix epoch.
    pub mtime_ns: u64,
    /// Strictly monotonic change timestamp in nanoseconds since Unix epoch.
    pub ctime_ns: u64,
    /// Persisted 8-byte `CREATE3 EXCLUSIVE` verifier for idempotent retry semantics.
    pub createverf: Option<[u8; VERF3_LEN]>,
    /// Symlink target string when `ftype == FType3::Lnk`.
    pub symlink_target: Option<String>,
    /// How a snapshot stores the content, if that is known. Every change of the content removes
    /// it, and the next flush that has stored the content sets it.
    pub remote_payload: Option<InodePayload>,
    /// Optional cached `ChunkRef` list for `InodePayload::Chunked` files. Copies of the inode
    /// share it, because it can be long.
    #[serde(
        serialize_with = "serialize_manifest",
        deserialize_with = "deserialize_manifest"
    )]
    pub remote_manifest: Option<Arc<Vec<ChunkRef>>>,
    /// Whether the content is in local extents. A file that has `remote_payload` as well is
    /// flushed, and its extents can be given up as soon as its chunks can be read elsewhere.
    pub has_extents: bool,
    /// When a client last changed the content here, in nanoseconds since Unix epoch. `0` if none
    /// has.
    pub content_ns: u64,
    /// `true` once a file under `artifacts/` has been published (becomes read-only).
    pub artifact_published: bool,
    /// Set for a file that is stored elsewhere, and says whether this host has to store it as
    /// well.
    pub contributed: Option<Contributed>,
    /// The file on the disk that has this content, if the Space is, or was, a local copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_disk: Option<OnDisk>,
}

/// Its type is what `serde` passes.
#[allow(clippy::ref_option)]
fn serialize_manifest<S: Serializer>(
    manifest: &Option<Arc<Vec<ChunkRef>>>,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error> {
    manifest.as_deref().serialize(serializer)
}

fn deserialize_manifest<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Arc<Vec<ChunkRef>>>, D::Error> {
    Ok(Option::<Vec<ChunkRef>>::deserialize(deserializer)?.map(Arc::new))
}

impl StoredInode {
    /// Whether the content is that of the remote payload and not of local extents.
    #[must_use]
    pub const fn is_remote(&self) -> bool {
        self.remote_payload.is_some() && !self.has_extents
    }

    /// Whether the content is in local extents and in a stored snapshot.
    #[must_use]
    pub const fn is_flushed(&self) -> bool {
        self.remote_payload.is_some() && self.has_extents
    }

    /// Note that a client changes the content at `now_ns`, which is then in local extents only.
    pub fn change_content(&mut self, now_ns: u64) {
        assert!(now_ns > self.content_ns);
        self.has_extents = true;
        self.content_ns = now_ns;
        self.remote_payload = None;
        self.remote_manifest = None;
        // The shared slices hold what it was before.
        self.contributed = self.contributed.filter(|it| *it != Contributed::Shared);
    }

    /// Set the mode and times that `sattr` names, at `now_ns`.
    pub(crate) fn set_mode_and_times(&mut self, sattr: &SAttr3, now_ns: u64) {
        if let Some(mode) = sattr.mode {
            self.mode = mode & MODE_MASK;
        }
        if let Some(at) = sattr.atime {
            self.atime_ns = at.map_or(now_ns, NfsTime3::to_nanos);
        }
        if let Some(at) = sattr.mtime {
            self.mtime_ns = at.map_or(now_ns, NfsTime3::to_nanos);
        }
        self.ctime_ns = now_ns;
    }

    /// An empty file, directory or symlink made at `now_ns`, with the smallest link count.
    #[must_use]
    pub fn new(ino: u64, ftype: FType3, mode: u32, owner: (u32, u32), now_ns: u64) -> Self {
        let is_dir = ftype == FType3::Dir;
        Self {
            ino,
            ftype,
            mode: mode & MODE_MASK,
            nlink: if is_dir { 2 } else { 1 },
            uid: owner.0,
            gid: owner.1,
            size: if is_dir { 4096 } else { 0 },
            atime_ns: now_ns,
            mtime_ns: now_ns,
            ctime_ns: now_ns,
            createverf: None,
            symlink_target: None,
            remote_payload: None,
            remote_manifest: None,
            has_extents: false,
            content_ns: 0,
            artifact_published: false,
            contributed: None,
            on_disk: None,
        }
    }

    /// Decrypt an inode.
    fn open(key: &LocalKey, ino: u64, sealed: &[u8]) -> Result<Self> {
        let aad = format!("redb:inode:{ino}");
        let cbor = open_local_blob(&key.bytes, aad.as_bytes(), sealed)?;
        ciborium::from_reader(cbor.as_slice()).map_err(|e| SpaceError::Serialization {
            reason: format!("failed to decode StoredInode: {e}"),
        })
    }

    /// Convert persisted metadata into wire [`FAttr3`].
    #[must_use]
    pub fn to_fattr3(&self) -> FAttr3 {
        let used = if self.ftype == FType3::Dir {
            4096
        } else {
            self.size.div_ceil(4096).saturating_mul(4096)
        };
        FAttr3 {
            ftype: self.ftype,
            mode: self.mode & MODE_MASK,
            nlink: self.nlink,
            uid: self.uid,
            gid: self.gid,
            size: self.size,
            used,
            fileid: self.ino,
            atime: NfsTime3::from_nanos(self.atime_ns),
            mtime: NfsTime3::from_nanos(self.mtime_ns),
            ctime: NfsTime3::from_nanos(self.ctime_ns),
        }
    }
}

/// Free space that a change of the database may take when the volume is nearly full.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Room {
    /// What is free beside the space that is kept for [`Room::Reserve`].
    Free,
    /// Also the space that is kept for it. For a change that frees space or takes none, and for
    /// what has to be stored so that edits can be flushed.
    Reserve,
}

/// `k_local`, which is gone while the store is locked.
pub(crate) struct LocalKey {
    pub(crate) bytes: Zeroizing<[u8; AEAD_KEY_BYTES]>,
    present: bool,
}

impl LocalKey {
    pub(crate) const fn new(bytes: Zeroizing<[u8; AEAD_KEY_BYTES]>) -> Self {
        Self {
            bytes,
            present: true,
        }
    }

    pub(crate) fn erase(&mut self) {
        self.present = false;
        self.bytes.zeroize();
        assert_eq!(*self.bytes, [0; AEAD_KEY_BYTES]);
    }
}

/// Borrow the key for one operation. Fails while the store is locked.
pub(crate) fn borrow_key(key: &RwLock<LocalKey>) -> Result<RwLockReadGuard<'_, LocalKey>> {
    let key = key.read().unwrap_or_else(PoisonError::into_inner);
    if !key.present {
        return Err(SpaceError::Validation {
            reason: "the local store is locked until the Space is attached again".into(),
        });
    }
    Ok(key)
}

/// Borrow the key unless the store is locked or somebody waits to lock it.
pub(crate) fn try_borrow_key(key: &RwLock<LocalKey>) -> Option<RwLockReadGuard<'_, LocalKey>> {
    let key = match key.try_read() {
        Ok(key) => key,
        Err(TryLockError::Poisoned(key)) => key.into_inner(),
        Err(TryLockError::WouldBlock) => return None,
    };
    key.present.then_some(key)
}

/// Encrypted local persistence engine backed by `redb` + `64 KiB` AEAD extents + chunk LRU cache.
pub struct EncryptedLocalStore {
    /// Comes before the database, which has to end after it.
    stable: Stable,
    db: Arc<Database>,
    upper_dir: PathBuf,
    cache: ChunkCache,
    k_local: Arc<RwLock<LocalKey>>,
    /// Inodes with long chunk lists. Used only while the key is borrowed.
    decoded: DecodedInodes,
    owner_uid: u32,
    owner_gid: u32,
    next_ino: AtomicU64,
    last_ns: AtomicU64,
    /// Version of the next extent that is written.
    extent_seq: AtomicU64,
    /// Held shared while extents are looked up and read, and exclusively to delete replaced ones.
    extents_in_use: Arc<RwLock<()>>,
    /// Replaced extents that snapshots still have to read.
    pins: Pins,
}

/// Keeps the kind of an I/O error, by which a full disk is recognised.
pub(crate) fn map_redb<E: Into<redb::Error>>(err: E) -> SpaceError {
    let err = err.into();
    let kind = match &err {
        redb::Error::Io(err) => err.kind(),
        _ => std::io::ErrorKind::Other,
    };
    SpaceError::Io(std::io::Error::new(kind, format!("redb error: {err}")))
}

fn wall_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1_000_000_000, |d| {
            u64::try_from(d.as_nanos()).unwrap_or(u64::MAX / 2)
        })
}

pub(crate) fn atomic_write(path: &Path, bytes: &[u8], tmp_id: u64) -> Result<()> {
    let tmp = path.with_extension(format!("tmp.{tmp_id}"));
    if let Err(err) = fs::write(&tmp, bytes) {
        // A part of it may take the last free space.
        let _ = fs::remove_file(&tmp);
        return Err(SpaceError::Io(err));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(SpaceError::Io(err));
    }
    Ok(())
}

fn extent_aad(ino: u64, index: u64, version: u64) -> String {
    format!("upper:extent:{ino}:{index}:{version}")
}

fn open_dirents(key: &LocalKey, dir_ino: u64, sealed: &[u8]) -> Result<BTreeMap<String, u64>> {
    let aad = format!("redb:dir:{dir_ino}");
    let cbor = open_local_blob(&key.bytes, aad.as_bytes(), sealed)?;
    ciborium::from_reader(cbor.as_slice()).map_err(|e| SpaceError::Serialization {
        reason: format!("failed to decode directory entries: {e}"),
    })
}

fn open_edits(stored: Option<Vec<u8>>) -> Result<EditLedger> {
    let Some(cbor) = stored else {
        return Ok(EditLedger::default());
    };
    ciborium::from_reader(cbor.as_slice()).map_err(|e| SpaceError::Serialization {
        reason: format!("failed to decode the edit marks: {e}"),
    })
}

fn root_missing() -> SpaceError {
    SpaceError::Validation {
        reason: "the local store has no root inode".into(),
    }
}

fn restrict(path: &Path, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

/// Owner that files created in `dir` have.
fn owner_of(dir: &Path) -> Result<(u32, u32)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata(dir)?;
        Ok((meta.uid(), meta.gid()))
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        Ok((0, 0))
    }
}

/// Create all tables, in one write transaction.
fn create_tables(db: &Database) -> Result<()> {
    let tx = db.begin_write().map_err(map_redb)?;
    let _ = tx.open_table(INODES_TABLE).map_err(map_redb)?;
    let _ = tx.open_table(DIRENTS_TABLE).map_err(map_redb)?;
    let _ = tx.open_table(META_TABLE).map_err(map_redb)?;
    let _ = tx.open_table(JOURNAL_TABLE).map_err(map_redb)?;
    let _ = tx.open_table(EXTENTS_TABLE).map_err(map_redb)?;
    tx.commit().map_err(map_redb)
}

/// Fail with `Unauthorized` if `k_local` does not open the stored root inode.
fn verify_root(db: &Database, k_local: &[u8; AEAD_KEY_BYTES]) -> Result<()> {
    let tx = db.begin_read().map_err(map_redb)?;
    let inodes = tx.open_table(INODES_TABLE).map_err(map_redb)?;
    let sealed = inodes.get(ROOT_INO).map_err(map_redb)?;
    let sealed = sealed.ok_or_else(root_missing)?;
    let aad = format!("redb:inode:{ROOT_INO}");
    match open_local_blob(k_local, aad.as_bytes(), sealed.value()) {
        Ok(_) => Ok(()),
        Err(_) => Err(SpaceError::Unauthorized {
            reason: "the keys of this grant do not open the Space's local store".into(),
        }),
    }
}

/// Create one directory. The one above it has to be there: if the volume of a store is gone,
/// nothing may be made at its mountpoint.
fn make_dir(dir: &Path) -> std::io::Result<()> {
    match fs::create_dir(dir) {
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        made => made,
    }
}

fn same_content(a: &Path, b: &Path) -> std::io::Result<bool> {
    use std::io::Read as _;
    let (mut a, mut b) = (fs::File::open(a)?, fs::File::open(b)?);
    let mut left = a.metadata()?.len();
    if left != b.metadata()?.len() {
        return Ok(false);
    }
    let (mut of_a, mut of_b) = (vec![0; COMPARE_BYTES], vec![0; COMPARE_BYTES]);
    while left > 0 {
        let part = usize::try_from(left).map_or(COMPARE_BYTES, |left| left.min(COMPARE_BYTES));
        a.read_exact(&mut of_a[..part])?;
        b.read_exact(&mut of_b[..part])?;
        if of_a[..part] != of_b[..part] {
            return Ok(false);
        }
        left -= part as u64;
    }
    Ok(true)
}

impl EncryptedLocalStore {
    /// Everything that a store has directly in its directory.
    pub const NAMES: [&'static str; 5] = [
        DATABASE_FILE,
        DATABASE_FILE_NEW,
        EXTENTS_DIR,
        CACHE_DIR,
        RESERVE_FILE,
    ];

    /// Whether `state_dir` has a store whose creation was completed.
    pub fn exists(state_dir: &Path) -> Result<bool> {
        Ok(state_dir.join(DATABASE_FILE).try_exists()?)
    }

    /// Open the encrypted local store at `state_dir` under memory-only `k_local`, or create one
    /// if there is none.
    pub fn open(
        state_dir: &Path,
        k_local: [u8; AEAD_KEY_BYTES],
        cache_max_bytes: u64,
    ) -> Result<Self> {
        if cache_max_bytes == 0 {
            return Err(SpaceError::Validation {
                reason: "EncryptedLocalStore cache_max_bytes must be > 0".into(),
            });
        }
        let k_local = Zeroizing::new(k_local);
        // Opening the databases writes to them, for which a full volume needs this space.
        let reserve = Reserve::released(state_dir.join(RESERVE_FILE), STORE_RESERVE_FILE_BYTES);
        if Self::exists(state_dir)? {
            Self::open_existing(state_dir, k_local, cache_max_bytes, reserve)
        } else {
            Self::create(state_dir, k_local, cache_max_bytes, reserve)
        }
    }

    /// Whether the stores in two directories have the same database, byte for byte. One without a
    /// database is like no other.
    pub fn has_same_database(a: &Path, b: &Path) -> Result<bool> {
        let (a, b) = (a.join(DATABASE_FILE), b.join(DATABASE_FILE));
        if !a.is_file() || !b.is_file() {
            return Ok(false);
        }
        Ok(same_content(&a, &b)?)
    }

    /// The database gets its name only with its root inode, so that a crash before that leaves
    /// no store.
    fn create(
        state_dir: &Path,
        k_local: Zeroizing<[u8; AEAD_KEY_BYTES]>,
        cache_max_bytes: u64,
        reserve: Reserve,
    ) -> Result<Self> {
        make_dir(state_dir)?;
        restrict(state_dir, 0o700)?;
        let unfinished = state_dir.join(DATABASE_FILE_NEW);
        match fs::remove_file(&unfinished) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let (disk, db) = Disk::open(&unfinished, state_dir.join(EXTENTS_DIR), true)?;
        crash_point();
        create_tables(&db)?;
        crash_point();
        let store = Self::with_database(state_dir, (disk, db), k_local, cache_max_bytes, reserve)?;
        let owner = (store.owner_uid, store.owner_gid);
        let now = store.next_monotonic_ns();
        let mut tx = store.begin(Room::Free)?;
        tx.put_inode(&StoredInode::new(ROOT_INO, FType3::Dir, 0o755, owner, now))?;
        tx.put_dirents(ROOT_INO, &BTreeMap::new())?;
        tx.commit()?;
        fs::rename(&unfinished, state_dir.join(DATABASE_FILE))?;
        crash_point();
        fs::File::open(state_dir)?.sync_all()?;
        Ok(store)
    }

    /// Open a store that an earlier run has left. Fails with `Unauthorized` and changes nothing
    /// if `k_local` does not open its root inode.
    fn open_existing(
        state_dir: &Path,
        k_local: Zeroizing<[u8; AEAD_KEY_BYTES]>,
        cache_max_bytes: u64,
        reserve: Reserve,
    ) -> Result<Self> {
        let path = state_dir.join(DATABASE_FILE);
        let (disk, db) = Disk::open(&path, state_dir.join(EXTENTS_DIR), false)?;
        verify_root(&db, &k_local)?;
        let store = Self::with_database(state_dir, (disk, db), k_local, cache_max_bytes, reserve)?;
        if let Some(raw) = store.get_meta(META_NEXT_INO)? {
            let saved = <[u8; 8]>::try_from(raw).map_or(0, u64::from_be_bytes);
            let next = saved.max(FIRST_DYNAMIC_INO);
            store.next_ino.store(next, Ordering::SeqCst);
        }
        store.recover()?;
        Ok(store)
    }

    fn with_database(
        state_dir: &Path,
        (disk, db): (Disk, Database),
        k_local: Zeroizing<[u8; AEAD_KEY_BYTES]>,
        cache_max_bytes: u64,
        reserve: Reserve,
    ) -> Result<Self> {
        let upper_dir = state_dir.join(EXTENTS_DIR);
        let cache_dir = state_dir.join(CACHE_DIR);
        for dir in [&upper_dir, &cache_dir] {
            make_dir(dir)?;
            restrict(dir, 0o700)?;
        }
        let (owner_uid, group_id) = owner_of(state_dir)?;
        let k_local = Arc::new(RwLock::new(LocalKey::new(k_local)));
        let measure = measure_volume_of(state_dir)?;
        let cache_key = Arc::clone(&k_local);
        let cache = ChunkCache::open(cache_dir, cache_key, cache_max_bytes, measure, reserve)?;
        let (db, extents_in_use) = (Arc::new(db), Arc::new(RwLock::new(())));
        let stable = Stable::start(
            Arc::clone(&db),
            disk,
            Arc::clone(&extents_in_use),
            cache.makes_room_for_sync(),
        )?;
        Ok(Self {
            stable,
            db,
            upper_dir,
            cache,
            k_local,
            decoded: DecodedInodes::default(),
            owner_uid,
            owner_gid: group_id,
            next_ino: AtomicU64::new(FIRST_DYNAMIC_INO),
            last_ns: AtomicU64::new(wall_nanos()),
            extent_seq: AtomicU64::new(1),
            extents_in_use,
            pins: Pins::default(),
        })
    }

    /// Continue the change times and extent versions of an earlier run, and remove the extents
    /// that no inode uses, whatever left them behind.
    fn recover(&self) -> Result<()> {
        let key = self.key()?;
        let mut with_extents = BTreeSet::new();
        let mut newest_ns = 0;
        {
            let tx = self.db.begin_read().map_err(map_redb)?;
            let inodes = tx.open_table(INODES_TABLE).map_err(map_redb)?;
            for row in inodes.iter().map_err(map_redb)? {
                let (ino, sealed) = row.map_err(map_redb)?;
                let inode = StoredInode::open(&key, ino.value(), sealed.value())?;
                newest_ns = newest_ns.max(inode.ctime_ns).max(inode.content_ns);
                if inode.has_extents {
                    with_extents.insert(inode.ino);
                }
            }
        }
        // A snapshot can be newer than every file. Edits must not seem to be older than it.
        newest_ns = newest_ns.max(self.edits()?.newest_ns());
        self.last_ns.fetch_max(newest_ns, Ordering::SeqCst);

        let mut named = BTreeSet::new();
        let mut newest_version = 0;
        let tx = self.begin_write(Room::Reserve)?;
        {
            let mut extents = tx.open_table(EXTENTS_TABLE).map_err(map_redb)?;
            let used = extents.retain(|(ino, _), _| with_extents.contains(&ino));
            used.map_err(map_redb)?;
            for row in extents.iter().map_err(map_redb)? {
                let (place, version) = row.map_err(map_redb)?;
                let ((ino, index), version) = (place.value(), version.value());
                newest_version = newest_version.max(version);
                let path = self.extent_path(&key, ino, index, version);
                named.extend(path.file_name().map(OsString::from));
            }
        }
        self.commit_records(tx)?;
        crash_point();
        self.extent_seq
            .store(newest_version.saturating_add(1), Ordering::SeqCst);
        for file in fs::read_dir(&self.upper_dir)? {
            let file = file?;
            if !named.contains(&file.file_name()) {
                fs::remove_file(file.path())?;
                crash_point();
            }
        }
        Ok(())
    }

    /// Inodes of the files whose content is remote and has a chunk in `chunks`.
    pub(crate) fn remote_inodes_with(&self, chunks: &BTreeSet<Blake3Digest>) -> Result<Vec<u64>> {
        let key = self.key()?;
        let tx = self.db.begin_read().map_err(map_redb)?;
        let inodes = tx.open_table(INODES_TABLE).map_err(map_redb)?;
        let mut found = Vec::new();
        for row in inodes.iter().map_err(map_redb)? {
            let (ino, sealed) = row.map_err(map_redb)?;
            let inode = StoredInode::open(&key, ino.value(), sealed.value())?;
            if inode
                .remote_chunks()
                .iter()
                .any(|chunk| chunks.contains(chunk))
            {
                found.push(inode.ino);
            }
        }
        Ok(found)
    }

    /// End the cache of a locked store: delete every cached chunk, and the space that is kept for
    /// a full volume. Nothing is cached until the store is opened again.
    pub fn close_cache(&self) -> Result<()> {
        assert!(self.is_locked());
        self.cache.close()
    }

    /// Borrow the key for one operation. [`EncryptedLocalStore::lock`] waits until it is returned.
    fn key(&self) -> Result<RwLockReadGuard<'_, LocalKey>> {
        borrow_key(&self.k_local)
    }

    /// Space that is missing before a file can grow by `bytes`.
    pub(crate) fn missing_space(&self, bytes: u64) -> u64 {
        self.cache.missing_space(bytes)
    }

    /// Start a change of the database, if the volume has room for it. It becomes durable with
    /// the next round of [`Stable`], and must not become so by itself: earlier changes, whose
    /// extents may not be synced, would become durable with it.
    fn begin_write(&self, room: Room) -> Result<WriteTransaction> {
        self.stable.check()?;
        let has_room = self.cache.make_room_for_records(room);
        if has_room.is_err() && self.stable.has_replaced() {
            // The extents that have been replaced can make room.
            self.stable.sync_for_change()?;
            self.cache.make_room_for_records(room)?;
        } else {
            has_room?;
        }
        let begin = || self.db.begin_write().map_err(map_redb);
        let mut tx = self.stable.begin_change(begin)?;
        tx.set_durability(Durability::None);
        Ok(tx)
    }

    /// Take a lock that comes before the write lock of the database, whose holder may wait for
    /// the disk.
    pub(crate) fn wait_for_change<T>(&self, lock: impl FnOnce() -> T) -> T {
        self.stable.begin_change(lock)
    }

    /// Wait until no change would have to wait for the disk. Whoever begins one soon afterwards
    /// does not hold up its thread then.
    pub(crate) async fn until_free(&self) {
        self.stable.until_free().await;
    }

    /// Fail if a sync has failed since the store was opened, with the reason. It takes no changes
    /// then.
    pub fn check(&self) -> Result<()> {
        self.stable.check()
    }

    /// Commit a change that names no new extents, and make it durable.
    fn commit_records(&self, tx: WriteTransaction) -> Result<()> {
        let change = self.stable.note(Vec::new());
        tx.commit().map_err(map_redb)?;
        self.stable.sync_to(change)
    }

    /// Return once every change so far survives a power failure.
    ///
    /// Fails if the disk has failed. The store then takes no more changes until it is opened
    /// again, because what the disk has of the last ones is unknown.
    pub async fn synced(&self) -> Result<()> {
        self.stable.synced().await
    }

    /// Wait like [`EncryptedLocalStore::synced`] if much more has been written than the disk has
    /// taken. A change that needs no sync by itself does this, so that a sync never takes long.
    pub async fn keep_pace(&self) -> Result<()> {
        self.stable.keep_pace().await
    }

    /// The same as [`EncryptedLocalStore::keep_pace`], for a caller that may block.
    pub(crate) fn catch_up(&self) -> Result<()> {
        if self.stable.is_behind() {
            self.stable.sync()?;
        }
        Ok(())
    }

    /// The same as [`EncryptedLocalStore::synced`], for a caller that may block.
    pub fn sync(&self) -> Result<()> {
        self.stable.sync()
    }

    /// Free the space of replaced extents that wait for the next sync, because the volume is
    /// full. Returns whether there were any.
    pub(crate) fn free_replaced(&self) -> bool {
        if !self.stable.has_replaced() {
            return false;
        }
        let synced = self.stable.sync();
        if let Err(error) = &synced {
            tracing::warn!(%error, "replaced extents keep their space");
        }
        synced.is_ok()
    }

    /// Leave out the syncs that the store makes by itself after some time.
    #[cfg(test)]
    pub(crate) fn sync_only_when_asked(&self) {
        self.stable.wait_for_ever();
    }

    /// How often the store was changed and synced since it was opened.
    #[must_use]
    pub fn sync_stats(&self) -> SyncStats {
        self.stable.stats()
    }

    /// Zeroize `k_local`. Every operation fails until [`EncryptedLocalStore::unlock`].
    pub fn lock(&self) {
        let mut key = self.k_local.write().unwrap_or_else(PoisonError::into_inner);
        key.erase();
        self.decoded.clear();
    }

    /// Whether `k_local` has been zeroized.
    #[must_use]
    pub fn is_locked(&self) -> bool {
        let key = self.k_local.read().unwrap_or_else(PoisonError::into_inner);
        !key.present
    }

    /// Accept `k_local` again if it opens the stored root inode. Fails with `Unauthorized` and
    /// changes nothing if it does not.
    pub fn unlock(&self, k_local: Zeroizing<[u8; AEAD_KEY_BYTES]>) -> Result<()> {
        verify_root(&self.db, &k_local)?;
        let mut key = self.k_local.write().unwrap_or_else(PoisonError::into_inner);
        *key = LocalKey::new(k_local);
        Ok(())
    }

    /// Every stored inode number.
    #[cfg(test)]
    pub(crate) fn inode_numbers(&self) -> Result<BTreeSet<u64>> {
        let tx = self.db.begin_read().map_err(map_redb)?;
        let inodes = tx.open_table(INODES_TABLE).map_err(map_redb)?;
        let rows = inodes.iter().map_err(map_redb)?;
        rows.map(|row| row.map(|(ino, _)| ino.value()).map_err(map_redb))
            .collect()
    }

    /// Return the effective owner UID of the daemon hosting this store.
    #[must_use]
    pub const fn owner_uid(&self) -> u32 {
        self.owner_uid
    }

    /// Return the effective owner GID of the daemon hosting this store.
    #[must_use]
    pub const fn owner_gid(&self) -> u32 {
        self.owner_gid
    }

    /// Return the strictly monotonic timestamp in nanoseconds for `ctime_ns` and `wcc_data`.
    #[must_use]
    pub fn next_monotonic_ns(&self) -> u64 {
        let now = wall_nanos();
        let mut prev = self.last_ns.load(Ordering::SeqCst);
        loop {
            let next = now.max(prev.saturating_add(1));
            match self
                .last_ns
                .compare_exchange(prev, next, Ordering::SeqCst, Ordering::SeqCst)
            {
                Ok(_) => return next,
                Err(actual) => prev = actual,
            }
        }
    }

    /// Store an AEAD-sealed metadata value in `redb`.
    pub fn put_meta(&self, key: &str, value: &[u8]) -> Result<()> {
        let mut tx = self.begin(Room::Free)?;
        tx.put_meta(key, value)?;
        tx.commit()
    }

    /// Read and decrypt a metadata value from `redb`.
    pub fn get_meta(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let local = self.key()?;
        let tx = self.db.begin_read().map_err(map_redb)?;
        let tbl = tx.open_table(META_TABLE).map_err(map_redb)?;
        let Some(guard) = tbl.get(key).map_err(map_redb)? else {
            return Ok(None);
        };
        let aad = format!("redb:meta:{key}");
        let plain = open_local_blob(&local.bytes, aad.as_bytes(), guard.value())?;
        Ok(Some(plain))
    }

    /// Durably store an AEAD-sealed record that waits to be uploaded to `key`.
    pub fn put_journal(&self, key: &str, value: &[u8]) -> Result<()> {
        let local = self.key()?;
        assert_ne!(key, "");
        let aad = format!("redb:journal:{key}");
        let sealed = seal_local_blob(&local.bytes, aad.as_bytes(), value)?;
        let tx = self.begin_write(Room::Reserve)?;
        {
            let mut tbl = tx.open_table(JOURNAL_TABLE).map_err(map_redb)?;
            tbl.insert(key, sealed.as_slice()).map_err(map_redb)?;
        }
        self.commit_records(tx)
    }

    /// List the object keys of all journaled records.
    pub fn journal_keys(&self) -> Result<Vec<String>> {
        let tx = self.db.begin_read().map_err(map_redb)?;
        let tbl = tx.open_table(JOURNAL_TABLE).map_err(map_redb)?;
        let mut keys = Vec::new();
        for item in tbl.iter().map_err(map_redb)? {
            let (key, _) = item.map_err(map_redb)?;
            keys.push(key.value().to_owned());
        }
        Ok(keys)
    }

    /// Read and decrypt the record journaled for `key`.
    pub fn get_journal(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let local = self.key()?;
        let tx = self.db.begin_read().map_err(map_redb)?;
        let tbl = tx.open_table(JOURNAL_TABLE).map_err(map_redb)?;
        let Some(guard) = tbl.get(key).map_err(map_redb)? else {
            return Ok(None);
        };
        let aad = format!("redb:journal:{key}");
        open_local_blob(&local.bytes, aad.as_bytes(), guard.value()).map(Some)
    }

    /// Remove the record journaled for `key`, if any.
    pub fn remove_journal(&self, key: &str) -> Result<()> {
        let tx = self.begin_write(Room::Reserve)?;
        {
            let mut tbl = tx.open_table(JOURNAL_TABLE).map_err(map_redb)?;
            let _ = tbl.remove(key).map_err(map_redb)?;
        }
        self.commit_records(tx)
    }

    /// Fetch and decrypt a [`StoredInode`] from `redb`.
    pub fn get_inode(&self, ino: u64) -> Result<Option<StoredInode>> {
        let key = self.key()?;
        let tx = self.db.begin_read().map_err(map_redb)?;
        self.inode_in(&key, &tx, ino)
    }

    fn inode_in(
        &self,
        key: &LocalKey,
        tx: &ReadTransaction,
        ino: u64,
    ) -> Result<Option<StoredInode>> {
        let tbl = tx.open_table(INODES_TABLE).map_err(map_redb)?;
        let Some(guard) = tbl.get(ino).map_err(map_redb)? else {
            return Ok(None);
        };
        let sealed = guard.value();
        if let Some(inode) = self.decoded.get(ino, sealed) {
            return Ok(Some(inode));
        }
        let inode = StoredInode::open(key, ino, sealed)?;
        self.decoded.put(sealed, &inode);
        Ok(Some(inode))
    }

    /// Read and decrypt the directory entry map (`name -> child_ino`) for `parent_ino`.
    pub fn get_dirents(&self, parent_ino: u64) -> Result<BTreeMap<String, u64>> {
        let key = self.key()?;
        let tx = self.db.begin_read().map_err(map_redb)?;
        let tbl = tx.open_table(DIRENTS_TABLE).map_err(map_redb)?;
        let Some(guard) = tbl.get(parent_ino).map_err(map_redb)? else {
            return Ok(BTreeMap::new());
        };
        open_dirents(&key, parent_ino, guard.value())
    }

    fn extent_path(&self, key: &LocalKey, ino: u64, index: u64, version: u64) -> PathBuf {
        let mut msg = [0u8; 28];
        msg[..4].copy_from_slice(b"ext:");
        msg[4..12].copy_from_slice(&ino.to_be_bytes());
        msg[12..20].copy_from_slice(&index.to_be_bytes());
        msg[20..].copy_from_slice(&version.to_be_bytes());
        let mac = blake3::keyed_hash(&key.bytes, &msg).to_hex();
        self.upper_dir.join(format!("{mac}.ext"))
    }

    /// Look up and decrypt a chunk in the local `NVMe` LRU cache, verifying its `BLAKE3` digest,
    /// and note its use. A damaged chunk is removed and counts as absent.
    pub fn get_cached_chunk(&self, digest: &Blake3Digest) -> Result<Option<Vec<u8>>> {
        self.cache.get(digest)
    }

    /// Whether a chunk is in the cache. This does not count as a use.
    #[must_use]
    pub fn has_cached_chunk(&self, digest: &Blake3Digest) -> bool {
        self.cache.contains(digest)
    }

    /// Whether the last chunk for the cache could not be stored, as when the volume is full. The
    /// next one that a read brings may show that this is over.
    pub(crate) fn is_cache_failing(&self) -> bool {
        self.cache.is_failing()
    }

    /// See [`ChunkCache::has_no_room_for_sync`].
    #[cfg(test)]
    pub(crate) fn has_no_room_for_sync(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.cache.has_no_room_for_sync()
    }

    #[cfg(test)]
    pub(crate) fn is_unread_prefetch(&self, digest: &Blake3Digest) -> bool {
        self.cache.is_unread(digest)
    }

    /// Verify, AEAD-seal under `k_local`, and store a chunk into the `NVMe` LRU cache.
    ///
    /// Succeeds as well if the chunk is right but cannot be stored, which is logged and counted.
    /// Fails if it does not match `digest`, or if the store is locked.
    pub fn put_cached_chunk(
        &self,
        digest: &Blake3Digest,
        plaintext: &[u8],
        origin: ChunkOrigin,
    ) -> Result<()> {
        self.cache.put(digest, plaintext, origin)
    }

    /// Size, limit and history of the chunk cache.
    #[must_use]
    pub fn cache_stats(&self) -> CacheStats {
        self.cache.stats()
    }

    /// Space of the volume that holds the store, as files in the Space can use it. Cached chunks
    /// count as free, because they are evicted for a file that needs the space.
    pub fn volume_space(&self) -> Result<VolumeSpace> {
        self.cache.space_for_files()
    }

    /// Return the directory containing AEAD-sealed `64 KiB` upper extents (useful for auditing).
    #[must_use]
    pub fn upper_dir(&self) -> &Path {
        &self.upper_dir
    }

    /// Return the directory containing AEAD-sealed `NVMe` chunk cache files.
    #[must_use]
    pub fn cache_dir(&self) -> &Path {
        self.cache.dir()
    }
}

#[cfg(test)]
mod tests;
