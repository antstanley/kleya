//! `k_local`-encrypted `redb` metadata store, `64 KiB` AEAD-sealed local upper extents,
//! and encrypted `NVMe` chunk LRU cache.

use crate::{
    cache::{CacheStats, ChunkCache, ChunkOrigin},
    limits::{CACHE_EVICT_RETRY_BYTES, STORE_RESERVE_FILE_BYTES},
    proto::{FAttr3, FType3, NfsTime3, VERF3_LEN},
    reserve::Reserve,
    volume::{is_out_of_space, measure_volume_of, VolumeSpace},
};
use redb::{Database, ReadableTable, TableDefinition, WriteTransaction};
use serde::{Deserialize, Serialize};
use space_core::{
    crypto::{canonical_cbor, open_local_blob, seal_local_blob},
    limits::{AEAD_KEY_BYTES, FILE_BYTES_MAX, LOCAL_EXTENT_BYTES, MODE_MASK},
    model::{Blake3Digest, ChunkRef, InodePayload},
    Result, SpaceError,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, TryLockError,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::{Zeroize, Zeroizing};

const INODES_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("inodes");
const DIRENTS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("dirents");
const META_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
/// Records waiting to be stored in the bucket, by object key.
const JOURNAL_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("journal");

/// Materialised upper extents, by inode and extent index. The keys are not encrypted, like those
/// of the other tables.
const EXTENTS_TABLE: TableDefinition<(u64, u64), ()> = TableDefinition::new("extents");

/// Root inode number of a mounted Space.
pub const ROOT_INO: u64 = 1;
/// Reserved synthetic inode number for virtual read-only `repo/.git/kleya-space/allowed_signers`.
pub const VIRTUAL_ALLOWED_SIGNERS_INO: u64 = 2;
/// First dynamically allocated inode number.
pub const FIRST_DYNAMIC_INO: u64 = 16;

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
    /// Optional remote Merkle payload backing sparse cold reads.
    pub remote_payload: Option<InodePayload>,
    /// Optional cached `ChunkRef` list for `InodePayload::Chunked` files.
    pub remote_manifest: Option<Vec<ChunkRef>>,
    /// `true` once any local write has materialized `64 KiB` upper extents.
    pub has_upper_extents: bool,
    /// `true` once a file under `artifacts/` has been published (becomes read-only).
    pub artifact_published: bool,
}

impl StoredInode {
    /// Whether the content is that of the remote payload and not of local extents.
    #[must_use]
    pub const fn is_remote(&self) -> bool {
        self.remote_payload.is_some() && !self.has_upper_extents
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

/// Objects that are stored and deleted in one step.
#[derive(Debug, Default)]
pub struct ObjectChanges {
    /// Inodes to store.
    pub inodes: Vec<StoredInode>,
    /// Directory entries to store, by the inode number of the directory.
    pub dirents: Vec<(u64, BTreeMap<String, u64>)>,
    /// Inodes to delete, with their directory entries if they are directories.
    pub removed: Vec<u64>,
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
    db: Database,
    upper_dir: PathBuf,
    cache: ChunkCache,
    k_local: Arc<RwLock<LocalKey>>,
    owner_uid: u32,
    owner_gid: u32,
    next_ino: AtomicU64,
    last_ns: AtomicU64,
    tmp_seq: AtomicU64,
    io_lock: Mutex<()>,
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

fn seal_inode(key: &LocalKey, inode: &StoredInode) -> Result<Vec<u8>> {
    let aad = format!("redb:inode:{}", inode.ino);
    seal_local_blob(&key.bytes, aad.as_bytes(), &canonical_cbor(inode)?)
}

fn seal_dirents(key: &LocalKey, dir_ino: u64, entries: &BTreeMap<String, u64>) -> Result<Vec<u8>> {
    let aad = format!("redb:dir:{dir_ino}");
    seal_local_blob(&key.bytes, aad.as_bytes(), &canonical_cbor(entries)?)
}

/// Ensure that all tables exist, in one write transaction.
fn create_tables(db: &Database) -> Result<()> {
    let tx = db.begin_write().map_err(map_redb)?;
    let _ = tx.open_table(INODES_TABLE).map_err(map_redb)?;
    let _ = tx.open_table(DIRENTS_TABLE).map_err(map_redb)?;
    let _ = tx.open_table(META_TABLE).map_err(map_redb)?;
    let _ = tx.open_table(JOURNAL_TABLE).map_err(map_redb)?;
    let _ = tx.open_table(EXTENTS_TABLE).map_err(map_redb)?;
    tx.commit().map_err(map_redb)
}

/// Read and decrypt a metadata value.
fn read_meta(db: &Database, k_local: &[u8; AEAD_KEY_BYTES], key: &str) -> Result<Option<Vec<u8>>> {
    let tx = db.begin_read().map_err(map_redb)?;
    let tbl = tx.open_table(META_TABLE).map_err(map_redb)?;
    let Some(guard) = tbl.get(key).map_err(map_redb)? else {
        return Ok(None);
    };
    let aad = format!("redb:meta:{key}");
    open_local_blob(k_local, aad.as_bytes(), guard.value()).map(Some)
}

impl EncryptedLocalStore {
    /// Open or initialize an encrypted local store at `state_dir` under memory-only `k_local`.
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
        fs::create_dir_all(state_dir)?;
        let upper_dir = state_dir.join("upper");
        let cache_dir = state_dir.join("cache");
        fs::create_dir_all(&upper_dir)?;
        fs::create_dir_all(&cache_dir)?;
        // Opening the databases writes to them, for which a full volume needs this space.
        let reserve = Reserve::released(state_dir.join("reserve"), STORE_RESERVE_FILE_BYTES);

        #[cfg(unix)]
        let (owner_uid, group_id) = {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            for dir in [state_dir, &upper_dir, &cache_dir] {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
            }
            let meta = fs::metadata(state_dir)?;
            (meta.uid(), meta.gid())
        };
        #[cfg(not(unix))]
        let (owner_uid, group_id) = (0u32, 0u32);

        let db_path = state_dir.join("meta.redb");
        let db = Database::create(&db_path).map_err(map_redb)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&db_path, fs::Permissions::from_mode(0o600))?;
        }

        create_tables(&db)?;

        // Restore persisted inode counter if reopening an existing store. This also fails with
        // another key, before the cache takes its files for damaged ones.
        let next_ino = read_meta(&db, &k_local, "next_ino")?
            .and_then(|raw| raw.try_into().ok())
            .map_or(FIRST_DYNAMIC_INO, u64::from_be_bytes);
        let k_local = Arc::new(RwLock::new(LocalKey::new(Zeroizing::new(k_local))));
        let measure = measure_volume_of(state_dir.to_path_buf());
        let cache_key = Arc::clone(&k_local);
        let cache = ChunkCache::open(cache_dir, cache_key, cache_max_bytes, measure, reserve)?;
        Ok(Self {
            db,
            upper_dir,
            cache,
            k_local,
            owner_uid,
            owner_gid: group_id,
            next_ino: AtomicU64::new(next_ino.max(FIRST_DYNAMIC_INO)),
            last_ns: AtomicU64::new(wall_nanos()),
            tmp_seq: AtomicU64::new(1),
            io_lock: Mutex::new(()),
        })
    }

    /// Borrow the key for one operation. [`EncryptedLocalStore::lock`] waits until it is returned.
    fn key(&self) -> Result<RwLockReadGuard<'_, LocalKey>> {
        borrow_key(&self.k_local)
    }

    /// Start a change of the database, if the volume has room for it.
    fn begin_write(&self, room: Room) -> Result<WriteTransaction> {
        self.cache.make_room_for_records(room)?;
        self.db.begin_write().map_err(map_redb)
    }

    /// Zeroize `k_local`. Every operation fails until [`EncryptedLocalStore::unlock`].
    pub fn lock(&self) {
        let mut key = self.k_local.write().unwrap_or_else(PoisonError::into_inner);
        key.erase();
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
        let tx = self.db.begin_read().map_err(map_redb)?;
        let tbl = tx.open_table(INODES_TABLE).map_err(map_redb)?;
        let sealed = tbl.get(ROOT_INO).map_err(map_redb)?;
        let sealed = sealed.ok_or_else(|| SpaceError::Validation {
            reason: "the local store has no root inode".into(),
        })?;
        let aad = format!("redb:inode:{ROOT_INO}");
        if open_local_blob(&k_local, aad.as_bytes(), sealed.value()).is_err() {
            return Err(SpaceError::Unauthorized {
                reason: "the keys of this grant do not open the Space's local store".into(),
            });
        }
        let mut key = self.k_local.write().unwrap_or_else(PoisonError::into_inner);
        *key = LocalKey::new(k_local);
        Ok(())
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

    /// Allocate and persist the next unique dynamic inode number.
    pub fn alloc_ino(&self) -> Result<u64> {
        Ok(self.alloc_inos(1)?.start)
    }

    /// Allocate and persist `count` inode numbers, which are never given out again.
    pub fn alloc_inos(&self, count: u64) -> Result<Range<u64>> {
        assert!(count > 0);
        let first = self.next_ino.fetch_add(count, Ordering::SeqCst);
        let end = first + count;
        self.put_meta("next_ino", &end.to_be_bytes())?;
        Ok(first..end)
    }

    /// Store and delete `changes` in one transaction. If it fails, nothing has changed.
    pub fn apply(&self, changes: &ObjectChanges, room: Room) -> Result<()> {
        let key = self.key()?;
        let tx = self.begin_write(room)?;
        {
            let mut inodes = tx.open_table(INODES_TABLE).map_err(map_redb)?;
            let mut dirents = tx.open_table(DIRENTS_TABLE).map_err(map_redb)?;
            for ino in &changes.removed {
                assert_ne!(*ino, ROOT_INO);
                let _ = inodes.remove(ino).map_err(map_redb)?;
                let _ = dirents.remove(ino).map_err(map_redb)?;
            }
            for inode in &changes.inodes {
                let sealed = seal_inode(&key, inode)?;
                inodes
                    .insert(inode.ino, sealed.as_slice())
                    .map_err(map_redb)?;
            }
            for (ino, entries) in &changes.dirents {
                let sealed = seal_dirents(&key, *ino, entries)?;
                dirents.insert(ino, sealed.as_slice()).map_err(map_redb)?;
            }
        }
        tx.commit().map_err(map_redb)
    }

    /// Store an AEAD-sealed metadata value in `redb`.
    pub fn put_meta(&self, key: &str, value: &[u8]) -> Result<()> {
        let local = self.key()?;
        let aad = format!("redb:meta:{key}");
        let sealed = seal_local_blob(&local.bytes, aad.as_bytes(), value)?;
        let tx = self.begin_write(Room::Free)?;
        {
            let mut tbl = tx.open_table(META_TABLE).map_err(map_redb)?;
            tbl.insert(key, sealed.as_slice()).map_err(map_redb)?;
        }
        tx.commit().map_err(map_redb)?;
        Ok(())
    }

    /// Read and decrypt a metadata value from `redb`.
    pub fn get_meta(&self, key: &str) -> Result<Option<Vec<u8>>> {
        read_meta(&self.db, &self.key()?.bytes, key)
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
        tx.commit().map_err(map_redb)?;
        Ok(())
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
        tx.commit().map_err(map_redb)?;
        Ok(())
    }

    /// Persist an AEAD-sealed [`StoredInode`] into `redb`.
    pub fn put_inode(&self, inode: &StoredInode, room: Room) -> Result<()> {
        let key = self.key()?;
        let sealed = seal_inode(&key, inode)?;
        let tx = self.begin_write(room)?;
        {
            let mut tbl = tx.open_table(INODES_TABLE).map_err(map_redb)?;
            tbl.insert(inode.ino, sealed.as_slice()).map_err(map_redb)?;
        }
        tx.commit().map_err(map_redb)?;
        Ok(())
    }

    /// Fetch and decrypt a [`StoredInode`] from `redb`.
    pub fn get_inode(&self, ino: u64) -> Result<Option<StoredInode>> {
        let key = self.key()?;
        let tx = self.db.begin_read().map_err(map_redb)?;
        let tbl = tx.open_table(INODES_TABLE).map_err(map_redb)?;
        let Some(guard) = tbl.get(ino).map_err(map_redb)? else {
            return Ok(None);
        };
        let aad = format!("redb:inode:{ino}");
        let cbor = open_local_blob(&key.bytes, aad.as_bytes(), guard.value())?;
        let inode: StoredInode =
            ciborium::from_reader(cbor.as_slice()).map_err(|e| SpaceError::Serialization {
                reason: format!("failed to decode StoredInode: {e}"),
            })?;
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
        let aad = format!("redb:dir:{parent_ino}");
        let cbor = open_local_blob(&key.bytes, aad.as_bytes(), guard.value())?;
        let map: BTreeMap<String, u64> =
            ciborium::from_reader(cbor.as_slice()).map_err(|e| SpaceError::Serialization {
                reason: format!("failed to decode directory entries: {e}"),
            })?;
        Ok(map)
    }

    /// Encrypt and persist the directory entry map for `parent_ino`.
    pub fn put_dirents(&self, parent_ino: u64, entries: &BTreeMap<String, u64>) -> Result<()> {
        let key = self.key()?;
        let sealed = seal_dirents(&key, parent_ino, entries)?;
        let tx = self.begin_write(Room::Free)?;
        {
            let mut tbl = tx.open_table(DIRENTS_TABLE).map_err(map_redb)?;
            tbl.insert(parent_ino, sealed.as_slice())
                .map_err(map_redb)?;
        }
        tx.commit().map_err(map_redb)?;
        Ok(())
    }

    fn extent_path(&self, key: &LocalKey, ino: u64, extent_idx: u64) -> PathBuf {
        let mut msg = [0u8; 20];
        msg[..4].copy_from_slice(b"ext:");
        msg[4..12].copy_from_slice(&ino.to_be_bytes());
        msg[12..20].copy_from_slice(&extent_idx.to_be_bytes());
        let mac = blake3::keyed_hash(&key.bytes, &msg).to_hex();
        self.upper_dir.join(format!("{mac}.ext"))
    }

    fn extent_aad(ino: u64, extent_idx: u64) -> String {
        format!("upper:extent:{ino}:{extent_idx}")
    }

    fn read_extent_raw(&self, key: &LocalKey, ino: u64, idx: u64) -> Result<Option<Vec<u8>>> {
        match fs::read(self.extent_path(key, ino, idx)) {
            Ok(sealed) => {
                let aad = Self::extent_aad(ino, idx);
                open_local_blob(&key.bytes, aad.as_bytes(), &sealed).map(Some)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(SpaceError::Io(e)),
        }
    }

    fn write_extent_raw(&self, key: &LocalKey, ino: u64, idx: u64, plain: &[u8]) -> Result<()> {
        assert!(plain.len() <= LOCAL_EXTENT_BYTES);
        let aad = Self::extent_aad(ino, idx);
        let sealed = seal_local_blob(&key.bytes, aad.as_bytes(), plain)?;
        let path = self.extent_path(key, ino, idx);
        let write = || atomic_write(&path, &sealed, self.tmp_seq.fetch_add(1, Ordering::SeqCst));
        match write() {
            Err(err) if is_out_of_space(&err) => {
                self.cache.evict(CACHE_EVICT_RETRY_BYTES);
                write()
            }
            written => written,
        }
    }

    /// Record the extents `first..=last` of an inode in the index, before they are written.
    fn index_extents(&self, ino: u64, first: u64, last: u64) -> Result<()> {
        assert!(first <= last);
        let known = self.indexed_extents(ino, first, last)?;
        let absent: Vec<u64> = (first..=last).filter(|idx| !known.contains(idx)).collect();
        if absent.is_empty() {
            return Ok(());
        }
        let tx = self.begin_write(Room::Free)?;
        {
            let mut tbl = tx.open_table(EXTENTS_TABLE).map_err(map_redb)?;
            for idx in absent {
                tbl.insert((ino, idx), ()).map_err(map_redb)?;
            }
        }
        tx.commit().map_err(map_redb)
    }

    /// Indexes of the materialised extents of an inode within `first..=last`.
    fn indexed_extents(&self, ino: u64, first: u64, last: u64) -> Result<BTreeSet<u64>> {
        let tx = self.db.begin_read().map_err(map_redb)?;
        let tbl = tx.open_table(EXTENTS_TABLE).map_err(map_redb)?;
        let mut found = BTreeSet::new();
        let rows = tbl.range((ino, first)..=(ino, last)).map_err(map_redb)?;
        for row in rows {
            let (key, _) = row.map_err(map_redb)?;
            let (owner, idx) = key.value();
            assert_eq!(owner, ino);
            found.insert(idx);
        }
        Ok(found)
    }

    /// Write `data` at `[offset, offset + data.len())` into `64 KiB` AEAD-sealed local upper extents.
    pub fn write_upper_range(&self, ino: u64, offset: u64, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let key = self.key()?;
        let _guard = self
            .io_lock
            .lock()
            .map_err(|_| SpaceError::Io(std::io::Error::other("io_lock poisoned")))?;
        let ext_size = LOCAL_EXTENT_BYTES as u64;
        let last_byte = (data.len() as u64 - 1)
            .checked_add(offset)
            .filter(|last_byte| *last_byte < FILE_BYTES_MAX);
        let last_byte = last_byte.ok_or_else(|| SpaceError::Validation {
            reason: format!("a write at {offset} would pass the largest file size"),
        })?;
        self.cache.make_room(data.len() as u64)?;
        self.index_extents(ino, offset / ext_size, last_byte / ext_size)?;
        let mut cursor = offset;
        let mut remaining = data;

        while !remaining.is_empty() {
            let ext_idx = cursor / ext_size;
            let in_ext = usize::try_from(cursor % ext_size).unwrap_or(0);
            let take = remaining.len().min(LOCAL_EXTENT_BYTES - in_ext);

            let mut buf = self
                .read_extent_raw(&key, ino, ext_idx)?
                .unwrap_or_default();
            if buf.len() < in_ext + take {
                buf.resize(in_ext + take, 0);
            }
            buf[in_ext..in_ext + take].copy_from_slice(&remaining[..take]);
            self.write_extent_raw(&key, ino, ext_idx, &buf)?;

            cursor = cursor.saturating_add(take as u64);
            remaining = &remaining[take..];
        }
        Ok(())
    }

    /// Read `[offset, min(offset + count, file_size))` from `64 KiB` AEAD-sealed local upper extents.
    pub fn read_upper_range(
        &self,
        ino: u64,
        offset: u64,
        count: usize,
        file_size: u64,
    ) -> Result<Vec<u8>> {
        if offset >= file_size || count == 0 {
            return Ok(Vec::new());
        }
        let key = self.key()?;
        let _guard = self
            .io_lock
            .lock()
            .map_err(|_| SpaceError::Io(std::io::Error::other("io_lock poisoned")))?;
        let avail = usize::try_from(file_size - offset).unwrap_or(usize::MAX);
        let to_read = count.min(avail);
        let mut out = vec![0u8; to_read];

        let ext_size = LOCAL_EXTENT_BYTES as u64;
        let mut cursor = offset;
        let mut written = 0usize;

        while written < to_read {
            let ext_idx = cursor / ext_size;
            let in_ext = usize::try_from(cursor % ext_size).unwrap_or(0);
            let take = (to_read - written).min(LOCAL_EXTENT_BYTES - in_ext);

            if let Some(ext_buf) = self.read_extent_raw(&key, ino, ext_idx)? {
                let copy_end = (in_ext + take).min(ext_buf.len());
                if copy_end > in_ext {
                    let n = copy_end - in_ext;
                    out[written..written + n].copy_from_slice(&ext_buf[in_ext..copy_end]);
                }
            }
            cursor = cursor.saturating_add(take as u64);
            written += take;
        }
        Ok(out)
    }

    /// Drop the upper extents of a file beyond `new_size`, and return how many were removed.
    ///
    /// Only indexed extents are visited, so the cost follows the data stored and not the logical
    /// size of the file.
    pub fn truncate_upper_extents(&self, ino: u64, new_size: u64) -> Result<usize> {
        let key = self.key()?;
        let _guard = self
            .io_lock
            .lock()
            .map_err(|_| SpaceError::Io(std::io::Error::other("io_lock poisoned")))?;
        let ext_size = LOCAL_EXTENT_BYTES as u64;
        let new_count = new_size.div_ceil(ext_size);
        let beyond = self.indexed_extents(ino, new_count, u64::MAX)?;
        // An extent leaves the index only after its file is gone, so none is ever forgotten.
        for idx in &beyond {
            if let Err(e) = fs::remove_file(self.extent_path(&key, ino, *idx)) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(SpaceError::Io(e));
                }
            }
        }
        self.forget_extents(ino, &beyond)?;

        let tail_rem = usize::try_from(new_size % ext_size).unwrap_or(0);
        if tail_rem > 0 {
            let tail_idx = new_count - 1;
            if let Some(mut buf) = self.read_extent_raw(&key, ino, tail_idx)? {
                if buf.len() > tail_rem {
                    buf.truncate(tail_rem);
                    self.write_extent_raw(&key, ino, tail_idx, &buf)?;
                }
            }
        }
        Ok(beyond.len())
    }

    fn forget_extents(&self, ino: u64, extents: &BTreeSet<u64>) -> Result<()> {
        if extents.is_empty() {
            return Ok(());
        }
        let tx = self.begin_write(Room::Reserve)?;
        {
            let mut tbl = tx.open_table(EXTENTS_TABLE).map_err(map_redb)?;
            for idx in extents {
                let _ = tbl.remove((ino, *idx)).map_err(map_redb)?;
            }
        }
        tx.commit().map_err(map_redb)
    }

    /// Delete all local upper extents of an unlinked inode.
    pub fn delete_all_upper_extents(&self, ino: u64) -> Result<usize> {
        self.truncate_upper_extents(ino, 0)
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
mod tests {
    use super::*;

    const EXTENT: u64 = LOCAL_EXTENT_BYTES as u64;

    fn store() -> (tempfile::TempDir, EncryptedLocalStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = EncryptedLocalStore::open(dir.path(), [7; 32], 1024 * 1024).unwrap();
        (dir, store)
    }

    fn root_inode() -> StoredInode {
        StoredInode {
            ino: ROOT_INO,
            ftype: FType3::Dir,
            mode: 0o755,
            nlink: 2,
            uid: 0,
            gid: 0,
            size: 0,
            atime_ns: 0,
            mtime_ns: 0,
            ctime_ns: 0,
            createverf: None,
            symlink_target: None,
            remote_payload: None,
            remote_manifest: None,
            has_upper_extents: false,
            artifact_published: false,
        }
    }

    fn files_in(dir: &Path) -> usize {
        fs::read_dir(dir).unwrap().count()
    }

    #[test]
    fn shrinking_a_sparse_file_visits_only_its_stored_extents() {
        let (_dir, store) = store();
        store.write_upper_range(20, 0, b"head").unwrap();
        store
            .write_upper_range(20, FILE_BYTES_MAX - 4, b"tail")
            .unwrap();
        store.write_upper_range(21, 5 * EXTENT, b"other").unwrap();
        assert_eq!(files_in(store.upper_dir()), 3);

        assert_eq!(store.truncate_upper_extents(20, 0).unwrap(), 2);
        assert_eq!(store.truncate_upper_extents(20, 0).unwrap(), 0);
        assert_eq!(files_in(store.upper_dir()), 1);
        let other = store.read_upper_range(21, 5 * EXTENT, 5, 6 * EXTENT);
        assert_eq!(other.unwrap(), b"other");
    }

    #[test]
    fn a_shorter_file_keeps_the_extents_it_still_needs() {
        let (_dir, store) = store();
        let data = vec![9; 3 * LOCAL_EXTENT_BYTES];
        store.write_upper_range(20, 0, &data).unwrap();
        store.write_upper_range(20, EXTENT, &data[..10]).unwrap();
        assert_eq!(store.truncate_upper_extents(20, 2 * EXTENT).unwrap(), 1);
        assert_eq!(store.truncate_upper_extents(20, EXTENT + 1).unwrap(), 0);
        // What was cut off does not come back when the file grows again.
        let grown = store.read_upper_range(20, EXTENT, 3, 3 * EXTENT).unwrap();
        assert_eq!(grown, [9, 0, 0]);
        assert_eq!(store.delete_all_upper_extents(20).unwrap(), 2);
        assert_eq!(files_in(store.upper_dir()), 0);
    }

    #[test]
    fn no_extent_is_written_past_the_largest_file() {
        let (_dir, store) = store();
        for offset in [FILE_BYTES_MAX, u64::MAX] {
            assert!(store.write_upper_range(20, offset, b"x").is_err());
        }
        assert!(store
            .write_upper_range(20, FILE_BYTES_MAX - 1, b"xy")
            .is_err());
        store
            .write_upper_range(20, FILE_BYTES_MAX - 1, b"x")
            .unwrap();
        assert_eq!(files_in(store.upper_dir()), 1);
    }

    #[test]
    fn a_locked_store_answers_nothing_until_its_own_key_returns() {
        let (_dir, store) = store();
        store.put_inode(&root_inode(), Room::Free).unwrap();
        store.write_upper_range(20, 0, b"edit").unwrap();
        assert!(!store.is_locked());
        store.lock();
        assert!(store.is_locked());
        assert!(store.get_inode(ROOT_INO).is_err());
        assert!(store.write_upper_range(20, 0, b"late").is_err());
        assert!(store.read_upper_range(20, 0, 4, 4).is_err());
        assert!(store.put_meta("m", b"v").is_err());

        let wrong = store.unlock(Zeroizing::new([8; 32]));
        assert!(matches!(wrong, Err(SpaceError::Unauthorized { .. })));
        assert!(store.is_locked());
        store.unlock(Zeroizing::new([7; 32])).unwrap();
        assert_eq!(store.read_upper_range(20, 0, 4, 4).unwrap(), b"edit");
    }
}
