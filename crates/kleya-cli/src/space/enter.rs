//! What a program in a workspace is started with: its directory, its login, or a shell.

use super::{grants::DEFAULT_WORKSPACE, load_space_config, spaces_config_path};
use crate::caller::Kleya;
use kleya_core::{
    secrets::{is_credential_variable, AGENT_VARIABLES},
    Error, Result,
};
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
/// `kleya` is that of the Node, because only it can ask the daemons there. `own` names variables
/// that the run brings, which win over those of the Space.
pub(crate) fn remote_argv(
    space: &str,
    ws: Option<&str>,
    own: &[String],
    program: &[String],
) -> Result<RemoteArgv> {
    let ws = ws.unwrap_or(DEFAULT_WORKSPACE);
    let exec = ["kleya", "space", "exec", "--ws", ws, "--no-watch"];
    let mut argv: Vec<String> = exec.map(str::to_owned).into();
    for variable in own {
        argv.extend(["--own-variable".to_owned(), variable.clone()]);
    }
    argv.push(space.to_owned());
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
                "workspace '{workspace}' is not on this host; run: {Kleya} space ws attach {space} \
                 {workspace}"
            ),
        });
    }
    let inside = current.filter(|current| current.starts_with(&root));
    Ok(inside.unwrap_or(root))
}

/// What an owner has to know before a command that attaches a Space again.
const REPLACES_GRANT: &str =
    "That replaces the last grant, so repeat every other option that this \
                              host had: each --ws, or --shared-write";

/// Say how to mount a Space. Only a host that has its configuration can do that itself.
pub(super) fn not_mounted(space: &SpaceName, workspace: &WorkspaceName) -> Error {
    let command = if load_space_config(space.as_str()).is_ok() {
        format!("run: {Kleya} space mount {space} --ws {workspace}")
    } else {
        format!(
            "run on the machine of its owner: kleya space attach {space} --node <NODE> --ws \
             {workspace}. {REPLACES_GRANT}"
        )
    };
    Error::ConfigInvalid {
        reason: format!("space '{space}' is not mounted on this host; {command}"),
    }
}

/// Say that no daemon on this host serves `space`, and where the Space can be mounted.
pub(super) fn not_served(space: &SpaceName) -> String {
    // Settings that are not valid are no reason to doubt the name. The mount says what is wrong.
    let settings = spaces_config_path().map(|dir| dir.join(format!("{space}.json")));
    if settings.is_ok_and(|path| path.exists()) {
        return format!(
            "space '{space}' is not mounted on this host; to mount it, run: {Kleya} space mount \
             {space}"
        );
    }
    format!(
        "space '{space}' is not mounted on this host, which has no settings for it either. Check \
         the name. A Space is mounted on the machine of its owner with \
         `kleya space mount {space}`, and on a Node from there with \
         `kleya space attach {space} --node <NODE>`. {REPLACES_GRANT}"
    )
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

/// Leave out of `env`, which a Space gives a program, what `own` names and `value_of` the
/// environment of this process has. A login of an agent there is the only one.
pub(super) fn keep_own(
    env: &mut BTreeMap<String, String>,
    own: &[String],
    value_of: impl Fn(&str) -> Option<String>,
) -> Result<()> {
    for name in own {
        let name = name.as_str();
        if !is_credential_variable(name) {
            return Err(Error::ConfigInvalid {
                reason: "--own-variable takes a variable that a secret may have".into(),
            });
        }
        let value = value_of(name).ok_or_else(|| {
            let reason = format!("{name} is to be kept and is not set; nothing was started");
            Error::Io(std::io::Error::other(reason))
        })?;
        env.remove(name);
        if AGENT_VARIABLES.contains(&name) {
            env.retain(|name, _| !AGENT_VARIABLES.contains(&name.as_str()));
        }
        // `jj` has variables of its own, which `kleya-spaced` fills with the same author.
        match name {
            "GIT_AUTHOR_NAME" => env.insert("JJ_USER".into(), value),
            "GIT_AUTHOR_EMAIL" => env.insert("JJ_EMAIL".into(), value),
            _ => None,
        };
        assert!(!env.contains_key(name));
    }
    Ok(())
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
    fn a_variable_of_the_run_wins_over_that_of_the_space() {
        let map = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
            let owned = |(k, v): &(&str, &str)| ((*k).to_owned(), (*v).to_owned());
            pairs.iter().map(owned).collect()
        };
        let of_space = map(&[
            ("CODEX_API_KEY", "space"),
            ("GH_TOKEN", "space"),
            ("NPM_TOKEN", "space"),
            ("GIT_AUTHOR_NAME", "Space"),
            ("GIT_AUTHOR_EMAIL", "space@example.com"),
            ("JJ_USER", "Space"),
            ("JJ_EMAIL", "space@example.com"),
        ]);
        let kept = |own: &[&str]| -> Result<BTreeMap<String, String>> {
            let own: Vec<_> = own.iter().map(|name| (*name).to_owned()).collect();
            let mut env = of_space.clone();
            keep_own(&mut env, &own, |name| {
                (name != "DOCS_TOKEN").then(|| format!("own {name}"))
            })?;
            Ok(env)
        };
        assert_eq!(kept(&[]).unwrap(), of_space);
        let env = kept(&["NPM_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN"]).unwrap();
        for gone in ["NPM_TOKEN", "CODEX_API_KEY", "CLAUDE_CODE_OAUTH_TOKEN"] {
            assert!(!env.contains_key(gone), "{gone}");
        }
        assert_eq!(env["GH_TOKEN"], "space");
        let env = kept(&["GIT_AUTHOR_NAME"]).unwrap();
        assert_eq!(env["JJ_USER"], "own GIT_AUTHOR_NAME");
        assert_eq!(env["JJ_EMAIL"], "space@example.com");
        let env = kept(&["GIT_AUTHOR_EMAIL"]).unwrap();
        assert_eq!(env["JJ_EMAIL"], "own GIT_AUTHOR_EMAIL");

        assert!(matches!(kept(&["DOCS_TOKEN"]), Err(Error::Io(_))));
        for bad in ["PATH", "LD_PRELOAD", "JJ_USER", ""] {
            assert!(matches!(kept(&[bad]), Err(Error::ConfigInvalid { .. })));
        }
    }

    #[test]
    fn the_run_on_a_node_names_the_workspace_and_fits_its_limit() {
        let program = |count: usize| vec!["x".to_owned(); count];
        let shell = remote_argv("work", None, &[], &[]).unwrap();
        let expected = "kleya space exec --ws main --no-watch work";
        assert_eq!(shell.as_slice().join(" "), expected);
        let run = remote_argv("work", Some("agent-1"), &[], &program(2)).unwrap();
        let expected = "kleya space exec --ws agent-1 --no-watch work -- x x";
        assert_eq!(run.as_slice().join(" "), expected);
        let own = ["GH_TOKEN".to_owned(), "NPM_TOKEN".to_owned()];
        let run = remote_argv("work", None, &own, &program(1)).unwrap();
        let expected = "kleya space exec --ws main --no-watch --own-variable GH_TOKEN \
                        --own-variable NPM_TOKEN work -- x";
        assert_eq!(run.as_slice().join(" "), expected);
        let room = ARGV_MAX_LEN - 8;
        for (count, fits) in [(room - 1, true), (room, true), (room + 1, false)] {
            assert_eq!(remote_argv("w", None, &[], &program(count)).is_ok(), fits);
        }
    }

    #[test]
    fn the_login_shell_is_a_program() {
        let shell = login_shell();
        assert!(Path::new(&shell[0]).exists(), "{shell:?}");
        assert_eq!(shell[1..], ["-l"]);
    }
}
