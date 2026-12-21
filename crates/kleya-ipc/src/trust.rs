//! Trusted `bin_dir` executable verification for Tier 1 capability binaries
//! and Tier 2 provider/enrollment/auth plugins.

use kleya_core::{Error, Result};
use std::{
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

fn untrusted(reason: impl Into<String>) -> Error {
    Error::Io(io::Error::new(
        io::ErrorKind::PermissionDenied,
        reason.into(),
    ))
}

fn is_trusted_owner(uid: u32) -> bool {
    let euid = rustix::process::geteuid().as_raw();
    uid == euid || uid == 0
}

/// Verify that `bin_dir` is an absolute, non-symlink directory owned by the effective UID
/// or `root`, with neither group nor world write bits (`mode & 0o022 == 0`).
pub fn verify_trusted_bin_dir(bin_dir: &Path) -> Result<()> {
    if !bin_dir.is_absolute() {
        return Err(Error::ConfigInvalid {
            reason: "trusted bin_dir must be an absolute path".into(),
        });
    }
    let dir_meta = fs::symlink_metadata(bin_dir)?;
    if dir_meta.is_symlink() || !dir_meta.is_dir() {
        return Err(untrusted("trusted bin_dir must be a non-symlink directory"));
    }
    if !is_trusted_owner(dir_meta.uid()) || (dir_meta.mode() & 0o022 != 0) {
        return Err(untrusted(
            "trusted bin_dir must be owned by user or root and not group/world-writable",
        ));
    }
    Ok(())
}

/// Verify that `bin_dir` and `bin_dir/<binary_name>` satisfy Kleya's trusted binary policy:
///
/// 1. `binary_name` is a plain filename with no path separators, NULs, or `..`.
/// 2. `bin_dir` is a non-symlink directory owned by the effective UID or `root`,
///    with neither group nor world write bits (`mode & 0o022 == 0`).
/// 3. `bin_dir/<binary_name>` is a non-symlink regular executable file owned by
///    the effective UID or `root`, with `mode & 0o022 == 0` and at least one exec bit.
pub fn verify_trusted_executable(bin_dir: &Path, binary_name: &str) -> Result<PathBuf> {
    if binary_name.is_empty()
        || binary_name == "."
        || binary_name == ".."
        || binary_name.contains('/')
        || binary_name.contains('\\')
        || binary_name.contains('\0')
    {
        return Err(Error::ConfigInvalid {
            reason: "invalid plugin or capability binary name".into(),
        });
    }
    verify_trusted_bin_dir(bin_dir)?;

    let exe_path = bin_dir.join(binary_name);
    let exe_meta = fs::symlink_metadata(&exe_path)?;
    if exe_meta.is_symlink() || !exe_meta.is_file() {
        return Err(untrusted(
            "trusted executable must be a non-symlink regular file",
        ));
    }
    if !is_trusted_owner(exe_meta.uid()) || (exe_meta.mode() & 0o022 != 0) {
        return Err(untrusted(
            "trusted executable must be owned by user or root and not group/world-writable",
        ));
    }
    if exe_meta.mode() & 0o111 == 0 {
        return Err(untrusted("trusted executable lacks execute permission"));
    }

    let canon_dir = fs::canonicalize(bin_dir)?;
    let canon_exe = fs::canonicalize(&exe_path)?;
    if canon_exe.parent() != Some(canon_dir.as_path()) {
        return Err(untrusted("trusted executable escapes bin_dir"));
    }

    assert!(exe_meta.is_file() && !exe_meta.is_symlink());
    assert_eq!(exe_meta.mode() & 0o022, 0);
    Ok(exe_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn verifies_valid_executable_and_rejects_symlinks_and_writable_modes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let bin = tmp.path().join("bin");
        fs::create_dir(&bin)?;
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))?;

        let exe = bin.join("kleya-enroll-aws");
        fs::write(&exe, b"#!/bin/sh\n")?;
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))?;

        let verified = verify_trusted_executable(&bin, "kleya-enroll-aws")?;
        assert_eq!(verified, exe);

        // Reject group-writable executable
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o775))?;
        assert!(verify_trusted_executable(&bin, "kleya-enroll-aws").is_err());

        // Reject non-executable file
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o644))?;
        assert!(verify_trusted_executable(&bin, "kleya-enroll-aws").is_err());
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))?;

        // Reject symlink binary
        let link = bin.join("kleya-enroll-link");
        symlink(&exe, &link)?;
        assert!(verify_trusted_executable(&bin, "kleya-enroll-link").is_err());

        // Reject path traversal name
        assert!(verify_trusted_executable(&bin, "../bin/kleya-enroll-aws").is_err());

        // Reject group-writable bin_dir
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o775))?;
        assert!(verify_trusted_executable(&bin, "kleya-enroll-aws").is_err());
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))?;

        Ok(())
    }
}
