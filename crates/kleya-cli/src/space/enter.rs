//! What a program in a workspace is started with: its directory, its login, or a shell.

use super::{grants::DEFAULT_WORKSPACE, load_space_config};
use kleya_core::{secrets::AGENT_VARIABLES, Error, Result};
use nix::unistd::{geteuid, User};
use node_core::RemoteArgv;
use space_core::model::{SpaceName, WorkspaceName};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// Shell of a user who has none, or whose account cannot be read.
const FALLBACK_SHELL: &str = "/bin/sh";

/// The run on a Node that starts `program` in a workspace there, or a login shell without one.
///
/// `kleya` is that of the Node, because only it can ask the daemons there.
pub(crate) fn remote_argv(space: &str, ws: Option<&str>, program: &[String]) -> Result<RemoteArgv> {
    let ws = ws.unwrap_or(DEFAULT_WORKSPACE);
    let exec = ["kleya", "space", "exec", "--ws", ws, "--no-watch", space];
    let mut argv: Vec<String> = exec.map(str::to_owned).into();
    if !program.is_empty() {
        argv.push("--".into());
        argv.extend_from_slice(program);
    }
    RemoteArgv::new(argv)
}

/// The directory for a program: `current` if that is inside the workspace, or else its root.
pub(super) fn start_dir(
    mountpoint: &Path,
    space: &SpaceName,
    workspace: &WorkspaceName,
    current: Option<PathBuf>,
) -> Result<PathBuf> {
    let root = mountpoint.join("ws").join(workspace.as_str());
    if !root.is_dir() {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "workspace '{workspace}' is not on this host; run: kleya space ws attach {space} \
                 {workspace}"
            ),
        });
    }
    let inside = current.filter(|current| current.starts_with(&root));
    Ok(inside.unwrap_or(root))
}

/// Say how to mount a Space. Only a host that has its configuration can do that itself.
pub(super) fn not_mounted(space: &SpaceName, workspace: &WorkspaceName) -> Error {
    let command = if load_space_config(space.as_str()).is_ok() {
        format!("run: kleya space mount {space} --ws {workspace}")
    } else {
        format!(
            "run on the machine of its owner: kleya space attach {space} --node <NODE> --ws \
             {workspace}"
        )
    };
    Error::ConfigInvalid {
        reason: format!("space '{space}' is not mounted on this host; {command}"),
    }
}

/// The login shell of the user, and the argument that makes it one.
pub(super) fn login_shell() -> Vec<String> {
    let user = User::from_uid(geteuid()).ok().flatten();
    let shell = user.and_then(|user| user.shell.into_os_string().into_string().ok());
    let shell = shell.filter(|shell| shell.starts_with('/'));
    vec![
        shell.unwrap_or_else(|| FALLBACK_SHELL.into()),
        "-l".to_owned(),
    ]
}

/// Variables of the caller that would give a program a second login beside the one in `env`.
pub(super) fn other_logins(
    env: &BTreeMap<String, String>,
) -> impl Iterator<Item = &'static str> + '_ {
    let is_set = |name: &&str| env.contains_key(*name);
    let has_login = AGENT_VARIABLES.iter().any(is_set);
    let others = AGENT_VARIABLES.iter().copied();
    others.filter(move |name| has_login && !env.contains_key(*name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use node_core::document::ARGV_MAX_LEN;

    #[test]
    fn a_program_starts_at_the_root_of_its_workspace_unless_it_is_inside() {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path();
        let (space, main) = (
            SpaceName::new("work").unwrap(),
            WorkspaceName::new("main").unwrap(),
        );
        let root = mount.join("ws/main");
        let start = |current: Option<PathBuf>| start_dir(mount, &space, &main, current);
        let refused = start(None).unwrap_err().to_string();
        assert!(refused.contains("kleya space ws attach work main"));

        std::fs::create_dir_all(&root).unwrap();
        for inside in [root.clone(), root.join("src")] {
            assert_eq!(start(Some(inside.clone())).unwrap(), inside);
        }
        for outside in ["ws/main-2", "ws", "repo", ""] {
            assert_eq!(start(Some(mount.join(outside))).unwrap(), root);
        }
        assert_eq!(start(None).unwrap(), root);
    }

    #[test]
    fn a_login_of_the_space_is_the_only_one() {
        let env = |names: &[&str]| -> BTreeMap<String, String> {
            let set = names.iter().map(|name| ((*name).to_owned(), String::new()));
            set.collect()
        };
        assert_eq!(other_logins(&env(&["GH_TOKEN"])).count(), 0);
        let with_token = env(&["CLAUDE_CODE_OAUTH_TOKEN", "GH_TOKEN"]);
        let removed: Vec<_> = other_logins(&with_token).collect();
        assert_eq!(
            removed,
            ["ANTHROPIC_API_KEY", "CODEX_API_KEY", "OPENAI_API_KEY"]
        );
    }

    #[test]
    fn the_run_on_a_node_names_the_workspace_and_fits_its_limit() {
        let program = |count: usize| vec!["x".to_owned(); count];
        let shell = remote_argv("work", None, &[]).unwrap();
        let expected = "kleya space exec --ws main --no-watch work";
        assert_eq!(shell.as_slice().join(" "), expected);
        let run = remote_argv("work", Some("agent-1"), &program(2)).unwrap();
        let expected = "kleya space exec --ws agent-1 --no-watch work -- x x";
        assert_eq!(run.as_slice().join(" "), expected);
        let room = ARGV_MAX_LEN - 8;
        for (count, fits) in [(room - 1, true), (room, true), (room + 1, false)] {
            assert_eq!(remote_argv("w", None, &program(count)).is_ok(), fits);
        }
    }

    #[test]
    fn the_login_shell_is_a_program() {
        let shell = login_shell();
        assert!(Path::new(&shell[0]).exists(), "{shell:?}");
        assert_eq!(shell[1..], ["-l"]);
    }
}
