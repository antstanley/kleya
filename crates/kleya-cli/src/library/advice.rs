//! What the operator should know or do after a change of the set of a project.

use super::{project::Done, repository::has, secrets::Secrets};
use crate::{caller::Kleya, output};
use library_store::Used;
use node_core::library::{
    harness::{IGNORE_ALL, IGNORE_BEGIN, IGNORE_FILE},
    limits::LIBRARY_GITIGNORE_BYTES_MAX,
    HarnessId, LibraryCause, LibraryItemState, LibraryOutcome,
};
use std::path::Path;

/// Say it on stderr.
pub(super) fn on_project(done: &Done, is_removal: bool, secrets: &Secrets<'_>) {
    let Some(root) = &done.path else {
        return;
    };
    let used = &done.used;
    if used.report.outcome == LibraryOutcome::Refused {
        advise_refused(root, used);
        return;
    }
    if done.is_gone {
        output::hint(
            "the project is not there any more, so only what Kleya knew about it is removed. If \
             it was moved, delete the files of the Library there",
        );
        return;
    }
    secrets.tell_left_out(&used.left_out);
    tell_what_stays(used);
    if used.report.outcome != LibraryOutcome::Changed {
        return;
    }
    if is_removal {
        output::hint("a harness that runs in the project keeps what it has loaded until it ends");
        return;
    }
    output::hint("in this project:");
    for harness in &used.harnesses {
        output::hint(format_args!("  {harness}: {}", start_of(*harness, root)));
    }
    if done.is_worktree && used.harnesses.contains(&HarnessId::ClaudeCode) {
        output::hint(
            "this is a Git worktree. A session that the desktop app of Claude Code starts in it \
             reads the settings of the main checkout",
        );
    }
    for server in &done.found_by_omp {
        output::hint(format_args!(
            "omp starts the server '{server}' too if it runs here, because it reads the files of \
             codex and opencode"
        ));
    }
}

fn tell_what_stays(used: &Used) {
    for path in &used.given_up {
        output::hint(format_args!(
            "{} belongs to the repository now, so Kleya leaves it alone",
            path.display()
        ));
    }
    for path in &used.removed_from_commit {
        output::hint(format_args!(
            "{} is in the repository too, and would be deleted by the next commit. To bring back \
             the one of the repository, run 'jj restore' or 'git restore' with this path",
            path.display()
        ));
    }
    for directory in &used.kept_ignores {
        output::hint(format_args!(
            "the {IGNORE_FILE} in {} stays, because it hides files there that Kleya did not write",
            directory.display()
        ));
    }
}

/// What a harness needs to find the set and to start its servers.
fn start_of(harness: HarnessId, root: &Path) -> &'static str {
    let is_git = has(root, ".git");
    match harness {
        HarnessId::Antigravity => "asks at its start whether you trust the folder",
        HarnessId::ClaudeCode => {
            "start it in the root of the project; it asks whether you trust the folder, and for \
             each server"
        }
        HarnessId::Codex if is_git => "asks whether you trust the folder",
        HarnessId::Codex => {
            "start it in the root of the project, because there is no .git; it asks whether you \
             trust the folder"
        }
        HarnessId::Grok if is_git => "start it again",
        HarnessId::Grok => "start it in the root of the project, because there is no .git",
        HarnessId::Kiro => {
            "start it in the root of the project; it asks whether you trust the folder"
        }
        HarnessId::Omp => {
            "start it in the root of the project; it does not ask before it starts servers"
        }
        HarnessId::Opencode => "start it again; it does not ask before it starts servers",
    }
}

fn advise_refused(root: &Path, used: &Used) {
    let items = &used.report.items;
    let has_state = |state| items.iter().any(|item| item.state == state);
    let has_cause = |cause| items.iter().any(|item| item.cause == Some(cause));
    output::hint("nothing was changed in the project");
    if has_state(LibraryItemState::Conflict) {
        output::hint(
            "  Kleya never changes a file of the project: resolve each conflict, or name the \
             other harnesses with --harness",
        );
    }
    if has_cause(LibraryCause::Tracked) {
        output::hint(
            "  a commit of the repository has files where those of the Library would be, so the \
             next one could take them along",
        );
    }
    let exists = items
        .iter()
        .filter(|item| item.cause == Some(LibraryCause::Exists));
    if exists.into_iter().any(|item| is_copied(root, &item.item)) {
        output::hint(
            "  some of these files are from Kleya, but this project has no set. If it is a copy \
             of another project, delete them",
        );
    }
    if has_state(LibraryItemState::Modified) || has_state(LibraryItemState::Missing) {
        output::hint("  --force gives up what was modified or is missing");
    }
    if has_cause(LibraryCause::Hidden) {
        output::hint(format_args!(
            "  Claude Code prefers a skill of the user: remove that one, for example with {Kleya} \
             library use --none"
        ));
    }
}

/// Whether an ignore file of Kleya is in or beside `item`.
fn is_copied(root: &Path, item: &str) -> bool {
    let path = root.join(item.split('#').next().unwrap_or(item));
    let has_ignore = |directory: &Path| {
        let file = directory.join(IGNORE_FILE);
        let is_small = file.symlink_metadata().is_ok_and(|found| {
            found.is_file()
                && found.len() <= u64::try_from(LIBRARY_GITIGNORE_BYTES_MAX).unwrap_or(0)
        });
        let text = is_small
            .then(|| std::fs::read_to_string(file).ok())
            .flatten();
        text.is_some_and(|text| text == IGNORE_ALL || text.contains(IGNORE_BEGIN))
    };
    has_ignore(&path) || path.parent().is_some_and(has_ignore)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_harness_that_looks_for_git_needs_the_root_without_it() {
        let root = tempfile::tempdir().unwrap();
        let said = |harness| start_of(harness, root.path()).contains("in the root");
        assert!(said(HarnessId::Codex) && said(HarnessId::Grok));
        std::fs::create_dir(root.path().join(".git")).unwrap();
        for harness in HarnessId::ALL {
            use HarnessId::{ClaudeCode, Kiro, Omp};
            let needs_root = matches!(harness, ClaudeCode | Kiro | Omp);
            assert_eq!(said(harness), needs_root, "{harness}");
        }
    }

    #[test]
    fn files_of_a_copied_project_are_known_by_their_ignore_file() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let skill = root.join(".agents/skills/review");
        std::fs::create_dir_all(&skill).unwrap();
        for (text, is_kleya) in [("*\n", true), ("*", false), ("a\n", false)] {
            std::fs::write(skill.join(IGNORE_FILE), text).unwrap();
            assert_eq!(is_copied(root, ".agents/skills/review"), is_kleya);
        }
        let servers = ".codex/config.toml#mcp_servers.a";
        assert!(!is_copied(root, servers));
        std::fs::create_dir(root.join(".codex")).unwrap();
        for (text, is_kleya) in [("a\n", false), (IGNORE_BEGIN, true)] {
            std::fs::write(root.join(".codex").join(IGNORE_FILE), text).unwrap();
            assert_eq!(is_copied(root, servers), is_kleya);
        }
    }
}
