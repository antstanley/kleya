//! Files that may lack something that programs have written, because the Space refused it.

use crate::output;
use space_core::model::{
    count_files, RefusedWrite, RefusedWrites, SpaceIpcResponse, SpaceName, WorkspaceName,
};

/// What to say of such files, and what to do about them. The paths are for people, and can come
/// from a Node, so [`crate::output`] has to print them.
pub(super) fn note(space: &str, refused: &RefusedWrites) -> Option<String> {
    note_of(&format!("space '{space}'"), refused)
}

fn note_of(whose: &str, refused: &RefusedWrites) -> Option<String> {
    if refused.is_empty() {
        return None;
    }
    let (files, named) = (
        count_files(refused.count()),
        refused.named(|write| write.path.as_str()),
    );
    let them = if refused.count() == 1 { "it" } else { "them" };
    Some(format!(
        "{files} of {whose} may lack something that programs have written, which was \
         refused: {named}. Write {them} again, or delete {them}"
    ))
}

/// Name the files of other workspaces after a command about `workspace` that did not fail for
/// them. `status` is an answer from after that command.
pub(super) fn hint_others(space: &SpaceName, workspace: &WorkspaceName, status: &SpaceIpcResponse) {
    let SpaceIpcResponse::Status { refused_writes, .. } = status else {
        return;
    };
    if let Some(note) = others(space, workspace, refused_writes) {
        output::hint(note);
    }
}

fn others(space: &SpaceName, own: &WorkspaceName, writes: &[RefusedWrite]) -> Option<String> {
    // Those outside `ws/` have made the command fail. Quarantines are in no workspace.
    let is_other = |write: &&RefusedWrite| {
        write.path.starts_with("ws/") && write.workspace.as_ref() != Some(own)
    };
    let others = RefusedWrites {
        writes: writes.iter().filter(is_other).cloned().collect(),
        left_out: 0,
    };
    note_of(&format!("other workspaces of space '{space}'"), &others)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use space_core::model::RefusedWriteReason;

    fn write(path: &str, workspace: Option<&str>) -> RefusedWrite {
        RefusedWrite {
            path: path.into(),
            workspace: workspace.map(|name| WorkspaceName::new(name).unwrap()),
            reason: RefusedWriteReason::ReadOnly,
            count: 1,
            first_at: 1,
            last_at: 1,
        }
    }

    #[test]
    fn a_command_about_a_workspace_names_only_the_files_of_the_others() {
        let space = SpaceName::new("work").unwrap();
        let own = WorkspaceName::new("agent-1").unwrap();
        let mine = [
            write("ws/agent-1/a", Some("agent-1")),
            write("repo/.git/config", None),
        ];
        assert_eq!(others(&space, &own, &mine), None);
        let mut all = mine.to_vec();
        all.push(write("ws/agent-10/b", Some("agent-10")));
        assert_eq!(
            others(&space, &own, &all).unwrap(),
            "1 file of other workspaces of space 'work' may lack something that programs have \
             written, which was refused: 'ws/agent-10/b' (read-only here). Write it again, or \
             delete it"
        );
        all.push(write("ws/.quarantine/agent-1@epoch-3/c", None));
        let text = others(&space, &own, &all).unwrap();
        assert!(text.starts_with("2 files of other workspaces"), "{text}");
    }
}
