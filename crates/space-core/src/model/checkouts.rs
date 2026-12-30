//! Whether the workspaces of a host have a checkout of the Space's repository.

use super::identifiers::WorkspaceName;
use serde::{Deserialize, Serialize};

/// What the Git repository of a Space has on one host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepositoryContent {
    /// What other hosts share was not read since the Space was attached.
    Unread,
    /// No ref, and so no commit that anybody could check out.
    Empty,
    /// At least one ref.
    Filled,
}

/// Why somebody who works in a workspace should be told something.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CheckoutState {
    /// It has no file. Git and `jj` find no repository in it.
    Empty,
    /// The repository at its top is not the one of the Space. No other host shows its commits.
    OwnRepository,
}

/// A workspace and its state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceCheckout {
    /// Workspace handle.
    pub workspace: WorkspaceName,
    /// Its state.
    pub state: CheckoutState,
}
