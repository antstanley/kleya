//! Where the tree of a workspace, or of the repository, is on the disk, and what its files mean.
//!
//! The store notes each new state **before** the tree is moved, except [`TreeState::Placed`], which
//! it notes after. So the state and the places where the tree is found say how to go on after a
//! crash.

use crate::error::{Result, SpaceError};
use serde::{Deserialize, Serialize};

/// State of a tree in the local store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TreeState {
    /// It is being written, away from its path.
    New,
    /// It is at its path, and passes read it.
    Placed,
    /// Another host has the workspace. The tree is on its way to `ws/.quarantine/`, or there.
    Lost,
    /// Everything in it that could be stored is in the store. It is being deleted.
    Ended,
}

impl TreeState {
    /// Whether a tree in state `from`, or a new one, may get the state `to`, where `None` means
    /// that nothing is left of it.
    #[must_use]
    pub const fn may_become(from: Option<Self>, to: Option<Self>) -> bool {
        matches!(
            (from, to),
            (None, Some(Self::New))
                | (Some(Self::New), Some(Self::Placed) | None)
                | (Some(Self::Placed), Some(Self::Lost | Self::Ended))
                | (Some(Self::Lost), Some(Self::Ended))
                | (Some(Self::Ended), None)
        )
    }

    /// Whether passes read the tree. Only then can a missing file mean that a program has deleted
    /// it.
    #[must_use]
    pub const fn is_read(self) -> bool {
        matches!(self, Self::Placed | Self::Lost)
    }
}

/// Refuse a pass over a tree that may be unfinished, half deleted or gone.
///
/// `has_copy_id` says whether `.kleya/copy-id` is the one in the record of the copy, and
/// `is_there` whether the directory of the tree is.
pub fn check_tree(state: TreeState, has_copy_id: bool, is_there: bool) -> Result<()> {
    let reason = if !state.is_read() {
        "its files are not complete"
    } else if !has_copy_id {
        "its directory is not the one that was copied to"
    } else if !is_there {
        "its files are gone"
    } else {
        return Ok(());
    };
    Err(SpaceError::Validation {
        reason: format!("the local copy cannot be read: {reason}; nothing was taken over"),
    })
}

/// Where a tree was found.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)] // One for each directory, in any combination.
pub struct TreePlaces {
    /// In `.kleya/new/`.
    pub in_new: bool,
    /// At its path.
    pub at_path: bool,
    /// At its name in `ws/.quarantine/`.
    pub in_quarantine: bool,
    /// In `.kleya/ended/`.
    pub in_ended: bool,
}

/// How to go on with a tree after a daemon has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeStep {
    /// Delete what is in `.kleya/new/`, if anything, and write the tree again.
    WriteAgain,
    /// The rename was the last step. Note the tree as [`TreeState::Placed`].
    NotePlaced,
    /// Run a pass over the tree at its path.
    Pass,
    /// Rename the tree from its path to `ws/.quarantine/`, and go on there.
    MoveToQuarantine,
    /// Run a pass over the tree in `ws/.quarantine/`, and go on with the takeover.
    PassInQuarantine,
    /// Rename the tree to `.kleya/ended/`, from its path or else from `ws/.quarantine/`.
    MoveToEnded,
    /// Go on deleting the tree in `.kleya/ended/`.
    Delete,
    /// Nothing is left. Remove the state.
    Forget,
    /// The files are gone although the state says that they are there. The store keeps all it has,
    /// and nothing may be taken over. A takeover goes on with what the store has.
    Missing,
    /// Something is where the tree has never been. Touch nothing, and name it.
    Blocked,
}

impl TreeStep {
    /// The step for a tree in `state` that was found in `places`.
    #[must_use]
    pub const fn after_crash(state: TreeState, places: TreePlaces) -> Self {
        let TreePlaces {
            in_new,
            at_path,
            in_quarantine,
            in_ended,
        } = places;
        match (state, in_new, at_path, in_quarantine, in_ended) {
            (TreeState::New, _, false, false, false) => Self::WriteAgain,
            (TreeState::New, false, true, false, false) => Self::NotePlaced,
            (TreeState::Placed, false, true, false, false) => Self::Pass,
            (TreeState::Lost, false, true, false, false) => Self::MoveToQuarantine,
            (TreeState::Lost, false, false, true, false) => Self::PassInQuarantine,
            (TreeState::Ended, false, true, false, false)
            | (TreeState::Ended, false, false, true, false) => Self::MoveToEnded,
            (TreeState::Ended, false, false, false, true) => Self::Delete,
            (TreeState::Ended, false, false, false, false) => Self::Forget,
            (TreeState::Placed | TreeState::Lost, false, false, false, false) => Self::Missing,
            _ => Self::Blocked,
        }
    }
}

#[cfg(test)]
mod tests;
