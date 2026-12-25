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

/// Settings that every host writes into its own `repo/.git/config`: section, key and value.
///
/// Git writes the first two itself with the first worktree that has relative paths. They are in
/// every repository from the beginning, so that all hosts have the same format whether or not they
/// have made a worktree. Git accepts the extension only in format version 1.
const MANAGED_GIT_CONFIG: [(&str, &str, &str); 5] = [
    ("core", "repositoryformatversion", "1"),
    ("extensions", "relativeWorktrees", "true"),
    ("worktree", "useRelativePaths", "true"),
    ("gc", "auto", "0"),
    ("maintenance", "auto", "false"),
];

/// Return `existing`, a Git config file, with the managed settings: a value that differs is
/// replaced where it is, and a setting that is missing is added at the end, where it counts most.
/// Everything else stays as it is, and a file that has them all is returned unchanged.
#[must_use]
pub fn ensure_managed_git_config(existing: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(existing.len());
    let mut section = Vec::new();
    let mut seen = [false; MANAGED_GIT_CONFIG.len()];
    let mut goes_on = LineEnd::Complete;
    let mut is_quoted = false;
    for line in existing.split_inclusive(|byte| *byte == b'\n') {
        match std::mem::replace(&mut goes_on, LineEnd::Complete) {
            LineEnd::Complete => {}
            // It is a part of the value before it, whatever it looks like.
            before @ (LineEnd::GoesOn | LineEnd::GoesOnReplaced) => {
                if before == LineEnd::GoesOn {
                    out.extend_from_slice(line);
                }
                if goes_on_after(line, &mut is_quoted) {
                    goes_on = before;
                }
                continue;
            }
        }
        is_quoted = false;
        let header_len = section_header(line, &mut section);
        let (header, setting) = line.split_at(header_len);
        let Some(at) = managed_setting(&section, setting) else {
            out.extend_from_slice(line);
            if goes_on_after(setting, &mut is_quoted) {
                goes_on = LineEnd::GoesOn;
            }
            continue;
        };
        seen[at] = true;
        let (_, key, value) = MANAGED_GIT_CONFIG[at];
        if setting_value(setting) == value.as_bytes() {
            out.extend_from_slice(line);
            continue;
        }
        if !header.is_empty() {
            out.extend_from_slice(header);
            out.push(b'\n');
        }
        out.extend_from_slice(format!("\t{key} = {value}\n").as_bytes());
        if goes_on_after(setting, &mut is_quoted) {
            goes_on = LineEnd::GoesOnReplaced;
        }
    }
    if seen.contains(&false) {
        if !out.is_empty() && !out.ends_with(b"\n") {
            out.push(b'\n');
        }
        if goes_on != LineEnd::Complete {
            // An empty line ends the last value, which would take in the first added line.
            out.push(b'\n');
        }
        add_missing_settings(&mut out, seen);
    }
    out
}

/// Whether the value of a line ends with it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LineEnd {
    Complete,
    /// The next line belongs to the value.
    GoesOn,
    /// The next line belongs to a value that was replaced.
    GoesOnReplaced,
}

fn add_missing_settings(config: &mut Vec<u8>, seen: [bool; MANAGED_GIT_CONFIG.len()]) {
    for ((section, key, value), _) in MANAGED_GIT_CONFIG.iter().zip(seen).filter(|(_, it)| !it) {
        config.extend_from_slice(format!("[{section}]\n\t{key} = {value}\n").as_bytes());
    }
}

/// Length of the section header at the beginning of `line`, whose name is then in `section`, or 0
/// if there is none. Sections with a subsection have no managed settings and get no name.
fn section_header(line: &[u8], section: &mut Vec<u8>) -> usize {
    let start = line.len() - line.trim_ascii_start().len();
    if line.get(start) != Some(&b'[') {
        return 0;
    }
    let (mut is_quoted, mut is_escaped) = (false, false);
    for (at, byte) in line.iter().enumerate().skip(start + 1) {
        match byte {
            _ if is_escaped => is_escaped = false,
            b'\\' if is_quoted => is_escaped = true,
            b'"' => is_quoted = !is_quoted,
            b']' if !is_quoted => {
                section.clear();
                let name = line[start + 1..at].trim_ascii();
                if !name.contains(&b'"') {
                    section.extend(name.to_ascii_lowercase());
                }
                return at + 1;
            }
            _ => {}
        }
    }
    0
}

/// Which managed setting `line` of `section` has, if it has one.
fn managed_setting(section: &[u8], line: &[u8]) -> Option<usize> {
    let line = line.trim_ascii_start();
    let is_name = |byte: &u8| byte.is_ascii_alphanumeric() || *byte == b'-';
    let end = line.iter().position(|byte| !is_name(byte));
    let name = &line[..end.unwrap_or(line.len())];
    MANAGED_GIT_CONFIG.iter().position(|(of, key, _)| {
        section == of.as_bytes() && name.eq_ignore_ascii_case(key.as_bytes())
    })
}

/// What stands behind the `=` of `line`, with a comment if there is one.
fn setting_value(line: &[u8]) -> &[u8] {
    let equals = line.iter().position(|byte| *byte == b'=');
    equals.map_or(&[], |at| line[at + 1..].trim_ascii())
}

/// Whether the value in `line` goes on in the next one. A comment ends with its line. `is_quoted`
/// says whether the line begins, and then whether it ends, inside of quotes.
fn goes_on_after(line: &[u8], is_quoted: &mut bool) -> bool {
    let line = line.strip_suffix(b"\n").unwrap_or(line);
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    let mut is_escaped = false;
    for byte in line {
        match byte {
            _ if is_escaped => is_escaped = false,
            b'\\' => is_escaped = true,
            b'"' => *is_quoted = !*is_quoted,
            b'#' | b';' if !*is_quoted => return false,
            _ => {}
        }
    }
    is_escaped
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
    }

    const MANAGED: &str = "[core]\n\trepositoryformatversion = 1\n\
                           [extensions]\n\trelativeWorktrees = true\n\
                           [worktree]\n\tuseRelativePaths = true\n\
                           [gc]\n\tauto = 0\n[maintenance]\n\tauto = false\n";

    /// What becomes of `existing`, which has to stay as it is from then on.
    fn managed(existing: &str) -> String {
        let once = ensure_managed_git_config(existing.as_bytes());
        assert_eq!(ensure_managed_git_config(&once), once);
        String::from_utf8(once).unwrap()
    }

    #[test]
    fn a_config_gets_the_managed_settings_and_keeps_all_others() {
        assert_eq!(managed(""), MANAGED);
        assert_eq!(managed(MANAGED), MANAGED);
        let others = "[core]\n\tbare = true\n[color]\n\tauto = no\n[gc \"x\"]\n\tauto = 5\n";
        assert_eq!(managed(others), format!("{others}{MANAGED}"));
        // Without the end of its last line, which stays the last of its section.
        assert_eq!(managed(others.trim_end()), format!("{others}{MANAGED}"));
        let old = MANAGED.replace("version = 1", "version = 0");
        assert_eq!(managed(&old), MANAGED);
        let latin = b"[user]\n\tname = Zo\xeb\n";
        assert!(ensure_managed_git_config(latin).starts_with(latin));
    }

    #[test]
    fn settings_are_found_in_every_form_that_git_reads() {
        let rest =
            "[core]\n\trepositoryformatversion = 1\n[extensions]\n\trelativeWorktrees = true\n\
                    [worktree]\n\tuseRelativePaths = true\n[maintenance]\n\tauto = false\n";
        for (other, corrected) in [
            ("[GC] AUTO=256\n", "[GC]\n\tauto = 0\n"),
            ("[gc] ; often\n\tauto\n", "[gc] ; often\n\tauto = 0\n"),
            (
                "[gc]\n\tauto = 2\\\n56\n\tpruneExpire = now\n",
                "[gc]\n\tauto = 0\n\tpruneExpire = now\n",
            ),
            (
                "[gc]\n\tauto = 1\n\tauto = 2 # more\n",
                "[gc]\n\tauto = 0\n\tauto = 0\n",
            ),
            (
                "[gc]\n\tauto = 1 # \\\n\tpruneExpire = now\n",
                "[gc]\n\tauto = 0\n\tpruneExpire = now\n",
            ),
            // The name of the branch has a bracket, and only a comment ends in a backslash.
            (
                "[branch \"a\\\"]\"] x = 1 ; \\\n[gc]\n\tauto = 5\n",
                "[branch \"a\\\"]\"] x = 1 ; \\\n[gc]\n\tauto = 0\n",
            ),
        ] {
            assert_eq!(
                managed(&format!("{other}{rest}")),
                format!("{corrected}{rest}")
            );
        }
        // The last value has no end.
        let expected = format!("[alias]\n\tx = y \\\n\n{MANAGED}");
        assert_eq!(managed("[alias]\n\tx = y \\"), expected);
        // Neither is a setting: a part of the value before it, and a comment.
        for not_one in [
            "[gc]\n\tlogExpiry = a\\\nauto = 1\n",
            "[alias]\n\tx = \"!f() { \\\n[gc] \\\nauto = 1\"\n",
            "[branch \"a]\\\"b\"]\n\tauto = 1\n[gc]\n\t# auto = 1\n",
            "[alias]\n\tx = \"\\\"; \\\n[gc] # \\\nauto = 1 \\\nauto = 1\"\n",
        ] {
            let expected = format!("{not_one}{rest}[gc]\n\tauto = 0\n");
            assert_eq!(managed(&format!("{not_one}{rest}")), expected);
        }
        // A right value stays, however it is written.
        let compact = format!("{rest}[gc]\nauto=0\n");
        assert_eq!(managed(&compact), compact);
    }
}
