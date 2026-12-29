//! Directories that a transaction changes entry by entry.
//!
//! A directory is one row, so reading or storing it takes time for each of its entries. A change
//! that adds many files to one directory keeps it decoded, and stores it once.

use super::StoreTx;
use crate::limits::TX_LISTINGS_MAX;
use space_core::Result;
use std::{cell::RefCell, collections::BTreeMap};

/// The entries of one directory as the transaction has left them.
#[derive(Default)]
struct Listing {
    entries: BTreeMap<String, u64>,
    /// Whether the row has others.
    is_changed: bool,
}

/// Decoded directories by their inode.
#[derive(Default)]
pub(super) struct Listings(RefCell<BTreeMap<u64, Listing>>);

impl Listings {
    /// Entries of a directory, if it is decoded.
    pub(super) fn entries(&self, dir_ino: u64) -> Option<BTreeMap<String, u64>> {
        let listings = self.0.borrow();
        listings.get(&dir_ino).map(|found| found.entries.clone())
    }

    /// Forget a directory whose row is about to be replaced or removed.
    pub(super) fn forget(&mut self, dir_ino: u64) {
        self.0.get_mut().remove(&dir_ino);
    }
}

impl StoreTx<'_> {
    /// Inode of the entry `name` of a directory, as this transaction has left it.
    pub fn entry(&self, dir_ino: u64, name: &str) -> Result<Option<u64>> {
        self.with_listing(dir_ino, |listing| listing.entries.get(name).copied())
    }

    /// Give the entry `name` of a directory to `ino`, or remove it. Returns what it was before.
    pub fn set_entry(&mut self, dir_ino: u64, name: &str, ino: Option<u64>) -> Result<Option<u64>> {
        self.with_listing(dir_ino, |listing| {
            let before = match ino {
                Some(ino) => listing.entries.insert(name.to_owned(), ino),
                None => listing.entries.remove(name),
            };
            listing.is_changed |= before != ino;
            before
        })
    }

    fn with_listing<T>(&self, dir_ino: u64, work: impl FnOnce(&mut Listing) -> T) -> Result<T> {
        if !self.listings.0.borrow().contains_key(&dir_ino) {
            if self.listings.0.borrow().len() >= TX_LISTINGS_MAX {
                self.store_listings()?;
            }
            let entries = self.stored_dirents(dir_ino)?;
            let listing = Listing {
                entries,
                is_changed: false,
            };
            self.listings.0.borrow_mut().insert(dir_ino, listing);
        }
        let mut listings = self.listings.0.borrow_mut();
        assert!(listings.len() <= TX_LISTINGS_MAX);
        Ok(work(listings.entry(dir_ino).or_default()))
    }

    /// Store the directories that were changed, and keep none decoded.
    pub(super) fn store_listings(&self) -> Result<()> {
        let listings = std::mem::take(&mut *self.listings.0.borrow_mut());
        for (dir_ino, listing) in listings.iter().filter(|(_, listing)| listing.is_changed) {
            self.store_dirents(*dir_ino, &listing.entries)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{EncryptedLocalStore, Room};

    fn entries(all: &[(&str, u64)]) -> BTreeMap<String, u64> {
        let all = all.iter().map(|(name, ino)| ((*name).to_owned(), *ino));
        all.collect()
    }

    #[test]
    fn entries_are_stored_with_the_transaction() {
        let dir = tempfile::tempdir().unwrap();
        let store = EncryptedLocalStore::open(dir.path(), [7; 32], 1 << 20).unwrap();
        let mut tx = store.begin(Room::Free).unwrap();
        tx.put_dirents(90, &entries(&[("a", 1), ("b", 2)])).unwrap();
        assert_eq!(tx.set_entry(90, "a", None).unwrap(), Some(1));
        assert_eq!(tx.set_entry(90, "c", Some(3)).unwrap(), None);
        assert_eq!(tx.set_entry(90, "c", Some(4)).unwrap(), Some(3));
        assert_eq!(tx.entry(90, "a").unwrap(), None);
        // The row is only stored once, however many entries change.
        assert_eq!(
            tx.stored_dirents(90).unwrap(),
            entries(&[("a", 1), ("b", 2)])
        );
        // Whoever reads or replaces the whole directory agrees with that.
        let expected = entries(&[("b", 2), ("c", 4)]);
        assert_eq!(tx.dirents(90).unwrap(), expected);
        tx.set_entry(91, "gone", Some(5)).unwrap();
        tx.put_dirents(91, &entries(&[("d", 6)])).unwrap();
        assert_eq!(tx.entry(91, "gone").unwrap(), None);
        tx.set_entry(92, "gone", Some(5)).unwrap();
        tx.delete_inode(92).unwrap();
        assert_eq!(tx.entry(92, "gone").unwrap(), None);
        tx.commit().unwrap();
        assert_eq!(store.get_dirents(90).unwrap(), expected);
        assert_eq!(store.get_dirents(91).unwrap(), entries(&[("d", 6)]));
        assert_eq!(store.get_dirents(92).unwrap(), entries(&[]));

        let mut tx = store.begin(Room::Free).unwrap();
        tx.set_entry(90, "b", None).unwrap();
        drop(tx);
        assert_eq!(store.get_dirents(90).unwrap(), expected);
    }

    #[test]
    fn any_number_of_directories_can_be_changed() {
        for count in [TX_LISTINGS_MAX - 1, TX_LISTINGS_MAX, TX_LISTINGS_MAX + 1] {
            let dir = tempfile::tempdir().unwrap();
            let store = EncryptedLocalStore::open(dir.path(), [7; 32], 1 << 20).unwrap();
            let mut tx = store.begin(Room::Free).unwrap();
            let dirs = 100..100 + count as u64;
            for name in ["a", "b"] {
                for ino in dirs.clone() {
                    tx.set_entry(ino, name, Some(ino)).unwrap();
                }
            }
            tx.commit().unwrap();
            for ino in dirs {
                let expected = entries(&[("a", ino), ("b", ino)]);
                assert_eq!(store.get_dirents(ino).unwrap(), expected);
            }
        }
    }
}
