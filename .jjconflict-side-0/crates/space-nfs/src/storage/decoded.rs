//! Inodes with long chunk lists, which stay decoded in memory.
//!
//! An inode is sealed as a whole, with the list of its chunks. Without this, every call for a
//! large file would open and decode the whole list again: 16,000 entries for 1 GiB.

use super::StoredInode;
use crate::limits::{DECODED_CHUNKS_MAX, DECODED_LIST_CHUNKS_MIN};
use space_core::{
    limits::{AEAD_NONCE_BYTES, AEAD_TAG_BYTES},
    model::ChunkRef,
};
use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard, PoisonError},
};

/// Nonce and tag of a sealed inode. Each time an inode is sealed it gets other ones, so they tell
/// whether a decoded inode is the one that is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Seal([u8; AEAD_NONCE_BYTES], [u8; AEAD_TAG_BYTES]);

impl Seal {
    fn of(sealed: &[u8]) -> Option<Self> {
        let nonce = sealed.first_chunk()?;
        Some(Self(*nonce, *sealed.last_chunk()?))
    }
}

struct Decoded {
    seal: Seal,
    inode: StoredInode,
    /// Greater for a later use.
    used: u64,
}

#[derive(Default)]
struct State {
    inodes: BTreeMap<u64, Decoded>,
    /// Length of all lists together.
    chunks: usize,
    uses: u64,
}

/// The decoded inodes of one store. Whoever uses this has borrowed the key of the store, so that
/// nothing is left once the store is locked.
#[derive(Default)]
pub(super) struct DecodedInodes(Mutex<State>);

fn chunks_of(inode: &StoredInode) -> usize {
    inode
        .remote_manifest
        .as_deref()
        .map_or(0, Vec::<ChunkRef>::len)
}

impl State {
    fn remove(&mut self, ino: u64) {
        if let Some(removed) = self.inodes.remove(&ino) {
            self.chunks -= chunks_of(&removed.inode);
        }
    }
}

impl DecodedInodes {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The inode that was stored as `sealed`, if it is here.
    pub(super) fn get(&self, ino: u64, sealed: &[u8]) -> Option<StoredInode> {
        let mut state = self.state();
        state.uses += 1;
        let used = state.uses;
        let decoded = state.inodes.get_mut(&ino)?;
        if Some(decoded.seal) != Seal::of(sealed) {
            return None;
        }
        decoded.used = used;
        Some(decoded.inode.clone())
    }

    /// Keep `inode`, which was stored as `sealed`, if its list is long. The ones that were not
    /// used for the longest time make room for it.
    pub(super) fn put(&self, sealed: &[u8], inode: &StoredInode) {
        let chunks = chunks_of(inode);
        let Some(seal) = Seal::of(sealed) else { return };
        if !(DECODED_LIST_CHUNKS_MIN..=DECODED_CHUNKS_MAX).contains(&chunks) {
            return;
        }
        let mut state = self.state();
        state.remove(inode.ino);
        while state.chunks + chunks > DECODED_CHUNKS_MAX {
            let oldest = state.inodes.iter().min_by_key(|(_, decoded)| decoded.used);
            let Some(oldest) = oldest.map(|(ino, _)| *ino) else {
                break;
            };
            state.remove(oldest);
        }
        state.uses += 1;
        let used = state.uses;
        let inode = inode.clone();
        state
            .inodes
            .insert(inode.ino, Decoded { seal, inode, used });
        state.chunks += chunks;
        assert!(state.chunks <= DECODED_CHUNKS_MAX);
    }

    /// Forget everything, because the store is being locked.
    pub(super) fn clear(&self) {
        *self.state() = State::default();
    }

    #[cfg(test)]
    pub(super) fn numbers(&self) -> Vec<u64> {
        self.state().inodes.keys().copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::FType3;
    use space_core::model::Blake3Digest;
    use std::sync::Arc;

    fn inode(ino: u64, chunks: usize) -> StoredInode {
        let mut inode = StoredInode::new(ino, FType3::Reg, 0o644, (1, 1), 1);
        let chunk = ChunkRef {
            blake3: Blake3Digest::hash(b"chunk"),
            offset: 0,
            len: 1,
        };
        inode.remote_manifest = Some(Arc::new(vec![chunk; chunks]));
        inode
    }

    fn sealed(number: u8) -> [u8; 100] {
        [number; 100]
    }

    #[test]
    fn only_the_stored_version_is_found() {
        let decoded = DecodedInodes::default();
        let old = inode(20, DECODED_LIST_CHUNKS_MIN);
        decoded.put(&sealed(1), &old);
        assert_eq!(decoded.get(20, &sealed(1)), Some(old));
        assert_eq!(decoded.get(21, &sealed(1)), None);
        for changed in [0, 99] {
            let mut other = sealed(1);
            other[changed] ^= 1;
            assert_eq!(decoded.get(20, &other), None);
        }
        assert_eq!(decoded.get(20, &[1; 3]), None);
        let new = inode(20, DECODED_LIST_CHUNKS_MIN + 1);
        decoded.put(&sealed(2), &new);
        assert_eq!(decoded.get(20, &sealed(1)), None);
        assert_eq!(decoded.get(20, &sealed(2)), Some(new));
        assert_eq!(decoded.state().chunks, DECODED_LIST_CHUNKS_MIN + 1);
        decoded.clear();
        assert_eq!(decoded.get(20, &sealed(2)), None);
    }

    #[test]
    fn only_long_lists_are_kept_and_the_oldest_one_makes_room() {
        let decoded = DecodedInodes::default();
        let half = DECODED_CHUNKS_MAX / 2;
        for (ino, chunks) in [
            (20, DECODED_LIST_CHUNKS_MIN - 1),
            (21, DECODED_CHUNKS_MAX + 1),
            (22, half),
            (23, half),
        ] {
            decoded.put(&sealed(1), &inode(ino, chunks));
        }
        // Both together have exactly the length that is allowed.
        assert_eq!(decoded.numbers(), [22, 23]);
        assert!(decoded.get(22, &sealed(1)).is_some());
        decoded.put(&sealed(1), &inode(24, DECODED_LIST_CHUNKS_MIN));
        assert_eq!(decoded.numbers(), [22, 24]);
        decoded.put(&sealed(1), &inode(25, DECODED_CHUNKS_MAX));
        assert_eq!(decoded.numbers(), [25]);
        assert_eq!(decoded.state().chunks, DECODED_CHUNKS_MAX);
    }
}
