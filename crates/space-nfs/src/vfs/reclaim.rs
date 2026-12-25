//! Local extents of files that are flushed, and when they are given up.
//!
//! A file whose content a confirmed snapshot contains needs no extents here. They are kept for a
//! while, because a file that was changed is likely to be changed or read again. After that, or
//! when the volume is full, the file becomes a remote one, whose content is read from the cache or
//! the bucket.
//!
//! That is only safe for chunks that the bucket keeps for this host, which are the ones in the
//! carry sets of the workspaces that it holds and of the shared slices. Whoever takes a chunk out
//! of them looks for the files that need it. Both happen under one lock, so no file becomes remote
//! in between.

use super::SpaceVfs;
use crate::{
    cache::ChunkOrigin,
    inode_locks::ExclusiveInodeLock,
    limits::{FLUSHED_BATCH_FILES, RECLAIM_BATCH_FILES, RECLAIM_SCAN_FILES_MAX},
    storage::{Room, StoredInode},
};
use space_core::{
    limits::RECLAIM_QUIET_SECONDS,
    model::{Blake3Digest, ChunkRef, InodePayload, SharedSlice, WorkspaceName},
    Result,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};
use tracing::{debug, warn};

const QUIET_NS: u64 = RECLAIM_QUIET_SECONDS * 1_000_000_000;

/// Whose snapshot makes the bucket keep chunks for this host.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Carrier {
    /// A workspace that this host holds.
    Workspace(WorkspaceName),
    /// A slice that all hosts share.
    Slice(SharedSlice),
}

impl From<&WorkspaceName> for Carrier {
    fn from(workspace: &WorkspaceName) -> Self {
        Self::Workspace(workspace.clone())
    }
}

impl From<SharedSlice> for Carrier {
    fn from(slice: SharedSlice) -> Self {
        Self::Slice(slice)
    }
}

/// Digests that the bucket keeps for this host.
type CarrySets = BTreeMap<Carrier, Arc<BTreeSet<Blake3Digest>>>;

#[derive(Default)]
pub(super) struct Reclaim {
    /// Comes after the locks of inodes and before the metadata lock.
    carried: Mutex<CarrySets>,
    /// Files with extents that may be given up, and the change time that their wait is counted
    /// from. A file that was changed or deleted since stays until it is looked at.
    flushed: Mutex<BTreeMap<u64, u64>>,
}

impl Reclaim {
    fn carried(&self) -> MutexGuard<'_, CarrySets> {
        self.carried.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn flushed(&self) -> MutexGuard<'_, BTreeMap<u64, u64>> {
        self.flushed.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Know these files, and forget all others.
    pub(super) fn replace_flushed(&self, files: BTreeMap<u64, u64>) {
        *self.flushed() = files;
    }

    /// Files that wait since `until_ns` or longer, the longest first.
    fn oldest(&self, until_ns: u64) -> Vec<u64> {
        let flushed = self.flushed();
        let due = flushed.iter().filter(|(_, since)| **since <= until_ns);
        let mut due: Vec<(u64, u64)> = due.map(|(ino, since)| (*since, *ino)).collect();
        due.sort_unstable();
        due.into_iter().map(|(_, ino)| ino).collect()
    }
}

/// A file whose content a snapshot contains.
#[derive(Debug, Clone)]
pub struct FlushedFile {
    /// Its inode number.
    pub ino: u64,
    /// When the content was last changed that the snapshot contains.
    pub content_ns: u64,
    /// How the snapshot stores it.
    pub payload: InodePayload,
    /// Its chunks, if it has more than one.
    pub manifest: Option<Arc<Vec<ChunkRef>>>,
}

/// What a look at files with extents has given up.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reclaimed {
    /// Number of files.
    pub files: usize,
    /// Their total size.
    pub bytes: u64,
}

impl SpaceVfs {
    /// Note that the bucket keeps `chunks` for this host: as long as it holds the workspace, or
    /// as long as the root of the slice names a snapshot with them.
    pub fn carry_chunks(&self, carrier: impl Into<Carrier>, chunks: Arc<BTreeSet<Blake3Digest>>) {
        self.reclaim.carried().insert(carrier.into(), chunks);
    }

    /// The chunks that `of` carries, if any were noted.
    pub fn carried_by(&self, of: impl Into<Carrier>) -> Option<Arc<BTreeSet<Blake3Digest>>> {
        self.reclaim.carried().get(&of.into()).cloned()
    }

    /// Whether the bucket is known to keep chunks for this host because it holds `workspace`.
    pub fn is_carrying(&self, workspace: &WorkspaceName) -> bool {
        self.reclaim.carried().contains_key(&workspace.into())
    }

    /// Note that of the chunks that `of` has carried, which are `before`, the bucket is
    /// about to keep only those in `kept`, or none. Returns the ones that nothing keeps then. A
    /// file that needs one of them has to store its content first.
    pub fn stop_carrying(
        &self,
        of: impl Into<Carrier>,
        before: &BTreeSet<Blake3Digest>,
        kept: Option<Arc<BTreeSet<Blake3Digest>>>,
    ) -> BTreeSet<Blake3Digest> {
        let mut carried = self.reclaim.carried();
        let of = of.into();
        carried.remove(&of);
        carried.extend(kept.map(|kept| (of, kept)));
        let leaves = |chunk: &&Blake3Digest| !carried.values().any(|set| set.contains(*chunk));
        before.iter().filter(leaves).copied().collect()
    }

    /// Note how a confirmed snapshot stores the content of these files. A file that was changed
    /// since is left alone.
    pub fn record_flushed(&self, files: &[FlushedFile]) -> Result<()> {
        for batch in files.chunks(FLUSHED_BATCH_FILES) {
            let mut recorded = Vec::with_capacity(batch.len());
            {
                let _guard = self.no_mutation()?;
                let mut tx = self.store.begin(Room::Reserve)?;
                for file in batch {
                    let inode = tx.inode(file.ino)?;
                    let same = |inode: &StoredInode| {
                        inode.has_extents && inode.content_ns == file.content_ns
                    };
                    let Some(mut inode) = inode.filter(same) else {
                        continue;
                    };
                    inode.remote_payload = Some(file.payload.clone());
                    inode.remote_manifest.clone_from(&file.manifest);
                    tx.put_inode(&inode)?;
                    recorded.push((inode.ino, inode.ctime_ns));
                }
                // If this is lost, the files are stored once more. Programs do not wait for it.
                tx.commit_unsynced()?;
            }
            crate::crash_point();
            self.reclaim.flushed().extend(recorded);
        }
        Ok(())
    }

    /// Give up the extents of every flushed file that has not changed for
    /// `RECLAIM_QUIET_SECONDS` at `now_ns`. Its chunks go into the cache, where they can be
    /// evicted. `stop` is asked before each step.
    pub fn reclaim_quiet(&self, now_ns: u64, stop: impl Fn() -> bool) -> Result<Reclaimed> {
        let mut total = Reclaimed::default();
        let Some(until_ns) = now_ns.checked_sub(QUIET_NS) else {
            return Ok(total);
        };
        for batch in self.reclaim.oldest(until_ns).chunks(RECLAIM_BATCH_FILES) {
            let mut ready = Vec::with_capacity(batch.len());
            for ino in batch {
                if stop() {
                    return Ok(total);
                }
                match self.cache_content(*ino, until_ns) {
                    Ok(()) => ready.push(*ino),
                    Err(error) if self.store.is_locked() => return Err(error),
                    Err(error) => {
                        warn!(ino, %error, "a flushed file keeps its extents");
                        self.reclaim.flushed().insert(*ino, now_ns);
                    }
                }
            }
            let given_up = self.give_up_extents(&ready, until_ns)?;
            total.files += given_up.files;
            total.bytes += given_up.bytes;
        }
        if total.files > 0 {
            debug!(
                files = total.files,
                bytes = total.bytes,
                "gave up local extents"
            );
        }
        Ok(total)
    }

    /// Make space on a full volume, so that a file can grow by `bytes`: give up the extents of
    /// flushed files without waiting, and then what is kept for snapshots under way. `writing` is
    /// the file that the space is for. Returns whether that has made any.
    pub(super) fn reclaim_at_once(&self, bytes: u64, writing: Option<u64>) -> bool {
        let had_replaced = self.store.free_replaced();
        if had_replaced && self.store.missing_space(bytes) == 0 {
            return true;
        }
        // More than `bytes`, because the store keeps some space free for itself. A volume may
        // report freed space only later, so what is freed is counted.
        let (mut freed, missing) = (0, self.store.missing_space(bytes).max(1));
        let mut files = self.reclaim.oldest(u64::MAX);
        files.retain(|ino| Some(*ino) != writing);
        files.truncate(RECLAIM_SCAN_FILES_MAX);
        for batch in files.chunks(RECLAIM_BATCH_FILES) {
            if freed >= missing {
                break;
            }
            match self.give_up_extents(batch, u64::MAX) {
                Ok(given_up) => freed += given_up.bytes,
                Err(error) => {
                    debug!(%error, "no space was made");
                    break;
                }
            }
        }
        self.store.free_replaced();
        // A snapshot that does not know yet which files it needs has kept what was given up.
        let is_kept = self.store.pinned_extents() > 0 && self.store.missing_space(bytes) > 0;
        (freed >= missing && !is_kept) || self.store.give_up_pinned() || freed > 0 || had_replaced
    }

    /// Copy the content of a file that waits since `until_ns` into the cache.
    fn cache_content(&self, ino: u64, until_ns: u64) -> Result<()> {
        let is_due = |inode: &StoredInode| inode.is_flushed() && inode.ctime_ns <= until_ns;
        let view = self.store.view()?;
        let Some(inode) = view.inode(ino)?.filter(is_due) else {
            return Ok(());
        };
        let extents = view.extents(ino)?;
        drop(view);
        let mut offset = 0;
        for (digest, len) in inode.stored_chunks() {
            if !self.store.has_cached_chunk(&digest) {
                let len = usize::try_from(len).unwrap_or(usize::MAX);
                let Some(content) = self.store.read_extents(ino, &extents, offset, len)? else {
                    return Ok(());
                };
                // Fails if the file is damaged, which then must not be given up.
                self.store
                    .put_cached_chunk(&digest, &content, ChunkOrigin::Read)?;
            }
            offset += len;
        }
        Ok(())
    }

    /// Make those of `files` remote that are flushed, have not changed after `until_ns` and can
    /// be read from elsewhere. One that is in use stays for the next time.
    fn give_up_extents(&self, files: &[u64], until_ns: u64) -> Result<Reclaimed> {
        assert!(files.len() <= RECLAIM_BATCH_FILES);
        let locks = files
            .iter()
            .filter_map(|ino| self.inode_locks.try_exclusive(*ino));
        let locks: Vec<ExclusiveInodeLock> = locks.collect();
        let carried = self.reclaim.carried();
        let _guard = self.no_mutation()?;
        let mut tx = self.store.begin(Room::Reserve)?;
        let mut done = Reclaimed::default();
        let (mut gone, mut later) = (Vec::new(), Vec::new());
        for lock in &locks {
            let ino = lock.ino();
            let Some(mut inode) = tx.inode(ino)?.filter(StoredInode::is_flushed) else {
                gone.push(ino);
                continue;
            };
            if inode.ctime_ns > until_ns {
                later.push((ino, inode.ctime_ns));
                continue;
            }
            let is_kept = |chunk: &Blake3Digest| {
                carried.values().any(|set| set.contains(chunk)) && self.flights.can_find(chunk)
            };
            if !inode.stored_chunks().all(|(chunk, _)| is_kept(&chunk)) {
                // As if it had been changed now, so that it is not looked at all the time.
                later.push((ino, self.store.next_monotonic_ns()));
                continue;
            }
            inode.has_extents = false;
            tx.put_inode(&inode)?;
            tx.truncate_extents(ino, 0)?;
            done.files += 1;
            done.bytes = done.bytes.saturating_add(inode.size);
            gone.push(ino);
        }
        // The extents stay until this is durable, and programs do not wait for that.
        tx.commit_unsynced()?;
        let mut flushed = self.reclaim.flushed();
        for ino in gone {
            flushed.remove(&ino);
        }
        flushed.extend(later);
        Ok(done)
    }
}

#[cfg(test)]
mod tests;
