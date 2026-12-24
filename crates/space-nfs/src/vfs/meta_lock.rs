//! The lock that orders the changes of the file system.

use crate::EncryptedLocalStore;
use std::sync::{Arc, LockResult, Mutex, MutexGuard, TryLockError};

/// Serializes metadata mutations so `wcc_data` pre/post snapshots are exact. It is taken after the
/// lock of an inode and never held across an await.
///
/// Its holder begins and commits a transaction, for which it may have to wait for the disk.
/// Whoever waits for the lock then does not hold up the other tasks of its thread.
pub(super) struct MetaLock {
    lock: Mutex<()>,
    store: Arc<EncryptedLocalStore>,
}

impl MetaLock {
    pub(super) fn new(store: &Arc<EncryptedLocalStore>) -> Self {
        Self {
            lock: Mutex::new(()),
            store: Arc::clone(store),
        }
    }

    pub(super) fn lock(&self) -> LockResult<MutexGuard<'_, ()>> {
        match self.lock.try_lock() {
            Ok(guard) => Ok(guard),
            Err(TryLockError::Poisoned(poisoned)) => Err(poisoned),
            Err(TryLockError::WouldBlock) => self.store.wait_for_change(|| self.lock.lock()),
        }
    }
}
