//! `kleya library start-server`: become an MCP server that gets a secret.
//!
//! A harness starts this without a terminal. stdout belongs to the server, and nobody is asked.

use super::{here::SETS, home, invalid, repository::is_program};
use crate::{creds::SecretStore, output, session::is_for_a_server};
use kleya_core::{Error, Result, SecretName};
use kleya_ipc::forbid_core_dumps;
use library_store::allowed_start;
use node_core::library::{
    harness::{Program, ProgramSecret},
    LibraryServerName,
};
use std::{
    ffi::{OsStr, OsString},
    os::unix::process::CommandExt as _,
    path::{Path, PathBuf},
    process::Command,
};
use zeroize::Zeroizing;

/// Each of these says that `npm`, `npx` or a program like them has started the harness.
const NPM_MARKS: [&str; 2] = ["npm_command", "npm_lifecycle_event"];
/// What such a program also sets from the files of a project. `node-options` in an `.npmrc` becomes
/// `NODE_OPTIONS`, which can run code in the server.
const NPM_SETS: [&str; 4] = ["EDITOR", "INIT_CWD", "NODE_OPTIONS", "NODE_PATH"];

/// Replace this process by the server `server` of the set `set`. Returns only if that fails: with
/// [`Error::UserAborted`] if macOS would have to ask, and otherwise with
/// [`Error::ConfigInvalid`]. No error has a value.
pub(crate) fn start_server(set: &str, server: &str) -> Error {
    match prepare(set, server) {
        Ok(mut command) => {
            let error = command.exec();
            invalid(format!("the server '{server}' cannot be started: {error}"))
        }
        Err(error @ (Error::UserAborted | Error::ConfigInvalid { .. })) => error,
        Err(error) => invalid(error.to_string()),
    }
}

fn prepare(set: &str, server: &str) -> Result<Command> {
    forbid_core_dumps()?;
    let name = LibraryServerName::new(server)?;
    let home = home()?;
    let start = allowed_start(&home, &home.join(SETS), set, &name)?;
    if !start.directory.is_dir() {
        return Err(invalid(format!(
            "the directory {} of the server '{name}' is not there",
            start.directory.display()
        )));
    }
    let inherited = Inherited::new(std::env::vars_os());
    let mut command = Command::new(find(&start.program, &inherited.search_path)?);
    command.args(&start.program.args);
    // Values for other servers, and what `npm` says about the project.
    for name in &inherited.unwanted {
        command.env_remove(name);
    }
    command
        .env("PATH", &inherited.search_path)
        .env("PWD", &start.directory)
        .envs(&start.program.env)
        .current_dir(&start.directory);
    for one in &start.program.secrets {
        let value = if start.from_environment {
            from_environment(one)?
        } else {
            stored(&SecretStore::open_default()?, &one.secret)?
        };
        command.env(&one.name, value.as_str());
    }
    Ok(command)
}

/// The value that `kleya library run` has given to the harness.
fn from_environment(one: &ProgramSecret) -> Result<Zeroizing<String>> {
    let value = std::env::var(one.variable.as_str()).map(Zeroizing::new);
    let value = value.ok().filter(|value| !value.is_empty());
    value.ok_or_else(|| {
        invalid(format!(
            "the harness has not passed on the credential {}",
            one.secret
        ))
    })
}

fn stored(store: &SecretStore, name: &SecretName) -> Result<Zeroizing<String>> {
    let info = store
        .info(name)?
        .ok_or_else(|| invalid(format!("{name} is not stored on this machine any more")))?;
    let value = store.value(&info, false);
    if matches!(value, Err(Error::UserAborted)) {
        output::hint(format_args!(
            "macOS has to ask whether this version of kleya may read {name}. Run kleya library \
             status --here in a terminal window on this Mac"
        ));
    }
    Ok(Zeroizing::new(value?.expose().to_owned()))
}

/// What the harness has in its environment and the server must not get as it is.
struct Inherited {
    search_path: OsString,
    unwanted: Vec<OsString>,
}

impl Inherited {
    fn new(variables: impl Iterator<Item = (OsString, OsString)>) -> Self {
        let mut names = Vec::new();
        let mut search_path = OsString::new();
        for (name, value) in variables {
            if name == "PATH" {
                search_path = value;
            } else {
                names.push(name);
            }
        }
        // `npx` in a project exports the settings of its `.npmrc`. Without it, the same name can
        // only be a setting of the operator.
        let is_below_npm = names
            .iter()
            .any(|name| NPM_MARKS.iter().any(|mark| name == mark));
        names.retain(|name| {
            let Some(name) = name.to_str() else {
                return false;
            };
            let is_from_npm = NPM_SETS.contains(&name) || name.starts_with("npm_");
            is_for_a_server(name) || is_below_npm && is_from_npm
        });
        Self {
            search_path: without_projects(&search_path),
            unwanted: names,
        }
    }
}

/// `search_path` without directories that depend on where the harness runs: relative ones, and
/// those that `npm` adds for the packages of a project.
pub(super) fn without_projects(search_path: &OsStr) -> OsString {
    let kept = std::env::split_paths(search_path)
        .filter(|path| path.is_absolute() && !path.ends_with("node_modules/.bin"));
    // Each comes from such a list, so none has a colon.
    std::env::join_paths(kept).unwrap_or_default()
}

/// The path of the command of the server.
fn find(program: &Program, search_path: &OsStr) -> Result<PathBuf> {
    if program.command.contains('/') {
        return Ok(PathBuf::from(&program.command));
    }
    // Of an empty list, `split_paths` makes one entry for the current directory.
    let directories = std::env::split_paths(search_path).filter(|path| path.is_absolute());
    let mut paths = directories.map(|path| path.join(&program.command));
    let found = paths.find(|path: &PathBuf| is_program(Path::new(path)));
    found.ok_or_else(|| invalid(format!("the command '{}' is not in PATH", program.command)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::creds::{
        store_tests::{name, value, variable},
        KeychainFake,
    };

    #[test]
    fn a_keychain_that_would_ask_gives_nothing_and_does_not_ask() {
        let tmp = tempfile::tempdir().unwrap();
        let fake = KeychainFake::default();
        let store = SecretStore::at(tmp.path().join("creds"), Some(Box::new(fake.clone())));
        let refused = stored(&store, &name("docs")).unwrap_err();
        assert!(matches!(refused, Error::ConfigInvalid { .. }), "{refused}");
        let (variable, value) = (variable("DOCS_TOKEN"), value("marker-value-0815"));
        store.store(&name("docs"), variable, value, 7).unwrap();
        let given = stored(&store, &name("docs")).unwrap();
        assert_eq!(given.as_str(), "marker-value-0815");
        *fake.asks.borrow_mut() = true;
        let refused = stored(&store, &name("docs")).unwrap_err();
        assert!(matches!(refused, Error::UserAborted), "{refused}");
    }

    #[test]
    fn a_server_gets_nothing_that_a_project_has_set_through_npm() {
        let variables = |more: &[&str]| {
            let names = [
                "KLEYA_MCP_A__TOKEN",
                "npm_config_registry",
                "EDITOR",
                "INIT_CWD",
                "NODE_OPTIONS",
                "NODE_PATH",
                "HOME",
            ];
            let names = names
                .iter()
                .chain(more)
                .map(|name| (name.into(), "x".into()));
            let path = "/p/node_modules/.bin:/a:.:rel:/b/node_modules/.bin/:/c";
            let all: Vec<(OsString, OsString)> =
                names.chain([("PATH".into(), path.into())]).collect();
            Inherited::new(all.into_iter())
        };
        let own = variables(&[]);
        assert_eq!(own.search_path, "/a:/c");
        assert_eq!(own.unwanted, ["KLEYA_MCP_A__TOKEN"]);
        for mark in NPM_MARKS {
            let unwanted = [
                "KLEYA_MCP_A__TOKEN",
                "npm_config_registry",
                "EDITOR",
                "INIT_CWD",
                "NODE_OPTIONS",
                "NODE_PATH",
                mark,
            ];
            assert_eq!(variables(&[mark]).unwanted, unwanted);
        }
    }

    #[test]
    fn without_a_path_no_program_of_the_current_directory_is_found() {
        // The tests of a crate run in its directory, which has this program.
        let tmp = tempfile::Builder::new().tempfile_in(".").unwrap();
        let mode = std::os::unix::fs::PermissionsExt::from_mode(0o700);
        std::fs::set_permissions(tmp.path(), mode).unwrap();
        let program = Program {
            command: tmp.path().file_name().unwrap().to_str().unwrap().to_owned(),
            args: Vec::new(),
            env: std::collections::BTreeMap::new(),
            secrets: Vec::new(),
            directory: None,
        };
        for search_path in ["", ".", ":"] {
            find(&program, search_path.as_ref()).unwrap_err();
        }
        let here = std::env::current_dir().unwrap();
        let found = find(&program, here.as_os_str()).unwrap();
        assert_eq!(found, here.join(&program.command));
    }
}
