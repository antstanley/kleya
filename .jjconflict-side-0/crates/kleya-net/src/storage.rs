//! Owner-only `0700` state directories, bounded `O_NOFOLLOW` file reads, atomic
//! `0600` writes with `fsync`, and advisory endpoint locking.

use kleya_core::{Error, Result};
use nix::libc::{O_NOFOLLOW, O_NONBLOCK};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{ErrorKind, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::Path,
};
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

pub(crate) fn failure(reason: &'static str) -> Error {
    Error::Io(std::io::Error::other(reason))
}

pub(crate) fn invalid(reason: impl Into<String>) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}

/// Create `dir` with mode `0700` and verify it is a non-symlink directory owned by
/// the effective UID with no group or world permission bits.
pub fn private_dir(dir: &Path) -> Result<()> {
    DirBuilder::new().mode(0o700).recursive(true).create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if meta.is_symlink()
        || !meta.is_dir()
        || meta.mode() & 0o077 != 0
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(failure(
            "expected a private owner-only 0700 Kleya directory",
        ));
    }
    Ok(())
}

/// Acquire an exclusive non-blocking advisory lock at `dir/lock` (`0600`, `O_NOFOLLOW`).
pub fn lock(dir: &Path) -> Result<File> {
    private_dir(dir)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .custom_flags(O_NOFOLLOW)
        .open(dir.join("lock"))?;
    file.try_lock()
        .map_err(|_| failure("kleyad state directory is busy"))?;
    Ok(file)
}

/// Open a regular non-symlink file of at most `max` bytes and return it with its length.
pub fn open_bounded(path: &Path, max: u64) -> Result<(File, u64)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > max {
        return Err(invalid("expected a bounded regular file"));
    }
    Ok((file, meta.len()))
}

/// Read at most `max` bytes from a regular non-symlink file.
pub fn read_bounded(path: &Path, max: usize) -> Result<Vec<u8>> {
    let (file, _) = open_bounded(path, max as u64)?;
    let mut bytes = Vec::new();
    file.take(max as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max {
        return Err(invalid("file exceeded size limit"));
    }
    Ok(bytes)
}

/// Read an optional bounded regular file, returning `Ok(None)` if absent.
pub fn read_optional(path: &Path, max: usize) -> Result<Option<Vec<u8>>> {
    match read_bounded(path, max) {
        Ok(data) => Ok(Some(data)),
        Err(Error::Io(e)) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Read an optional 32-byte private key seed directly from an `O_NOFOLLOW` descriptor,
/// verifying `fstat` (`is_file`, `0600`, `nlink == 1`, `uid`, `len == 32`) before reading
/// into [`Zeroizing`] memory (eliminating `open`-to-`lstat` TOCTOU and intermediate `Vec` copies).
pub fn read_secret_32(
    path: &Path,
    allow_root_readonly: bool,
) -> Result<Option<Zeroizing<[u8; 32]>>> {
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let meta = file.metadata()?;
    let user = rustix::process::geteuid();
    let owner_ok = meta.uid() == user.as_raw() || (allow_root_readonly && user.is_root());
    if !meta.is_file() || (meta.mode() & 0o077 != 0) || !owner_ok || meta.nlink() != 1 {
        return Err(failure(
            "insecure host identity key permissions or link count",
        ));
    }
    if meta.len() != 32 {
        return Err(failure("invalid 32-byte host identity seed"));
    }
    let mut seed = Zeroizing::new([0u8; 32]);
    file.read_exact(&mut *seed)
        .map_err(|_| failure("invalid 32-byte host identity seed"))?;
    let mut extra = [0u8; 1];
    if file.read(&mut extra)? != 0 {
        return Err(failure("invalid 32-byte host identity seed"));
    }
    Ok(Some(seed))
}

/// Atomically write `data` to `path` with mode `0600`, syncing both file and parent directory.
pub fn atomic_write(path: &Path, data: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| invalid("missing parent directory"))?;
    let mut temp = NamedTempFile::new_in(dir)?;
    fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o600))?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    File::open(dir)?.sync_all()?;
    Ok(())
}
