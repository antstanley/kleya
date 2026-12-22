//! `k_local`-encrypted `redb` metadata store, `64 KiB` AEAD-sealed local upper extents,
//! and encrypted `NVMe` chunk LRU cache.

use crate::proto::{FAttr3, FType3, NfsTime3, VERF3_LEN};
use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};
use space_core::{
    crypto::{canonical_cbor, open_local_blob, seal_local_blob},
    limits::{AEAD_KEY_BYTES, LOCAL_EXTENT_BYTES},
    model::{Blake3Digest, ChunkRef, InodePayload},
    Result, SpaceError,
};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex,
    },
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

const INODES_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("inodes");
const DIRENTS_TABLE: TableDefinition<u64, &[u8]> = TableDefinition::new("dirents");
const META_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
const LRU_TABLE: TableDefinition<&[u8], &[u8]> = TableDefinition::new("chunk_lru");
/// Records waiting to be stored in the bucket, by object key.
const JOURNAL_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("journal");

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
    /// POSIX permission bits (`0o7777`).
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
            mode: self.mode & 0o7777,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct LruRecord {
    last_access_seq: u64,
    byte_len: u32,
}

/// Encrypted local persistence engine backed by `redb` + `64 KiB` AEAD extents + chunk LRU cache.
pub struct EncryptedLocalStore {
    db: Database,
    upper_dir: PathBuf,
    cache_dir: PathBuf,
    k_local: Zeroizing<[u8; AEAD_KEY_BYTES]>,
    cache_max_bytes: u64,
    owner_uid: u32,
    owner_gid: u32,
    next_ino: AtomicU64,
    last_ns: AtomicU64,
    lru_seq: AtomicU64,
    tmp_seq: AtomicU64,
    io_lock: Mutex<()>,
}

fn map_redb<E: std::fmt::Display>(err: E) -> SpaceError {
    SpaceError::Io(std::io::Error::other(format!("redb error: {err}")))
}

fn wall_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(1_000_000_000, |d| {
            u64::try_from(d.as_nanos()).unwrap_or(u64::MAX / 2)
        })
}

fn atomic_write(path: &Path, bytes: &[u8], tmp_id: u64) -> Result<()> {
    let tmp = path.with_extension(format!("tmp.{tmp_id}"));
    fs::write(&tmp, bytes)?;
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

/// Ensure that all tables exist, in one write transaction.
fn create_tables(db: &Database) -> Result<()> {
    let tx = db.begin_write().map_err(map_redb)?;
    let _ = tx.open_table(INODES_TABLE).map_err(map_redb)?;
    let _ = tx.open_table(DIRENTS_TABLE).map_err(map_redb)?;
    let _ = tx.open_table(META_TABLE).map_err(map_redb)?;
    let _ = tx.open_table(LRU_TABLE).map_err(map_redb)?;
    let _ = tx.open_table(JOURNAL_TABLE).map_err(map_redb)?;
    tx.commit().map_err(map_redb)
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

        let store = Self {
            db,
            upper_dir,
            cache_dir,
            k_local: Zeroizing::new(k_local),
            cache_max_bytes,
            owner_uid,
            owner_gid: group_id,
            next_ino: AtomicU64::new(FIRST_DYNAMIC_INO),
            last_ns: AtomicU64::new(wall_nanos()),
            lru_seq: AtomicU64::new(1),
            tmp_seq: AtomicU64::new(1),
            io_lock: Mutex::new(()),
        };

        // Restore persisted inode counter if reopening an existing store.
        if let Some(raw) = store.get_meta("next_ino")? {
            if raw.len() == 8 {
                let saved = u64::from_be_bytes([
                    raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
                ]);
                store
                    .next_ino
                    .store(saved.max(FIRST_DYNAMIC_INO), Ordering::SeqCst);
            }
        }
        Ok(store)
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
        let ino = self.next_ino.fetch_add(1, Ordering::SeqCst);
        self.put_meta("next_ino", &(ino + 1).to_be_bytes())?;
        Ok(ino)
    }

    /// Store an AEAD-sealed metadata value in `redb`.
    pub fn put_meta(&self, key: &str, value: &[u8]) -> Result<()> {
        let aad = format!("redb:meta:{key}");
        let sealed = seal_local_blob(&self.k_local, aad.as_bytes(), value)?;
        let tx = self.db.begin_write().map_err(map_redb)?;
        {
            let mut tbl = tx.open_table(META_TABLE).map_err(map_redb)?;
            tbl.insert(key, sealed.as_slice()).map_err(map_redb)?;
        }
        tx.commit().map_err(map_redb)?;
        Ok(())
    }

    /// Read and decrypt a metadata value from `redb`.
    pub fn get_meta(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let tx = self.db.begin_read().map_err(map_redb)?;
        let tbl = tx.open_table(META_TABLE).map_err(map_redb)?;
        let Some(guard) = tbl.get(key).map_err(map_redb)? else {
            return Ok(None);
        };
        let aad = format!("redb:meta:{key}");
        let plain = open_local_blob(&self.k_local, aad.as_bytes(), guard.value())?;
        Ok(Some(plain))
    }

    /// Durably store an AEAD-sealed record that waits to be uploaded to `key`.
    pub fn put_journal(&self, key: &str, value: &[u8]) -> Result<()> {
        assert_ne!(key, "");
        let aad = format!("redb:journal:{key}");
        let sealed = seal_local_blob(&self.k_local, aad.as_bytes(), value)?;
        let tx = self.db.begin_write().map_err(map_redb)?;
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
        let tx = self.db.begin_read().map_err(map_redb)?;
        let tbl = tx.open_table(JOURNAL_TABLE).map_err(map_redb)?;
        let Some(guard) = tbl.get(key).map_err(map_redb)? else {
            return Ok(None);
        };
        let aad = format!("redb:journal:{key}");
        open_local_blob(&self.k_local, aad.as_bytes(), guard.value()).map(Some)
    }

    /// Remove the record journaled for `key`, if any.
    pub fn remove_journal(&self, key: &str) -> Result<()> {
        let tx = self.db.begin_write().map_err(map_redb)?;
        {
            let mut tbl = tx.open_table(JOURNAL_TABLE).map_err(map_redb)?;
            let _ = tbl.remove(key).map_err(map_redb)?;
        }
        tx.commit().map_err(map_redb)?;
        Ok(())
    }

    /// Persist an AEAD-sealed [`StoredInode`] into `redb`.
    pub fn put_inode(&self, inode: &StoredInode) -> Result<()> {
        let cbor = canonical_cbor(inode)?;
        let aad = format!("redb:inode:{}", inode.ino);
        let sealed = seal_local_blob(&self.k_local, aad.as_bytes(), &cbor)?;
        let tx = self.db.begin_write().map_err(map_redb)?;
        {
            let mut tbl = tx.open_table(INODES_TABLE).map_err(map_redb)?;
            tbl.insert(inode.ino, sealed.as_slice()).map_err(map_redb)?;
        }
        tx.commit().map_err(map_redb)?;
        Ok(())
    }

    /// Fetch and decrypt a [`StoredInode`] from `redb`.
    pub fn get_inode(&self, ino: u64) -> Result<Option<StoredInode>> {
        let tx = self.db.begin_read().map_err(map_redb)?;
        let tbl = tx.open_table(INODES_TABLE).map_err(map_redb)?;
        let Some(guard) = tbl.get(ino).map_err(map_redb)? else {
            return Ok(None);
        };
        let aad = format!("redb:inode:{ino}");
        let cbor = open_local_blob(&self.k_local, aad.as_bytes(), guard.value())?;
        let inode: StoredInode =
            ciborium::from_reader(cbor.as_slice()).map_err(|e| SpaceError::Serialization {
                reason: format!("failed to decode StoredInode: {e}"),
            })?;
        Ok(Some(inode))
    }

    /// Remove an inode entry from `redb`.
    pub fn delete_inode(&self, ino: u64) -> Result<()> {
        let tx = self.db.begin_write().map_err(map_redb)?;
        {
            let mut tbl = tx.open_table(INODES_TABLE).map_err(map_redb)?;
            let _ = tbl.remove(ino).map_err(map_redb)?;
        }
        tx.commit().map_err(map_redb)?;
        Ok(())
    }

    /// Read and decrypt the directory entry map (`name -> child_ino`) for `parent_ino`.
    pub fn get_dirents(&self, parent_ino: u64) -> Result<BTreeMap<String, u64>> {
        let tx = self.db.begin_read().map_err(map_redb)?;
        let tbl = tx.open_table(DIRENTS_TABLE).map_err(map_redb)?;
        let Some(guard) = tbl.get(parent_ino).map_err(map_redb)? else {
            return Ok(BTreeMap::new());
        };
        let aad = format!("redb:dir:{parent_ino}");
        let cbor = open_local_blob(&self.k_local, aad.as_bytes(), guard.value())?;
        let map: BTreeMap<String, u64> =
            ciborium::from_reader(cbor.as_slice()).map_err(|e| SpaceError::Serialization {
                reason: format!("failed to decode directory entries: {e}"),
            })?;
        Ok(map)
    }

    /// Encrypt and persist the directory entry map for `parent_ino`.
    pub fn put_dirents(&self, parent_ino: u64, entries: &BTreeMap<String, u64>) -> Result<()> {
        let cbor = canonical_cbor(entries)?;
        let aad = format!("redb:dir:{parent_ino}");
        let sealed = seal_local_blob(&self.k_local, aad.as_bytes(), &cbor)?;
        let tx = self.db.begin_write().map_err(map_redb)?;
        {
            let mut tbl = tx.open_table(DIRENTS_TABLE).map_err(map_redb)?;
            tbl.insert(parent_ino, sealed.as_slice())
                .map_err(map_redb)?;
        }
        tx.commit().map_err(map_redb)?;
        Ok(())
    }

    /// Delete the directory table entry for a removed directory inode.
    pub fn delete_dirents(&self, dir_ino: u64) -> Result<()> {
        let tx = self.db.begin_write().map_err(map_redb)?;
        {
            let mut tbl = tx.open_table(DIRENTS_TABLE).map_err(map_redb)?;
            let _ = tbl.remove(dir_ino).map_err(map_redb)?;
        }
        tx.commit().map_err(map_redb)?;
        Ok(())
    }

    fn extent_path(&self, ino: u64, extent_idx: u64) -> PathBuf {
        let mut msg = [0u8; 20];
        msg[..4].copy_from_slice(b"ext:");
        msg[4..12].copy_from_slice(&ino.to_be_bytes());
        msg[12..20].copy_from_slice(&extent_idx.to_be_bytes());
        let mac = blake3::keyed_hash(&self.k_local, &msg).to_hex();
        self.upper_dir.join(format!("{mac}.ext"))
    }

    fn extent_aad(ino: u64, extent_idx: u64) -> String {
        format!("upper:extent:{ino}:{extent_idx}")
    }

    fn read_extent_raw(&self, ino: u64, extent_idx: u64) -> Result<Option<Vec<u8>>> {
        let path = self.extent_path(ino, extent_idx);
        match fs::read(&path) {
            Ok(sealed) => {
                let aad = Self::extent_aad(ino, extent_idx);
                let plain = open_local_blob(&self.k_local, aad.as_bytes(), &sealed)?;
                Ok(Some(plain))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(SpaceError::Io(e)),
        }
    }

    fn write_extent_raw(&self, ino: u64, extent_idx: u64, plain: &[u8]) -> Result<()> {
        assert!(plain.len() <= LOCAL_EXTENT_BYTES);
        let path = self.extent_path(ino, extent_idx);
        let aad = Self::extent_aad(ino, extent_idx);
        let sealed = seal_local_blob(&self.k_local, aad.as_bytes(), plain)?;
        let tmp_id = self.tmp_seq.fetch_add(1, Ordering::SeqCst);
        atomic_write(&path, &sealed, tmp_id)
    }

    /// Write `data` at `[offset, offset + data.len())` into `64 KiB` AEAD-sealed local upper extents.
    pub fn write_upper_range(&self, ino: u64, offset: u64, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let _guard = self
            .io_lock
            .lock()
            .map_err(|_| SpaceError::Io(std::io::Error::other("io_lock poisoned")))?;
        let ext_size = LOCAL_EXTENT_BYTES as u64;
        let mut cursor = offset;
        let mut remaining = data;

        while !remaining.is_empty() {
            let ext_idx = cursor / ext_size;
            let in_ext = usize::try_from(cursor % ext_size).unwrap_or(0);
            let take = remaining.len().min(LOCAL_EXTENT_BYTES - in_ext);

            let mut buf = self.read_extent_raw(ino, ext_idx)?.unwrap_or_default();
            if buf.len() < in_ext + take {
                buf.resize(in_ext + take, 0);
            }
            buf[in_ext..in_ext + take].copy_from_slice(&remaining[..take]);
            self.write_extent_raw(ino, ext_idx, &buf)?;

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

            if let Some(ext_buf) = self.read_extent_raw(ino, ext_idx)? {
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

    /// Truncate or remove `64 KiB` upper extents when shrinking a file from `old_size` to `new_size`.
    pub fn truncate_upper_extents(&self, ino: u64, old_size: u64, new_size: u64) -> Result<()> {
        if new_size >= old_size {
            return Ok(());
        }
        let _guard = self
            .io_lock
            .lock()
            .map_err(|_| SpaceError::Io(std::io::Error::other("io_lock poisoned")))?;
        let ext_size = LOCAL_EXTENT_BYTES as u64;
        let old_count = old_size.div_ceil(ext_size);
        let new_count = new_size.div_ceil(ext_size);
        for idx in new_count..old_count {
            let path = self.extent_path(ino, idx);
            if let Err(e) = fs::remove_file(&path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    return Err(SpaceError::Io(e));
                }
            }
        }
        let tail_rem = usize::try_from(new_size % ext_size).unwrap_or(0);
        if new_count > 0 && tail_rem > 0 {
            let tail_idx = new_count - 1;
            if let Some(mut buf) = self.read_extent_raw(ino, tail_idx)? {
                if buf.len() > tail_rem {
                    buf.truncate(tail_rem);
                    self.write_extent_raw(ino, tail_idx, &buf)?;
                }
            }
        }
        Ok(())
    }

    /// Delete all local upper extents for an unlinked inode.
    pub fn delete_all_upper_extents(&self, ino: u64, size: u64) -> Result<()> {
        self.truncate_upper_extents(ino, size, 0)
    }

    fn cache_path(&self, digest: &Blake3Digest) -> PathBuf {
        let mac = blake3::keyed_hash(&self.k_local, digest.as_bytes()).to_hex();
        self.cache_dir.join(format!("{mac}.chk"))
    }

    /// Look up and decrypt a chunk in the local `NVMe` LRU cache, verifying its `BLAKE3` digest.
    pub fn get_cached_chunk(&self, digest: &Blake3Digest) -> Result<Option<Vec<u8>>> {
        let path = self.cache_path(digest);
        let sealed = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(SpaceError::Io(e)),
        };
        let aad = format!("cache:chunk:{digest}");
        let plain = open_local_blob(&self.k_local, aad.as_bytes(), &sealed)?;
        let actual = Blake3Digest::hash(&plain);
        if actual != *digest {
            return Err(SpaceError::IntegrityMismatch {
                expected: digest.to_hex(),
                actual: actual.to_hex(),
            });
        }
        // Touch LRU timestamp in `redb`.
        let seq = self.lru_seq.fetch_add(1, Ordering::SeqCst);
        let byte_len = u32::try_from(plain.len()).unwrap_or(u32::MAX);
        self.record_lru(digest, seq, byte_len)?;
        Ok(Some(plain))
    }

    /// Verify, AEAD-seal under `k_local`, and store a chunk into the `NVMe` LRU cache,
    /// evicting the least-recently-used chunks when exceeding `cache_max_bytes`.
    pub fn put_cached_chunk(&self, digest: &Blake3Digest, plaintext: &[u8]) -> Result<()> {
        let actual = Blake3Digest::hash(plaintext);
        if actual != *digest {
            return Err(SpaceError::IntegrityMismatch {
                expected: digest.to_hex(),
                actual: actual.to_hex(),
            });
        }
        let aad = format!("cache:chunk:{digest}");
        let sealed = seal_local_blob(&self.k_local, aad.as_bytes(), plaintext)?;
        let tmp_id = self.tmp_seq.fetch_add(1, Ordering::SeqCst);
        atomic_write(&self.cache_path(digest), &sealed, tmp_id)?;
        let seq = self.lru_seq.fetch_add(1, Ordering::SeqCst);
        let byte_len = u32::try_from(plaintext.len()).unwrap_or(u32::MAX);
        self.record_lru(digest, seq, byte_len)?;
        self.evict_lru_if_needed()?;
        Ok(())
    }

    fn record_lru(&self, digest: &Blake3Digest, seq: u64, byte_len: u32) -> Result<()> {
        let rec = LruRecord {
            last_access_seq: seq,
            byte_len,
        };
        let cbor = canonical_cbor(&rec)?;
        let sealed = seal_local_blob(&self.k_local, b"redb:lru", &cbor)?;
        let tx = self.db.begin_write().map_err(map_redb)?;
        {
            let mut tbl = tx.open_table(LRU_TABLE).map_err(map_redb)?;
            tbl.insert(digest.as_bytes().as_slice(), sealed.as_slice())
                .map_err(map_redb)?;
        }
        tx.commit().map_err(map_redb)?;
        Ok(())
    }

    fn evict_lru_if_needed(&self) -> Result<()> {
        let mut entries: Vec<(Blake3Digest, u64, u64)> = Vec::new();
        let mut total: u64 = 0;
        {
            let tx = self.db.begin_read().map_err(map_redb)?;
            let tbl = tx.open_table(LRU_TABLE).map_err(map_redb)?;
            for item in tbl.iter().map_err(map_redb)? {
                let (k, v) = item.map_err(map_redb)?;
                let raw_k: [u8; 32] = match k.value().try_into() {
                    Ok(a) => a,
                    Err(_) => continue,
                };
                let digest = Blake3Digest::from_bytes(raw_k);
                let cbor = open_local_blob(&self.k_local, b"redb:lru", v.value())?;
                let rec: LruRecord = ciborium::from_reader(cbor.as_slice()).map_err(|e| {
                    SpaceError::Serialization {
                        reason: format!("failed to decode LruRecord: {e}"),
                    }
                })?;
                total = total.saturating_add(u64::from(rec.byte_len));
                entries.push((digest, rec.last_access_seq, u64::from(rec.byte_len)));
            }
        }
        if total <= self.cache_max_bytes {
            return Ok(());
        }
        entries.sort_by_key(|(_, seq, _)| *seq);
        let tx = self.db.begin_write().map_err(map_redb)?;
        {
            let mut tbl = tx.open_table(LRU_TABLE).map_err(map_redb)?;
            for (digest, _, bytes) in entries {
                if total <= self.cache_max_bytes {
                    break;
                }
                let _ = tbl.remove(digest.as_bytes().as_slice()).map_err(map_redb)?;
                let _ = fs::remove_file(self.cache_path(&digest));
                total = total.saturating_sub(bytes);
            }
        }
        tx.commit().map_err(map_redb)?;
        Ok(())
    }

    /// Return the directory containing AEAD-sealed `64 KiB` upper extents (useful for auditing).
    #[must_use]
    pub fn upper_dir(&self) -> &Path {
        &self.upper_dir
    }

    /// Return the directory containing AEAD-sealed `NVMe` chunk cache files.
    #[must_use]
    pub fn cache_dir(&self) -> &Path {
        &self.cache_dir
    }
}
