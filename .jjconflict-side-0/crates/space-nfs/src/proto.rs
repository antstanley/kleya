//! RFC 1813 `NFSv3` and `MOUNTv3` wire constants, types, and XDR encoders.

use crate::xdr::{XdrReader, XdrWriter};
use space_core::{crypto::random_bytes, limits::MODE_MASK, Result, SpaceError};
use zeroize::Zeroizing;

/// ONC-RPC program number for NFS.
pub const NFS_PROGRAM: u32 = 100_003;
/// NFS protocol version 3.
pub const NFS_V3: u32 = 3;
/// ONC-RPC program number for MOUNT.
pub const MOUNT_PROGRAM: u32 = 100_005;
/// MOUNT protocol version 3.
pub const MOUNT_V3: u32 = 3;

/// Fixed filehandle byte length: the inode number, then a keyed `BLAKE3` tag.
pub const FH3_LEN: usize = 32;
/// Length of the inode number at the start of a filehandle.
const FH3_INO_LEN: usize = 8;
/// Longest `nfs_fh3` the protocol allows (`NFS3_FHSIZE`).
pub(crate) const FH3_WIRE_BYTES_MAX: usize = 64;
/// Fixed verifier byte length (`createverf3`, `writeverf3`, `cookieverf3`).
pub const VERF3_LEN: usize = 8;

/// `MOUNTv3` procedure numbers.
pub mod mount_proc {
    /// `MOUNTPROC3_NULL`
    pub const NULL: u32 = 0;
    /// `MOUNTPROC3_MNT`
    pub const MNT: u32 = 1;
    /// `MOUNTPROC3_DUMP`
    pub const DUMP: u32 = 2;
    /// `MOUNTPROC3_UMNT`
    pub const UMNT: u32 = 3;
    /// `MOUNTPROC3_UMNTALL`
    pub const UMNTALL: u32 = 4;
    /// `MOUNTPROC3_EXPORT`
    pub const EXPORT: u32 = 5;
}

/// `NFSv3` procedure numbers (RFC 1813).
pub mod nfs_proc {
    /// `NFSPROC3_NULL`
    pub const NULL: u32 = 0;
    /// `NFSPROC3_GETATTR`
    pub const GETATTR: u32 = 1;
    /// `NFSPROC3_SETATTR`
    pub const SETATTR: u32 = 2;
    /// `NFSPROC3_LOOKUP`
    pub const LOOKUP: u32 = 3;
    /// `NFSPROC3_ACCESS`
    pub const ACCESS: u32 = 4;
    /// `NFSPROC3_READLINK`
    pub const READLINK: u32 = 5;
    /// `NFSPROC3_READ`
    pub const READ: u32 = 6;
    /// `NFSPROC3_WRITE`
    pub const WRITE: u32 = 7;
    /// `NFSPROC3_CREATE`
    pub const CREATE: u32 = 8;
    /// `NFSPROC3_MKDIR`
    pub const MKDIR: u32 = 9;
    /// `NFSPROC3_SYMLINK`
    pub const SYMLINK: u32 = 10;
    /// `NFSPROC3_MKNOD`
    pub const MKNOD: u32 = 11;
    /// `NFSPROC3_REMOVE`
    pub const REMOVE: u32 = 12;
    /// `NFSPROC3_RMDIR`
    pub const RMDIR: u32 = 13;
    /// `NFSPROC3_RENAME`
    pub const RENAME: u32 = 14;
    /// `NFSPROC3_LINK`
    pub const LINK: u32 = 15;
    /// `NFSPROC3_READDIR`
    pub const READDIR: u32 = 16;
    /// `NFSPROC3_READDIRPLUS`
    pub const READDIRPLUS: u32 = 17;
    /// `NFSPROC3_FSSTAT`
    pub const FSSTAT: u32 = 18;
    /// `NFSPROC3_FSINFO`
    pub const FSINFO: u32 = 19;
    /// `NFSPROC3_PATHCONF`
    pub const PATHCONF: u32 = 20;
    /// `NFSPROC3_COMMIT`
    pub const COMMIT: u32 = 21;
}

/// `NFSv3` status codes (RFC 1813 section 2.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum NfsStat3 {
    /// Call completed successfully.
    Ok = 0,
    /// Not owner (a change of ownership).
    Perm = 1,
    /// No such file or directory.
    NoEnt = 2,
    /// Hard I/O error (or cold read past 15s timeout / offline `/shared`).
    Io = 5,
    /// Permission denied (e.g. direct working-tree file creation in `repo/`).
    Acces = 13,
    /// File already exists (`CREATE3 GUARDED` or competing `EXCLUSIVE` verifier).
    Exist = 17,
    /// Cross-device link attempted.
    XDev = 18,
    /// Not a directory.
    NotDir = 20,
    /// Is a directory.
    IsDir = 21,
    /// Invalid argument.
    Inval = 22,
    /// File too large.
    FBig = 27,
    /// No space left on the volume of the local store.
    NoSpc = 28,
    /// Read-only filesystem (non-leased workspace, published artifact, `allowed_signers`).
    RoFs = 30,
    /// Filename too long.
    NameTooLong = 63,
    /// Directory not empty.
    NotEmpty = 66,
    /// Quota exceeded (too many claims of one workspace).
    DQuot = 69,
    /// Invalid/stale filehandle.
    Stale = 70,
    /// Illegal NFS file handle.
    BadHandle = 10_001,
    /// Update synchronization mismatch (`SETATTR3` guard failed).
    NotSync = 10_002,
    /// Operation not supported (`MKNOD3`).
    NotSupp = 10_004,
    /// Transient cold-read delay (`0..5 s` while hydrating from peers/S3).
    Jukebox = 10_008,
}

/// `NFSv3` file type (`ftype3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[repr(u32)]
pub enum FType3 {
    /// Regular file (`NF3REG`).
    Reg = 1,
    /// Directory (`NF3DIR`).
    Dir = 2,
    /// Symbolic link (`NF3LNK`).
    Lnk = 5,
}

/// `ACCESS3` permission bitmask flags.
pub mod access3 {
    /// Read file data / directory.
    pub const READ: u32 = 0x0001;
    /// Lookup name in directory.
    pub const LOOKUP: u32 = 0x0002;
    /// Rewrite existing file data / modify directory.
    pub const MODIFY: u32 = 0x0004;
    /// Grow file / add entries to directory.
    pub const EXTEND: u32 = 0x0008;
    /// Delete entry from directory.
    pub const DELETE: u32 = 0x0010;
    /// Execute file / search directory.
    pub const EXECUTE: u32 = 0x0020;
    /// All read-only bits.
    pub const ALL_READ: u32 = READ | LOOKUP | EXECUTE;
    /// All read-write bits.
    pub const ALL_RW: u32 = READ | LOOKUP | MODIFY | EXTEND | DELETE | EXECUTE;
}

/// `FSINFO3` capability bits.
pub const FSF3_LINK: u32 = 0x0001;
/// Symbolic links supported.
pub const FSF3_SYMLINK: u32 = 0x0002;
/// Pathconf properties homogeneous across filesystem.
pub const FSF3_HOMOGENEOUS: u32 = 0x0008;
/// Server supports `SETATTR3` timestamps.
pub const FSF3_CANSETTIME: u32 = 0x0010;

/// `WRITE3` stability: the data may be lost until a `COMMIT3`.
pub const UNSTABLE: u32 = 0;
/// `WRITE3` stability: the data, and what is needed to read it, survives.
pub const DATA_SYNC: u32 = 1;
/// `WRITE3` stability: the data and all attributes survive.
pub const FILE_SYNC: u32 = 2;

/// `NFSv3` timestamp (`nfstime3`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NfsTime3 {
    /// Seconds since Unix epoch.
    pub seconds: u32,
    /// Nanoseconds (`0..1_000_000_000`).
    pub nseconds: u32,
}

impl NfsTime3 {
    /// Convert monotonic nanoseconds since Unix epoch into `(seconds, nseconds)`.
    #[must_use]
    pub fn from_nanos(ns: u64) -> Self {
        let secs = u32::try_from(ns / 1_000_000_000).unwrap_or(u32::MAX);
        let nsecs = u32::try_from(ns % 1_000_000_000).unwrap_or(0);
        Self {
            seconds: secs,
            nseconds: nsecs,
        }
    }

    /// Convert `(seconds, nseconds)` back to nanoseconds since Unix epoch.
    #[must_use]
    pub fn to_nanos(self) -> u64 {
        u64::from(self.seconds)
            .saturating_mul(1_000_000_000)
            .saturating_add(u64::from(self.nseconds))
    }

    /// Encode `nfstime3` into XDR.
    pub fn encode(self, w: &mut XdrWriter) {
        w.write_u32(self.seconds);
        w.write_u32(self.nseconds);
    }

    /// Decode `nfstime3` from XDR.
    pub fn decode(r: &mut XdrReader<'_>) -> Result<Self> {
        let seconds = r.read_u32()?;
        let nseconds = r.read_u32()?;
        Ok(Self { seconds, nseconds })
    }
}

/// The `fsid` in the attributes of everything that one server instance serves.
///
/// Linux gives two mounts of the same address and port the same superblock if their `fsid` is the
/// same as well. A mount whose server is gone, and whose port another server has got, would then
/// share its cache, its unsent writes and their errors with the new mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileSystemId(u64);

impl FileSystemId {
    /// Choose an id that no other instance has.
    pub fn random() -> Result<Self> {
        // Never 0, which could be taken for no id.
        let id = u64::from_be_bytes(random_bytes()?) | 1;
        assert_ne!(id, 0);
        Ok(Self(id))
    }
}

/// `fattr3` file attribute structure (RFC 1813 section 2.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FAttr3 {
    /// File type (`Reg`, `Dir`, `Lnk`).
    pub ftype: FType3,
    /// POSIX mode permission bits (`0o1777`).
    pub mode: u32,
    /// Hard link count.
    pub nlink: u32,
    /// Owner UID.
    pub uid: u32,
    /// Owner GID.
    pub gid: u32,
    /// Logical byte size.
    pub size: u64,
    /// Allocated disk bytes.
    pub used: u64,
    /// Inode number (`fileid`).
    pub fileid: u64,
    /// Last access timestamp.
    pub atime: NfsTime3,
    /// Last data modification timestamp.
    pub mtime: NfsTime3,
    /// Last metadata change timestamp (strictly monotonic per mutation).
    pub ctime: NfsTime3,
}

impl FAttr3 {
    /// Encode `fattr3` into XDR.
    pub fn encode(&self, w: &mut XdrWriter, fsid: FileSystemId) {
        w.write_u32(self.ftype as u32);
        w.write_u32(self.mode & MODE_MASK);
        w.write_u32(self.nlink);
        w.write_u32(self.uid);
        w.write_u32(self.gid);
        w.write_u64(self.size);
        w.write_u64(self.used);
        // specdata3 (rdev): major=0, minor=0
        w.write_u32(0);
        w.write_u32(0);
        w.write_u64(fsid.0);
        w.write_u64(self.fileid);
        self.atime.encode(w);
        self.mtime.encode(w);
        self.ctime.encode(w);
    }

    /// Convert to pre-operation `wcc_attr`.
    #[must_use]
    pub const fn to_wcc_attr(&self) -> WccAttr {
        WccAttr {
            size: self.size,
            mtime: self.mtime,
            ctime: self.ctime,
        }
    }
}

/// Pre-operation attributes for weak cache consistency (`wcc_attr`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WccAttr {
    /// Pre-op byte size.
    pub size: u64,
    /// Pre-op mtime.
    pub mtime: NfsTime3,
    /// Pre-op ctime.
    pub ctime: NfsTime3,
}

impl WccAttr {
    /// Encode `wcc_attr` into XDR.
    pub fn encode(self, w: &mut XdrWriter) {
        w.write_u64(self.size);
        self.mtime.encode(w);
        self.ctime.encode(w);
    }
}

/// Weak cache consistency block (`wcc_data`) returned on every mutating RPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WccData {
    /// Exact attributes observed immediately before the mutation.
    pub before: Option<WccAttr>,
    /// Exact attributes observed immediately after the mutation.
    pub after: Option<FAttr3>,
}

impl WccData {
    /// Nothing is known about the object.
    pub const NONE: Self = Self {
        before: None,
        after: None,
    };

    /// Encode `wcc_data` (`pre_op_attr` + `post_op_attr`) into XDR.
    pub fn encode(&self, w: &mut XdrWriter, fsid: FileSystemId) {
        match self.before {
            Some(pre) => {
                w.write_bool(true);
                pre.encode(w);
            }
            None => w.write_bool(false),
        }
        encode_post_op_attr(w, fsid, self.after.as_ref());
    }
}

/// Encode `post_op_attr` (`bool` + optional `fattr3`).
pub fn encode_post_op_attr(w: &mut XdrWriter, fsid: FileSystemId, attr: Option<&FAttr3>) {
    match attr {
        Some(a) => {
            w.write_bool(true);
            a.encode(w, fsid);
        }
        None => w.write_bool(false),
    }
}

/// Makes and checks the filehandles of one server instance.
///
/// A handle cannot be forged without the key, but it is no secret: operating systems show a
/// mount's root handle to other local users. Possession of a handle grants nothing.
pub struct FileHandles {
    key: Zeroizing<[u8; blake3::KEY_LEN]>,
}

impl FileHandles {
    /// Choose a random key, so that handles of any other instance are stale.
    pub fn new() -> Result<Self> {
        Ok(Self {
            key: Zeroizing::new(random_bytes()?),
        })
    }

    /// Encode the 32-byte `nfs_fh3` of an inode.
    #[must_use]
    pub fn encode(&self, ino: u64) -> [u8; FH3_LEN] {
        assert_ne!(ino, 0);
        let mut fh = [0u8; FH3_LEN];
        let (number, tag) = fh.split_at_mut(FH3_INO_LEN);
        number.copy_from_slice(&ino.to_be_bytes());
        let mac = blake3::keyed_hash(&self.key, number);
        tag.copy_from_slice(&mac.as_bytes()[..FH3_LEN - FH3_INO_LEN]);
        fh
    }

    /// Read a `nfs_fh3` and return its inode number.
    ///
    /// The inner error is the status for a handle this instance did not make.
    pub fn decode(&self, r: &mut XdrReader<'_>) -> Result<Result<u64, NfsStat3>> {
        let raw = r.read_opaque(FH3_WIRE_BYTES_MAX)?;
        let Ok(raw) = <[u8; FH3_LEN]>::try_from(raw) else {
            return Ok(Err(NfsStat3::BadHandle));
        };
        let ino = raw
            .iter()
            .take(FH3_INO_LEN)
            .fold(0, |ino, byte| (ino << 8) | u64::from(*byte));
        if ino == 0 || !self.same_bytes(&raw, &self.encode(ino)) {
            return Ok(Err(NfsStat3::Stale));
        }
        Ok(Ok(ino))
    }

    /// Compare without revealing by the time taken where the two differ.
    #[must_use]
    pub fn same_bytes(&self, a: &[u8], b: &[u8]) -> bool {
        // `blake3::Hash` compares in constant time.
        blake3::keyed_hash(&self.key, a) == blake3::keyed_hash(&self.key, b)
    }
}

/// Encode `post_op_fh3` (`bool` + `nfs_fh3`) for an inode.
pub fn encode_post_op_fh(w: &mut XdrWriter, handles: &FileHandles, ino: u64) {
    w.write_bool(true);
    w.write_opaque(&handles.encode(ino));
}

/// Decoded `sattr3` attribute change request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SAttr3 {
    /// New POSIX mode bits.
    pub mode: Option<u32>,
    /// New owner UID.
    pub uid: Option<u32>,
    /// New owner GID.
    pub gid: Option<u32>,
    /// New file size (truncate/extend).
    pub size: Option<u64>,
    /// New atime (`None` = don't change, `Some(None)` = server time, `Some(Some(t))` = client time).
    pub atime: Option<Option<NfsTime3>>,
    /// New mtime (`None` = don't change, `Some(None)` = server time, `Some(Some(t))` = client time).
    pub mtime: Option<Option<NfsTime3>>,
}

impl SAttr3 {
    /// Whether this changes something that a snapshot contains.
    ///
    /// The access time is not in one, and macOS sets it whenever a program maps a file to read it.
    #[must_use]
    pub const fn is_edit(&self) -> bool {
        self.mode.is_some()
            || self.uid.is_some()
            || self.gid.is_some()
            || self.size.is_some()
            || self.mtime.is_some()
    }

    /// Decode `sattr3` from XDR.
    pub fn decode(r: &mut XdrReader<'_>) -> Result<Self> {
        let mode = if r.read_bool()? {
            Some(r.read_u32()?)
        } else {
            None
        };
        let uid = if r.read_bool()? {
            Some(r.read_u32()?)
        } else {
            None
        };
        let gid = if r.read_bool()? {
            Some(r.read_u32()?)
        } else {
            None
        };
        let size = if r.read_bool()? {
            Some(r.read_u64()?)
        } else {
            None
        };
        let atime = match r.read_u32()? {
            0 => None,
            1 => Some(None),
            2 => Some(Some(NfsTime3::decode(r)?)),
            other => {
                return Err(SpaceError::Serialization {
                    reason: format!("invalid sattr3 set_atime discriminant {other}"),
                })
            }
        };
        let mtime = match r.read_u32()? {
            0 => None,
            1 => Some(None),
            2 => Some(Some(NfsTime3::decode(r)?)),
            other => {
                return Err(SpaceError::Serialization {
                    reason: format!("invalid sattr3 set_mtime discriminant {other}"),
                })
            }
        };
        Ok(Self {
            mode,
            uid,
            gid,
            size,
            atime,
            mtime,
        })
    }
}

/// Decoded `createhow3` for `NFSPROC3_CREATE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateHow3 {
    /// `UNCHECKED = 0`: open or create freely.
    Unchecked(SAttr3),
    /// `GUARDED = 1`: fail with `NFS3ERR_EXIST` if name already exists.
    Guarded(SAttr3),
    /// `EXCLUSIVE = 2`: idempotent exclusive creation keyed on 8-byte `createverf3`.
    Exclusive([u8; VERF3_LEN]),
}

impl CreateHow3 {
    /// Decode `createhow3` from XDR.
    pub fn decode(r: &mut XdrReader<'_>) -> Result<Self> {
        match r.read_u32()? {
            0 => Ok(Self::Unchecked(SAttr3::decode(r)?)),
            1 => Ok(Self::Guarded(SAttr3::decode(r)?)),
            2 => {
                let raw = r.read_fixed_opaque(VERF3_LEN)?;
                let verf: [u8; VERF3_LEN] =
                    raw.try_into().map_err(|_| SpaceError::Serialization {
                        reason: "createverf3 length mismatch".into(),
                    })?;
                Ok(Self::Exclusive(verf))
            }
            other => Err(SpaceError::Serialization {
                reason: format!("invalid createhow3 mode {other}"),
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(handles: &FileHandles, raw: &[u8]) -> Result<u64, NfsStat3> {
        let mut w = XdrWriter::new();
        w.write_opaque(raw);
        let bytes = w.into_bytes();
        handles.decode(&mut XdrReader::new(&bytes)).unwrap()
    }

    #[test]
    fn a_handle_names_its_inode_and_cannot_be_changed() {
        let handles = FileHandles::new().unwrap();
        for ino in [1, 2, 16, u64::MAX] {
            let handle = handles.encode(ino);
            assert_eq!(decode(&handles, &handle), Ok(ino));
            for index in 0..FH3_LEN {
                let mut changed = handle;
                changed[index] ^= 0x01;
                assert_eq!(decode(&handles, &changed), Err(NfsStat3::Stale), "{index}");
            }
        }
        assert_eq!(decode(&handles, &[0; FH3_LEN]), Err(NfsStat3::Stale));
    }

    #[test]
    fn handles_of_another_server_or_length_are_refused() {
        let handles = FileHandles::new().unwrap();
        let foreign = FileHandles::new().unwrap().encode(1);
        assert_eq!(decode(&handles, &foreign), Err(NfsStat3::Stale));
        let mut long = handles.encode(1).to_vec();
        for len in [0, 16, FH3_LEN - 1] {
            assert_eq!(decode(&handles, &long[..len]), Err(NfsStat3::BadHandle));
        }
        long.push(0);
        assert_eq!(decode(&handles, &long), Err(NfsStat3::BadHandle));
    }
}
