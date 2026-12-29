//! A home directory for a host that runs `kleya space exec`.

use std::{ops::Deref, process::Command};
use tempfile::TempDir;

/// A directory in `/tmp`, since the path of a socket has to be short. It is deleted with the
/// settings for `jj`, in whose directory only `kleya` can write.
pub struct OpenHome(TempDir);

impl OpenHome {
    pub fn new() -> Self {
        Self(tempfile::tempdir_in("/tmp").unwrap())
    }
}

impl Deref for OpenHome {
    type Target = TempDir;

    fn deref(&self) -> &TempDir {
        &self.0
    }
}

impl Drop for OpenHome {
    fn drop(&mut self) {
        let settings = self.0.path().join("run/jj");
        if settings.exists() {
            let mut chmod = Command::new("chmod");
            drop(chmod.args(["-R", "u+w"]).arg(settings).status());
        }
    }
}
