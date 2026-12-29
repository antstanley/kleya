//! A file that keeps space for removing files when something else has filled the volume.
//!
//! Removing a file changes the local database, which needs room on the volume first. A program
//! outside the Space can take all of it. This file is then deleted to make that room, and is
//! written again once there is enough.

use space_core::{crypto::random_bytes, Result};
use std::{
    fs::{self, File},
    io::{ErrorKind, Write},
    path::PathBuf,
    sync::{Mutex, MutexGuard, PoisonError},
};
use tracing::warn;

/// Bytes that are written at once.
const STEP_BYTES: usize = 1024 * 1024;

/// The file, or its place.
pub(crate) struct Reserve {
    path: PathBuf,
    bytes: u64,
    is_held: Mutex<bool>,
}

impl Reserve {
    /// Start without the file, which makes room for opening the store on a full volume.
    pub(crate) fn released(path: PathBuf, bytes: u64) -> Self {
        remove(&path);
        Self {
            path,
            bytes,
            is_held: Mutex::new(false),
        }
    }

    fn is_held(&self) -> MutexGuard<'_, bool> {
        self.is_held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Space that has to stay free until the file is there again, in bytes.
    pub(crate) fn missing_bytes(&self) -> u64 {
        if *self.is_held() {
            0
        } else {
            self.bytes
        }
    }

    /// Give the space of the file to the caller. Returns how much that is.
    pub(crate) fn release(&self) -> u64 {
        let mut is_held = self.is_held();
        if !std::mem::take(&mut *is_held) {
            return 0;
        }
        remove(&self.path);
        self.bytes
    }

    /// Write the file if it is missing and `has_room` for it, unless `is_stopping` meanwhile.
    pub(crate) fn restore(
        &self,
        has_room: impl FnOnce(u64) -> bool,
        is_stopping: impl Fn() -> bool,
    ) {
        let mut is_held = self.is_held();
        if *is_held || self.bytes == 0 || !has_room(self.bytes) {
            return;
        }
        match self.write(is_stopping) {
            Ok(true) => *is_held = true,
            Ok(false) => remove(&self.path),
            Err(err) => {
                remove(&self.path);
                warn!(error = %err, "no space is kept for removing files on a full disk");
            }
        }
    }

    /// Returns whether the file is complete. Its content is random, so that no file system can
    /// store it in less space.
    fn write(&self, is_stopping: impl Fn() -> bool) -> Result<bool> {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = File::options();
        options.write(true).create(true).truncate(true).mode(0o600);
        let mut file = options.open(&self.path)?;
        let mut content = blake3::Hasher::new_keyed(&random_bytes()?).finalize_xof();
        let mut block = vec![0; STEP_BYTES];
        let mut left = usize::try_from(self.bytes).unwrap_or(usize::MAX);
        while left > 0 {
            if is_stopping() {
                return Ok(false);
            }
            let block = &mut block[..left.min(STEP_BYTES)];
            content.fill(block);
            file.write_all(block)?;
            left -= block.len();
        }
        assert_eq!(file.metadata()?.len(), self.bytes);
        Ok(true)
    }
}

fn remove(path: &PathBuf) {
    if let Err(err) = fs::remove_file(path) {
        if err.kind() != ErrorKind::NotFound {
            warn!(path = %path.display(), error = %err, "the reserved space was not released");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_is_there_unless_its_space_was_given_away() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reserve");
        // One that an earlier run has left makes room.
        fs::write(&path, b"old").unwrap();
        for bytes in [1, STEP_BYTES as u64, STEP_BYTES as u64 + 1] {
            let reserve = Reserve::released(path.clone(), bytes);
            assert!(!path.exists());
            assert_eq!((reserve.missing_bytes(), reserve.release()), (bytes, 0));
            let refuse = |needed| {
                assert_eq!(needed, bytes);
                false
            };
            reserve.restore(refuse, || false);
            assert!(!path.exists());
            reserve.restore(|_| true, || true);
            assert!(!path.exists());
            assert_eq!(reserve.missing_bytes(), bytes);
            reserve.restore(|_| true, || false);
            assert_eq!(path.metadata().unwrap().len(), bytes);
            assert_eq!(reserve.missing_bytes(), 0);
            reserve.restore(|_| panic!("the file is there"), || false);
            assert_eq!(reserve.release(), bytes);
            assert!(!path.exists());
            assert_eq!((reserve.missing_bytes(), reserve.release()), (bytes, 0));
        }
    }

    #[test]
    fn a_file_that_cannot_be_written_is_tried_again() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("store");
        let reserve = Reserve::released(parent.join("reserve"), 10);
        reserve.restore(|_| true, || false);
        assert_eq!((reserve.missing_bytes(), reserve.release()), (10, 0));
        fs::create_dir(&parent).unwrap();
        reserve.restore(|_| true, || false);
        assert_eq!(reserve.missing_bytes(), 0);
    }
}
