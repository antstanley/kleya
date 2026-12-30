//! Directories that only their owner can read.

use crate::failure;
use kleya_core::Result;
use std::{
    fs::{self, DirBuilder},
    os::unix::fs::{DirBuilderExt as _, MetadataExt as _},
    path::Path,
};

/// Ensure `dir` exists as an owner-only (`0700`) non-symlink directory.
///
/// # Errors
///
/// Returns I/O or ownership/permission errors if `dir` is not private.
pub fn private_dir(dir: &Path) -> Result<()> {
    DirBuilder::new().mode(0o700).recursive(true).create(dir)?;
    is_private(dir)
}

/// Refuse a directory that is not there, or that is not private. Creates nothing.
pub fn is_private(dir: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    if meta.is_symlink()
        || !meta.is_dir()
        || meta.mode() & 0o077 != 0
        || meta.uid() != rustix::process::geteuid().as_raw()
    {
        return Err(failure(&format!(
            "{} must be a directory of your own user with mode 0700, and no symlink",
            dir.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt as _};

    #[test]
    fn only_a_directory_of_the_owner_alone_is_private() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("a/b");
        private_dir(&state).unwrap();
        private_dir(&state).unwrap();
        for mode in [0o710, 0o701, 0o755] {
            fs::set_permissions(&state, fs::Permissions::from_mode(mode)).unwrap();
            private_dir(&state).unwrap_err();
        }
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        let link = root.path().join("link");
        symlink(&state, &link).unwrap();
        private_dir(&link).unwrap_err();
        fs::write(root.path().join("file"), "x").unwrap();
        private_dir(&root.path().join("file")).unwrap_err();
    }
}
