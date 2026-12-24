//! Version-control coordination helpers:
//! - Git relative-path worktree normalizer and managed `repo/.git/config` guardrails

use crate::model::WorkspaceName;

/// Relative pointer stored in `ws/<ws>/.jj/repo` pointing to `repo/.jj/repo`.
pub const JJ_WORKSPACE_REPO_POINTER: &str = "../../../repo/.jj/repo";
/// Relative pointer stored in `repo/.jj/repo/store/git_target` pointing to `repo/.git`.
pub const JJ_GIT_TARGET_POINTER: &str = "../../../.git";

/// Relative workspace store path registered in `repo/.jj/repo/workspace_store/`.
#[must_use]
pub fn jj_workspace_store_path(workspace: &WorkspaceName) -> String {
    format!("../../../ws/{workspace}")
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
    let rel_expected = format!("../../repo/.git/worktrees/{workspace}");
    let normalized_mount = mount_root.trim_end_matches('/');
    if let Some(raw_target) = trimmed.strip_prefix("gitdir:") {
        let target = raw_target.trim();
        let abs_expected = format!("{normalized_mount}{expected_suffix}");
        if target == abs_expected
            || target == rel_expected
            || (target.starts_with('/') && target.ends_with(&expected_suffix))
        {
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
    let rel_expected = format!("../../../../ws/{workspace}/.git");
    let normalized_mount = mount_root.trim_end_matches('/');
    let abs_expected = format!("{normalized_mount}{expected_suffix}");
    if trimmed == abs_expected
        || trimmed == rel_expected
        || (trimmed.starts_with('/') && trimmed.ends_with(&expected_suffix))
    {
        return canonical_worktree_backpointer(workspace);
    }
    content.to_owned()
}

/// Ensure `repo/.git/config` enforces `worktree.useRelativePaths = true`, `gc.auto = 0`,
/// and `maintenance.auto = false` with section-aware INI parsing so unrelated sections
/// (such as `[color] auto = false`) or conflicting settings never bypass the guardrails.
#[must_use]
pub fn ensure_managed_git_config(existing: &str) -> String {
    let mut lines_out = Vec::new();
    let mut current_section = String::new();
    let mut saw_relative = false;
    let mut saw_gc_auto = false;
    let mut saw_maint_auto = false;

    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let inner = trimmed[1..trimmed.len() - 1].trim();
            let sec_name = inner.split_whitespace().next().unwrap_or("");
            current_section = sec_name.to_ascii_lowercase();
            lines_out.push(line.to_owned());
            continue;
        }
        if !trimmed.starts_with('#') && !trimmed.starts_with(';') {
            if let Some((raw_k, _)) = trimmed.split_once('=') {
                let key = raw_k.trim().to_ascii_lowercase();
                if current_section == "worktree" && key == "userelativepaths" {
                    lines_out.push("\tuseRelativePaths = true".to_owned());
                    saw_relative = true;
                    continue;
                }
                if current_section == "gc" && key == "auto" {
                    lines_out.push("\tauto = 0".to_owned());
                    saw_gc_auto = true;
                    continue;
                }
                if current_section == "maintenance" && key == "auto" {
                    lines_out.push("\tauto = false".to_owned());
                    saw_maint_auto = true;
                    continue;
                }
            }
        }
        lines_out.push(line.to_owned());
    }

    let mut out = lines_out.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    if !saw_relative {
        out.push_str("[worktree]\n\tuseRelativePaths = true\n");
    }
    if !saw_gc_auto {
        out.push_str("[gc]\n\tauto = 0\n");
    }
    if !saw_maint_auto {
        out.push_str("[maintenance]\n\tauto = false\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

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
