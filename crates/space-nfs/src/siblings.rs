//! Which small files of a directory are fetched before they are read.
//!
//! Tools that read one file of a directory often read many. The first read that has to wait for a
//! source has some of the next files fetched, in the order of their names, and the rest follows
//! for as long as files of the directory are read.

use crate::{storage::StoredInode, EncryptedLocalStore};
use space_core::{
    limits::{
        CHUNK_MAX_BYTES, PREFETCH_DIRECTORIES_MAX, PREFETCH_MAX_BYTES, PREFETCH_MAX_FILES,
        PREFETCH_SCAN_ENTRIES_MAX, PREFETCH_WINDOW_FILES_MAX,
    },
    model::{Blake3Digest, InodePayload},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound::{Excluded, Included, Unbounded},
    sync::{Mutex, MutexGuard, PoisonError},
};

/// How far the files of one directory have been fetched.
#[derive(Debug, Default)]
struct Walk {
    /// Name of the entry that was looked at last.
    after: String,
    /// Entries that were not looked at. `None` before the first batch.
    left: Option<usize>,
    /// Whether the next batch is being chosen.
    is_choosing: bool,
    /// Files in the last batch.
    batch: usize,
    /// Files that were fetched and have not been read since.
    unread: BTreeSet<u64>,
    /// Fetched files that were read since the last batch.
    hits: usize,
    /// Files that a read had to wait for since then, because they had not been fetched.
    misses: BTreeSet<u64>,
    /// Greater for a later use.
    used: u64,
}

/// Where the next batch of a directory begins, and how many files it may have.
#[derive(Debug, PartialEq, Eq)]
struct Next {
    after: String,
    left: Option<usize>,
    files: usize,
}

/// Files to fetch, and what was looked at to find them.
#[derive(Debug, Default)]
struct Batch {
    files: Vec<(u64, Blake3Digest)>,
    after: String,
    left: usize,
}

impl Walk {
    fn new(name: &str) -> Self {
        Self {
            after: name.to_owned(),
            ..Self::default()
        }
    }

    /// Note a read of the file `ino`. Returns whether that says anything about the directory: that
    /// it had to wait, or that it did not have to because the file was fetched before.
    fn note(&mut self, ino: u64, is_cold: bool) -> bool {
        if self.unread.remove(&ino) {
            self.hits += 1;
            return true;
        }
        is_cold && self.misses.insert(ino)
    }

    /// Most files for the next batch, or `None` if too few were read since the last one.
    fn window(&self) -> Option<usize> {
        let reads = match self.left {
            None => return Some(PREFETCH_MAX_FILES),
            // Every file was looked at. A new round takes as much as half of a first batch.
            Some(0) => {
                let is_worth_it = self.misses.len() >= PREFETCH_MAX_FILES.div_ceil(2);
                return is_worth_it.then_some(PREFETCH_MAX_FILES);
            }
            Some(_) => self.hits + self.misses.len(),
        };
        let enough = self.batch.div_ceil(2);
        let window = if self.hits >= enough {
            (self.batch * 2).clamp(PREFETCH_MAX_FILES, PREFETCH_WINDOW_FILES_MAX)
        } else {
            PREFETCH_MAX_FILES
        };
        (reads >= enough).then_some(window)
    }

    fn queued(&mut self, batch: &Batch) {
        assert!(batch.files.len() <= PREFETCH_WINDOW_FILES_MAX);
        if self.unread.len() > PREFETCH_WINDOW_FILES_MAX {
            // Nobody has read them for a while.
            self.unread.clear();
        }
        self.unread.extend(batch.files.iter().map(|(ino, _)| *ino));
        self.after.clone_from(&batch.after);
        self.left = Some(batch.left);
        self.batch = batch.files.len();
        self.hits = 0;
        self.misses.clear();
        self.is_choosing = false;
    }
}

#[derive(Default)]
struct Walks {
    by_directory: BTreeMap<u64, Walk>,
    uses: u64,
}

/// The walks through the directories whose files were read last.
#[derive(Default)]
pub(crate) struct Siblings(Mutex<Walks>);

impl Siblings {
    /// Note that the file `ino`, which is called `name` in `directory`, was read, and whether the
    /// read had to wait for a source. Returns the chunks to fetch now.
    pub(crate) fn note(
        &self,
        store: &EncryptedLocalStore,
        (directory, name): (u64, &str),
        ino: u64,
        is_cold: bool,
    ) -> Vec<Blake3Digest> {
        if store.is_cache_failing() {
            return Vec::new();
        }
        let Some(next) = self.next(directory, name, ino, is_cold) else {
            return Vec::new();
        };
        let batch = choose(store, directory, ino, next);
        if let Some(walk) = self.walks().by_directory.get_mut(&directory) {
            walk.queued(&batch);
        }
        batch.files.into_iter().map(|(_, digest)| digest).collect()
    }

    /// Begin with `directory` again at the next cold read, because this one has failed.
    pub(crate) fn forget(&self, directory: u64) {
        self.walks().by_directory.remove(&directory);
    }

    fn walks(&self) -> MutexGuard<'_, Walks> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn next(&self, directory: u64, name: &str, ino: u64, is_cold: bool) -> Option<Next> {
        let mut walks = self.walks();
        walks.uses += 1;
        let used = walks.uses;
        if !walks.by_directory.contains_key(&directory) {
            if !is_cold {
                return None;
            }
            walks.make_room();
            walks.by_directory.insert(directory, Walk::new(name));
        }
        let walk = walks.by_directory.get_mut(&directory)?;
        walk.used = used;
        if !walk.note(ino, is_cold) || walk.is_choosing {
            return None;
        }
        let files = walk.window()?;
        walk.is_choosing = true;
        Some(Next {
            after: walk.after.clone(),
            left: walk.left.filter(|left| *left > 0),
            files,
        })
    }
}

impl Walks {
    /// Forget the directory that was not used for longest if there are too many.
    fn make_room(&mut self) {
        if self.by_directory.len() >= PREFETCH_DIRECTORIES_MAX {
            let oldest = self.by_directory.iter().min_by_key(|(_, at)| at.used);
            if let Some(oldest) = oldest.map(|(directory, _)| *directory) {
                self.by_directory.remove(&oldest);
            }
        }
        assert!(self.by_directory.len() < PREFETCH_DIRECTORIES_MAX);
    }
}

/// Choose the files behind `next.after`, and go on with the first name after the last one.
fn choose(store: &EncryptedLocalStore, directory: u64, read: u64, next: Next) -> Batch {
    let Next { after, left, files } = next;
    let entries = store.get_dirents(directory).unwrap_or_default();
    let mut batch = Batch {
        left: left.unwrap_or(entries.len()).min(entries.len()),
        after,
        ..Batch::default()
    };
    let start = batch.after.clone();
    let behind = entries.range::<str, _>((Excluded(start.as_str()), Unbounded));
    let before = entries.range::<str, _>((Unbounded, Included(start.as_str())));
    let mut bytes = 0;
    let in_order = behind.chain(before).take(batch.left);
    for (name, ino) in in_order.take(PREFETCH_SCAN_ENTRIES_MAX) {
        let inode = store.get_inode(*ino).ok().flatten();
        let wanted = inode.filter(|_| *ino != read);
        if let Some((digest, size)) = wanted.and_then(|inode| missing_chunk(store, &inode)) {
            if batch.files.len() == files || bytes + size > PREFETCH_MAX_BYTES {
                break;
            }
            bytes += size;
            batch.files.push((*ino, digest));
        }
        batch.left -= 1;
        batch.after.clone_from(name);
    }
    assert!(batch.files.len() <= files && bytes <= PREFETCH_MAX_BYTES);
    batch
}

/// The only chunk of a file, and its size, if it would have to be fetched for a read.
fn missing_chunk(
    store: &EncryptedLocalStore,
    inode: &StoredInode,
) -> Option<(Blake3Digest, usize)> {
    let Some(InodePayload::SingleChunk { blake3 }) = &inode.remote_payload else {
        return None;
    };
    let is_missing = !inode.has_extents && !store.has_cached_chunk(blake3);
    let size = usize::try_from(inode.size).unwrap_or(CHUNK_MAX_BYTES);
    is_missing.then_some((*blake3, size.min(CHUNK_MAX_BYTES)))
}

#[cfg(test)]
mod tests;
