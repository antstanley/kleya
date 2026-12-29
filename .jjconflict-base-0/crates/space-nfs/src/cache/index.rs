//! Sizes and access order of the cached chunks, in memory.

use space_core::{limits::PREFETCH_PROTECT_SECONDS, model::Blake3Digest};
use std::collections::HashMap;

/// Why a chunk was fetched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChunkOrigin {
    /// Something needed it.
    Read,
    /// It may be needed soon. It counts as unread until it is first used.
    Prefetch,
}

/// What the index knows of one chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CachedChunk {
    pub(crate) digest: Blake3Digest,
    /// Size of its file.
    pub(crate) bytes: u32,
    /// Place in the access order. A later use has a greater number.
    pub(crate) used_seq: u64,
    /// Whether it was prefetched and has not been used since.
    pub(crate) unread: bool,
}

/// Position of a slot, or [`NONE`].
type Place = u32;
const NONE: Place = Place::MAX;

/// One chunk and its neighbours in the list that it belongs to.
struct Slot {
    chunk: CachedChunk,
    /// Seconds from the start of the cache until it was added.
    added: u32,
    older: Place,
    newer: Place,
}

/// Ends of a list of slots, which is ordered by `used_seq`.
struct List {
    oldest: Place,
    newest: Place,
}

/// Chunks by digest, and in two lists: those in use, and prefetched ones that are still unread.
///
/// Each operation but [`CacheIndex::changed_since`] takes the same time whatever the number of
/// chunks. A chunk takes about 120 bytes.
pub(crate) struct CacheIndex {
    places: HashMap<Blake3Digest, Place>,
    slots: Vec<Slot>,
    /// Places of removed chunks, to be used again.
    vacant: Vec<Place>,
    used: List,
    unread: List,
    bytes: u64,
    last_seq: u64,
}

impl List {
    const EMPTY: Self = Self {
        oldest: NONE,
        newest: NONE,
    };
}

impl CacheIndex {
    pub(crate) fn with_capacity(chunks: usize) -> Self {
        Self {
            places: HashMap::with_capacity(chunks),
            slots: Vec::with_capacity(chunks),
            vacant: Vec::new(),
            used: List::EMPTY,
            unread: List::EMPTY,
            bytes: 0,
            last_seq: 0,
        }
    }

    /// Total size of all chunks.
    pub(crate) const fn bytes(&self) -> u64 {
        self.bytes
    }

    pub(crate) fn len(&self) -> usize {
        self.places.len()
    }

    pub(crate) fn contains(&self, digest: &Blake3Digest) -> bool {
        self.places.contains_key(digest)
    }

    /// Number of the latest change to the access order.
    pub(crate) const fn last_seq(&self) -> u64 {
        self.last_seq
    }

    /// Add a chunk as the latest one, `now` seconds after the start of the cache. A chunk that is
    /// there already is replaced.
    pub(crate) fn insert(
        &mut self,
        digest: Blake3Digest,
        bytes: u32,
        origin: ChunkOrigin,
        now: u32,
    ) {
        self.last_seq += 1;
        let chunk = CachedChunk {
            digest,
            bytes,
            used_seq: self.last_seq,
            unread: origin == ChunkOrigin::Prefetch,
        };
        self.restore(chunk, now);
    }

    /// Add a chunk with the access order that it had. Chunks have to come in that order.
    pub(crate) fn restore(&mut self, chunk: CachedChunk, now: u32) {
        self.remove(&chunk.digest);
        self.last_seq = self.last_seq.max(chunk.used_seq);
        let slot = Slot {
            chunk,
            added: now,
            older: NONE,
            newer: NONE,
        };
        let place = if let Some(place) = self.vacant.pop() {
            self.slots[place as usize] = slot;
            place
        } else {
            let place = Place::try_from(self.slots.len()).unwrap_or(NONE);
            assert_ne!(place, NONE, "the cache has too many chunks");
            self.slots.push(slot);
            place
        };
        self.places.insert(chunk.digest, place);
        self.bytes += u64::from(chunk.bytes);
        self.append(place);
    }

    /// Note a use of a chunk, which is no longer unread then.
    pub(crate) fn touch(&mut self, digest: &Blake3Digest) {
        let Some(&place) = self.places.get(digest) else {
            return;
        };
        self.unlink(place);
        self.last_seq += 1;
        let chunk = &mut self.slots[place as usize].chunk;
        chunk.used_seq = self.last_seq;
        chunk.unread = false;
        self.append(place);
    }

    pub(crate) fn remove(&mut self, digest: &Blake3Digest) -> Option<CachedChunk> {
        let place = self.places.remove(digest)?;
        self.unlink(place);
        self.vacant.push(place);
        let chunk = self.slots[place as usize].chunk;
        assert!(self.bytes >= u64::from(chunk.bytes));
        self.bytes -= u64::from(chunk.bytes);
        Some(chunk)
    }

    /// Remove the chunk that can best be spared: the oldest unread one if it is no longer
    /// protected, or else the one that was not used for the longest time.
    pub(crate) fn evict(&mut self, now: u32) -> Option<CachedChunk> {
        let unread = self.slots.get(self.unread.oldest as usize);
        let used = self.slots.get(self.used.oldest as usize);
        let victim = match (unread, used) {
            (Some(unread), Some(used)) => {
                let age = u64::from(now.saturating_sub(unread.added));
                let first =
                    age >= PREFETCH_PROTECT_SECONDS || unread.chunk.used_seq < used.chunk.used_seq;
                if first {
                    unread
                } else {
                    used
                }
            }
            (only, None) | (None, only) => only?,
        };
        let digest = victim.chunk.digest;
        self.remove(&digest)
    }

    /// Chunks that were added or used after `seq`.
    pub(crate) fn changed_since(&self, seq: u64) -> Vec<CachedChunk> {
        let mut changed = Vec::new();
        for list in [&self.used, &self.unread] {
            let mut place = list.newest;
            while let Some(slot) = self.slots.get(place as usize) {
                if slot.chunk.used_seq <= seq {
                    break;
                }
                changed.push(slot.chunk);
                place = slot.older;
            }
        }
        changed
    }

    fn list(&mut self, unread: bool) -> &mut List {
        if unread {
            &mut self.unread
        } else {
            &mut self.used
        }
    }

    /// Make a slot the newest of its list.
    fn append(&mut self, place: Place) {
        let chunk = self.slots[place as usize].chunk;
        let list = self.list(chunk.unread);
        let previous = std::mem::replace(&mut list.newest, place);
        if previous == NONE {
            list.oldest = place;
        } else {
            let previous = &mut self.slots[previous as usize];
            assert!(previous.chunk.used_seq < chunk.used_seq);
            previous.newer = place;
        }
        let slot = &mut self.slots[place as usize];
        slot.older = previous;
        slot.newer = NONE;
    }

    /// Take a slot out of its list.
    fn unlink(&mut self, place: Place) {
        let slot = &self.slots[place as usize];
        let (older, newer, unread) = (slot.older, slot.newer, slot.chunk.unread);
        if older == NONE {
            self.list(unread).oldest = newer;
        } else {
            self.slots[older as usize].newer = newer;
        }
        if newer == NONE {
            self.list(unread).newest = older;
        } else {
            self.slots[newer as usize].older = older;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ChunkOrigin::{Prefetch, Read};

    const PROTECTED: u32 = 60;
    const _: () = assert!(PROTECTED as u64 == PREFETCH_PROTECT_SECONDS);

    fn digest(name: &str) -> Blake3Digest {
        Blake3Digest::hash(name.as_bytes())
    }

    /// Index with chunks of 10 bytes, added at second 0 in this order.
    fn index(chunks: &[(&str, ChunkOrigin)]) -> CacheIndex {
        let mut index = CacheIndex::with_capacity(0);
        for (name, origin) in chunks {
            index.insert(digest(name), 10, *origin, 0);
        }
        index
    }

    fn assert_evicted(index: &mut CacheIndex, now: u32, order: &[&str]) {
        for name in order {
            let victim = index.evict(now).unwrap();
            assert_eq!(victim.digest, digest(name), "{name}");
        }
        assert!(index.evict(now).is_none());
        assert_eq!((index.len(), index.bytes()), (0, 0));
    }

    #[test]
    fn chunks_go_in_the_order_of_their_last_use() {
        let mut index = index(&[("a", Read), ("b", Read), ("c", Read), ("d", Read)]);
        index.touch(&digest("a"));
        index.touch(&digest("c"));
        index.touch(&digest("never added"));
        assert_eq!((index.len(), index.bytes()), (4, 40));
        assert_evicted(&mut index, 0, &["b", "d", "a", "c"]);
    }

    #[test]
    fn unread_chunks_go_first_once_they_are_no_longer_protected() {
        let chunks = [("a", Read), ("p", Prefetch), ("b", Read), ("q", Prefetch)];
        assert_evicted(&mut index(&chunks), PROTECTED - 1, &["a", "p", "b", "q"]);
        for now in [PROTECTED, PROTECTED + 1] {
            assert_evicted(&mut index(&chunks), now, &["p", "q", "a", "b"]);
        }
        // One that was used is like any other.
        let mut used = index(&chunks);
        used.touch(&digest("p"));
        assert_evicted(&mut used, PROTECTED, &["q", "a", "b", "p"]);
    }

    #[test]
    fn a_chunk_that_is_added_again_counts_once() {
        let mut index = index(&[("a", Read), ("b", Read)]);
        index.insert(digest("a"), 25, Read, 0);
        assert_eq!((index.len(), index.bytes()), (2, 35));
        assert_eq!(index.remove(&digest("b")).unwrap().bytes, 10);
        assert!(index.remove(&digest("b")).is_none());
        assert!(index.contains(&digest("a")) && !index.contains(&digest("b")));
        index.insert(digest("c"), 5, Read, 0);
        assert_eq!(index.slots.len(), 2, "a vacant place is used again");
        assert_evicted(&mut index, 0, &["a", "c"]);
    }

    #[test]
    fn only_changes_are_listed_and_restoring_them_gives_the_same_order() {
        let mut index = index(&[("a", Read), ("p", Prefetch), ("b", Read)]);
        let seen = index.last_seq();
        assert_eq!(index.changed_since(seen), []);
        index.touch(&digest("a"));
        index.insert(digest("q"), 10, Prefetch, 0);
        let mut changed = index.changed_since(seen);
        changed.sort_by_key(|chunk| chunk.used_seq);
        let names: Vec<_> = changed.iter().map(|chunk| chunk.digest).collect();
        assert_eq!(names, [digest("a"), digest("q")]);

        let mut all = index.changed_since(0);
        all.sort_by_key(|chunk| chunk.used_seq);
        let mut restored = CacheIndex::with_capacity(all.len());
        for chunk in all {
            restored.restore(chunk, 0);
        }
        assert_eq!(restored.last_seq(), index.last_seq());
        assert_evicted(&mut restored, PROTECTED, &["p", "q", "b", "a"]);
    }
}
