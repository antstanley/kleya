//! What the store knows of the files on the disk of a [local copy](space_core::local_copy).
//!
//! Each inode has the state of the file that has its content on the disk, and each tree of the
//! copy has a state of its own. A tree that is written anew gets another number, so that nothing
//! that was noted for an earlier one counts any more.

use super::{EncryptedLocalStore, StoreTx};
use serde::{Deserialize, Serialize};
use space_core::{
    crypto::canonical_cbor,
    local_copy::{Noted, TreeState},
    model::WorkspaceName,
    Result, SpaceError,
};
use std::collections::BTreeMap;

/// Metadata value with the state of each tree, by its path in the Space.
const META_DISK_TREES: &str = "disk-trees";
const REPOSITORY_PATH: &str = "repo";
const WORKSPACES_PREFIX: &str = "ws/";

/// A tree that a local copy has on the disk.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum DiskTree {
    /// `repo/`.
    Repository,
    /// `ws/<ws>/`, also while the tree is on its way to `ws/.quarantine/`.
    Workspace(WorkspaceName),
}

impl DiskTree {
    /// Its path in the store, relative to the Space.
    #[must_use]
    pub fn path(&self) -> String {
        match self {
            Self::Repository => REPOSITORY_PATH.to_owned(),
            Self::Workspace(workspace) => format!("{WORKSPACES_PREFIX}{workspace}"),
        }
    }

    fn parse(path: &str) -> Result<Self> {
        if path == REPOSITORY_PATH {
            return Ok(Self::Repository);
        }
        let name = path.strip_prefix(WORKSPACES_PREFIX);
        let name = name.ok_or_else(|| SpaceError::Serialization {
            reason: format!("the local store has a state for the unknown tree '{path}'"),
        })?;
        WorkspaceName::new(name).map(Self::Workspace)
    }
}

/// The state of a tree, and the number that notes about its files have.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TreeRecord {
    pub(crate) state: TreeState,
    pub(crate) placement: u64,
}

/// What is noted about the file on the disk that an inode stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnDisk {
    /// Number of the tree that the file is in.
    pub(crate) placement: u64,
    /// The file as it was when it was last read or written.
    pub(crate) noted: Noted,
}

type Records = BTreeMap<String, TreeRecord>;

fn open_records(raw: Option<Vec<u8>>) -> Result<Records> {
    let Some(raw) = raw else {
        return Ok(Records::new());
    };
    ciborium::from_reader(raw.as_slice()).map_err(|err| SpaceError::Serialization {
        reason: format!("failed to decode the states of the local copy: {err}"),
    })
}

impl StoreTx<'_> {
    pub(crate) fn tree_record(&self, tree: &DiskTree) -> Result<Option<TreeRecord>> {
        let records = open_records(self.meta(META_DISK_TREES)?)?;
        Ok(records.get(&tree.path()).copied())
    }

    /// Whether the tree has a state, and so is on the disk or about to be.
    pub(crate) fn has_tree(&self, tree: &DiskTree) -> Result<bool> {
        let records = open_records(self.meta(META_DISK_TREES)?)?;
        Ok(records.contains_key(&tree.path()))
    }

    /// Give a tree another state, or none. Fails with `Validation` if it cannot follow the one
    /// that the tree has.
    pub(crate) fn set_tree_state(&mut self, tree: &DiskTree, to: Option<TreeState>) -> Result<()> {
        let mut records = open_records(self.meta(META_DISK_TREES)?)?;
        let path = tree.path();
        let before = records.get(&path).copied();
        let from = before.map(|record| record.state);
        if !TreeState::may_become(from, to) {
            return Err(SpaceError::Validation {
                reason: format!("the local copy of '{path}' cannot go from {from:?} to {to:?}"),
            });
        }
        if let Some(state) = to {
            let placement = match before {
                Some(record) => record.placement,
                // No inode number is given twice, and nothing else has this one.
                None => self.alloc_ino()?,
            };
            records.insert(path, TreeRecord { state, placement });
        } else {
            records.remove(&path);
        }
        self.put_meta(META_DISK_TREES, &canonical_cbor(&records)?)
    }
}

impl EncryptedLocalStore {
    /// The trees that a local copy has on the disk, or had when its daemon ended.
    pub fn disk_trees(&self) -> Result<BTreeMap<DiskTree, TreeState>> {
        let records = open_records(self.get_meta(META_DISK_TREES)?)?.into_iter();
        let trees = records.map(|(path, record)| Ok((DiskTree::parse(&path)?, record.state)));
        trees.collect()
    }

    pub(crate) fn tree_record(&self, tree: &DiskTree) -> Result<Option<TreeRecord>> {
        let records = open_records(self.get_meta(META_DISK_TREES)?)?;
        Ok(records.get(&tree.path()).copied())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Room;

    fn dev() -> DiskTree {
        DiskTree::Workspace(WorkspaceName::new("dev").unwrap())
    }

    fn set(store: &EncryptedLocalStore, tree: &DiskTree, to: Option<TreeState>) -> Result<()> {
        let mut tx = store.begin(Room::Reserve)?;
        tx.set_tree_state(tree, to)?;
        tx.commit()
    }

    #[test]
    fn a_tree_written_anew_has_another_number() {
        let dir = tempfile::tempdir().unwrap();
        let store = EncryptedLocalStore::open(dir.path(), [7; 32], 1 << 20).unwrap();
        assert!(store.disk_trees().unwrap().is_empty());
        set(&store, &dev(), Some(TreeState::New)).unwrap();
        set(&store, &DiskTree::Repository, Some(TreeState::New)).unwrap();
        let first = store.tree_record(&dev()).unwrap().unwrap();
        let other = store.tree_record(&DiskTree::Repository).unwrap().unwrap();
        assert_ne!(first.placement, other.placement);
        for state in [TreeState::Placed, TreeState::Lost, TreeState::Ended] {
            set(&store, &dev(), Some(state)).unwrap();
            let record = store.tree_record(&dev()).unwrap().unwrap();
            assert_eq!((record.state, record.placement), (state, first.placement));
        }
        set(&store, &dev(), None).unwrap();
        assert_eq!(store.tree_record(&dev()).unwrap(), None);
        set(&store, &dev(), Some(TreeState::New)).unwrap();
        let second = store.tree_record(&dev()).unwrap().unwrap();
        assert!(second.placement > first.placement);

        drop(store);
        let store = EncryptedLocalStore::open(dir.path(), [7; 32], 1 << 20).unwrap();
        let trees = [DiskTree::Repository, dev()].map(|tree| (tree, TreeState::New));
        assert_eq!(store.disk_trees().unwrap(), BTreeMap::from(trees));
    }

    #[test]
    fn a_state_that_cannot_follow_is_refused_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = EncryptedLocalStore::open(dir.path(), [7; 32], 1 << 20).unwrap();
        for to in [None, Some(TreeState::Placed), Some(TreeState::Ended)] {
            assert!(matches!(
                set(&store, &dev(), to),
                Err(SpaceError::Validation { .. })
            ));
        }
        assert!(store.disk_trees().unwrap().is_empty());
        set(&store, &dev(), Some(TreeState::New)).unwrap();
        for to in [Some(TreeState::New), Some(TreeState::Lost)] {
            assert!(set(&store, &dev(), to).is_err());
        }
        assert_eq!(store.disk_trees().unwrap()[&dev()], TreeState::New);
    }

    #[test]
    fn an_unknown_tree_is_an_error_and_no_empty_answer() {
        for path in ["shared", "ws/", "ws/.quarantine", ""] {
            assert!(DiskTree::parse(path).is_err(), "{path}");
        }
        for tree in [DiskTree::Repository, dev()] {
            assert_eq!(DiskTree::parse(&tree.path()).unwrap(), tree);
        }
        assert!(open_records(Some(b"damaged".to_vec())).is_err());
    }
}
