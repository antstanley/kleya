//! Version-control coordination helpers:
//! - Observed-Remove Set (OR-Set) reconciler for Jujutsu `op_heads/heads/`
//! - Git relative-path worktree normalizer and managed `repo/.git/config` guardrails

use crate::model::{OpId, WorkspaceName};
use std::collections::BTreeSet;

/// Relative pointer stored in `ws/<ws>/.jj/repo` pointing to `repo/.jj/repo`.
pub const JJ_WORKSPACE_REPO_POINTER: &str = "../../../repo/.jj/repo";
/// Relative pointer stored in `repo/.jj/repo/store/git_target` pointing to `repo/.git`.
pub const JJ_GIT_TARGET_POINTER: &str = "../../../.git";

/// Relative workspace store path registered in `repo/.jj/repo/workspace_store/`.
#[must_use]
pub fn jj_workspace_store_path(workspace: &WorkspaceName) -> String {
    format!("../../../ws/{workspace}")
}

/// Observed-Remove Set (OR-Set) reconciler for Jujutsu `repo/.jj/repo/op_heads/heads/`.
///
/// Concurrent `jj` operations across regions leave multiple head IDs present until `jj`
/// merges them automatically on the next invocation.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OpHeadsReconciler {
    added: BTreeSet<OpId>,
    removed: BTreeSet<OpId>,
}

impl OpHeadsReconciler {
    /// Construct an empty OR-Set reconciler.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a locally or remotely observed operation head addition.
    pub fn observe_add(&mut self, op_id: OpId) {
        self.added.insert(op_id);
    }

    /// Record a superseded operation head removal (tombstone).
    pub fn observe_remove(&mut self, op_id: OpId) {
        self.removed.insert(op_id);
    }

    /// Apply a peer `ControlFrame::AnnounceOpHeads` delta.
    pub fn apply_delta(
        &mut self,
        added: impl IntoIterator<Item = OpId>,
        removed: impl IntoIterator<Item = OpId>,
    ) {
        for op in added {
            self.added.insert(op);
        }
        for op in removed {
            self.removed.insert(op);
        }
    }

    /// Merge another replica's OR-Set state commutatively, associatively, and idempotently.
    pub fn merge(&mut self, other: &Self) {
        for op in &other.added {
            self.added.insert(op.clone());
        }
        for op in &other.removed {
            self.removed.insert(op.clone());
        }
    }

    /// Compute the active head set (`added \ removed`).
    #[must_use]
    pub fn active_heads(&self) -> BTreeSet<OpId> {
        self.added.difference(&self.removed).cloned().collect()
    }
}

/// Canonical relative `gitdir` pointer stored inside `ws/<ws>/.git`.
#[must_use]
pub fn canonical_ws_gitfile(workspace: &WorkspaceName) -> String {
    format!("gitdir: ../../repo/.git/worktrees/{workspace}\n")
}

/// Canonical relative backpointer stored inside `repo/.git/worktrees/<ws>/gitdir`.
#[must_use]
pub fn canonical_worktree_backpointer(workspace: &WorkspaceName) -> String {
    format!("../../../../ws/{workspace}/.git\n")
}

/// Canonical `commondir` content stored inside `repo/.git/worktrees/<ws>/commondir`.
pub const CANONICAL_WORKTREE_COMMONDIR: &str = "../..\n";

/// Rewrite any absolute mount-root prefix written by older Git clients inside `ws/<ws>/.git`
/// into the portable relative form `gitdir: ../../repo/.git/worktrees/<ws>\n`.
#[must_use]
pub fn normalize_worktree_gitfile(
    content: &str,
    mount_root: &str,
    workspace: &WorkspaceName,
) -> String {
    let trimmed = content.trim();
    let expected_suffix = format!("/repo/.git/worktrees/{workspace}");
    let normalized_mount = mount_root.trim_end_matches('/');
    if let Some(raw_target) = trimmed.strip_prefix("gitdir:") {
        let target = raw_target.trim();
        let abs_expected = format!("{normalized_mount}{expected_suffix}");
        if target == abs_expected || target.ends_with(&expected_suffix) {
            return canonical_ws_gitfile(workspace);
        }
    }
    content.to_owned()
}

/// Rewrite any absolute mount-root prefix written inside `repo/.git/worktrees/<ws>/gitdir`
/// into the portable relative form `../../../../ws/<ws>/.git\n`.
#[must_use]
pub fn normalize_worktree_backpointer(
    content: &str,
    mount_root: &str,
    workspace: &WorkspaceName,
) -> String {
    let trimmed = content.trim();
    let expected_suffix = format!("/ws/{workspace}/.git");
    let normalized_mount = mount_root.trim_end_matches('/');
    let abs_expected = format!("{normalized_mount}{expected_suffix}");
    if trimmed == abs_expected || trimmed.ends_with(&expected_suffix) {
        return canonical_worktree_backpointer(workspace);
    }
    content.to_owned()
}

/// Ensure `repo/.git/config` enforces `worktree.useRelativePaths = true`, `gc.auto = 0`,
/// and `maintenance.auto = false` without destroying existing settings.
#[must_use]
pub fn ensure_managed_git_config(existing: &str) -> String {
    let mut out = existing.to_owned();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    let has_relative = existing
        .lines()
        .any(|l| l.trim().eq_ignore_ascii_case("userelativepaths = true"));
    let has_gc_zero = existing
        .lines()
        .any(|l| l.trim().eq_ignore_ascii_case("auto = 0"));
    let has_maint_false = existing
        .lines()
        .any(|l| l.trim().eq_ignore_ascii_case("auto = false"));

    if !has_relative {
        out.push_str("[worktree]\n\tuseRelativePaths = true\n");
    }
    if !has_gc_zero {
        out.push_str("[gc]\n\tauto = 0\n");
    }
    if !has_maint_false {
        out.push_str("[maintenance]\n\tauto = false\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn or_set_reconciler_converges_across_geo_partitions() {
        let op_base = OpId::new("0".repeat(64)).unwrap();
        let op_eu = OpId::new("a".repeat(64)).unwrap();
        let op_us = OpId::new("b".repeat(64)).unwrap();
        let op_merge = OpId::new("c".repeat(64)).unwrap();

        let mut eu = OpHeadsReconciler::new();
        eu.observe_add(op_base.clone());
        let mut us = eu.clone();

        // Both regions advance concurrently while partitioned.
        eu.apply_delta([op_eu.clone()], [op_base.clone()]);
        us.apply_delta([op_us.clone()], [op_base.clone()]);

        // On reconnect both replicas converge to {op_eu, op_us}.
        eu.merge(&us);
        us.merge(&eu);
        assert_eq!(eu.active_heads(), us.active_heads());
        assert_eq!(eu.active_heads().len(), 2);
        assert!(eu.active_heads().contains(&op_eu));
        assert!(eu.active_heads().contains(&op_us));

        // After jj auto-merges into op_merge, both converge to {op_merge}.
        eu.apply_delta([op_merge.clone()], [op_eu, op_us]);
        us.merge(&eu);
        assert_eq!(us.active_heads().len(), 1);
        assert!(us.active_heads().contains(&op_merge));
    }

    #[test]
    fn git_worktree_normalizer_rewrites_absolute_paths_and_config() {
        let ws = WorkspaceName::new("dev-eu").unwrap();
        let abs_git = "gitdir: /Users/alice/space/proj/repo/.git/worktrees/dev-eu\n";
        assert_eq!(
            normalize_worktree_gitfile(abs_git, "/Users/alice/space/proj", &ws),
            "gitdir: ../../repo/.git/worktrees/dev-eu\n"
        );
        let abs_back = "/home/ec2-user/space/proj/ws/dev-eu/.git\n";
        assert_eq!(
            normalize_worktree_backpointer(abs_back, "/home/ec2-user/space/proj", &ws),
            "../../../../ws/dev-eu/.git\n"
        );

        let cfg = ensure_managed_git_config("[core]\n\trepositoryformatversion = 0\n");
        assert!(cfg.contains("useRelativePaths = true"));
        assert!(cfg.contains("auto = 0"));
        assert!(cfg.contains("auto = false"));
    }
}
