//! Directories on a real disk, in which tests of local copies work, and Git in them.

use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

/// Deletes itself, also with directories in it that nobody may write to, as those of a copy.
pub struct DiskDir(tempfile::TempDir);

impl DiskDir {
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for DiskDir {
    fn drop(&mut self) {
        let chmod = Command::new("chmod")
            .args(["-R", "u+rwx"])
            .arg(self.path())
            .status();
        // A test may have failed already, so nothing here may panic.
        drop(chmod);
    }
}

/// A directory on a disk, because `/tmp` can be in memory, where no copy is made.
/// `KLEYA_COPY_TEST_DIR` names one on another file system.
pub fn disk_dir() -> DiskDir {
    let other = std::env::var_os("KLEYA_COPY_TEST_DIR").map(PathBuf::from);
    let dir = other.unwrap_or_else(|| env!("CARGO_TARGET_TMPDIR").into());
    DiskDir(tempfile::tempdir_in(dir).unwrap())
}

/// Git without the configuration of whoever runs the test.
pub fn git_in(dir: &Path, args: &[&str]) -> Output {
    let identity = [
        ("GIT_AUTHOR_NAME", "Test"),
        ("GIT_AUTHOR_EMAIL", "test@example.com"),
        ("GIT_COMMITTER_NAME", "Test"),
        ("GIT_COMMITTER_EMAIL", "test@example.com"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
    ];
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .envs(identity)
        .output()
        .unwrap()
}
