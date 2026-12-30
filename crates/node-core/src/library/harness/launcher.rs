//! What a harness must start or call for a server, before it is written in the form of a harness.

use super::NodePaths;
use crate::config_invalid;
use crate::library::{
    index::IndexedServer,
    literal::{self, PLUGIN_ROOT},
    names::{HarnessId, LibraryServerName, LibraryVariable},
    server::{split_plugin_cwd, Setting, Transport},
    Library,
};
use kleya_core::{Blake3Digest, Result, SecretName};
use std::collections::BTreeMap;

/// Runs the script of the launcher.
pub(super) const SHELL: &str = "/bin/sh";

/// A server with the absolute paths of a Node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Resolved {
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        /// Variables that the launcher reads.
        variables: Vec<LibraryVariable>,
    },
    Http {
        url: String,
        headers: BTreeMap<String, String>,
        /// The variable for the whole value of each header with a credential.
        credentials: BTreeMap<String, LibraryVariable>,
    },
}

/// A server with a program, before a harness or `kleya` starts it.
struct Plain {
    command: String,
    args: Vec<String>,
    /// Literal values only.
    env: BTreeMap<String, String>,
    /// None for the directory of whoever starts it.
    directory: Option<String>,
}

/// A program that `kleya library start-server` starts for a harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Program {
    /// Name on the `PATH`, or an absolute path.
    pub command: String,
    /// Arguments.
    pub args: Vec<String>,
    /// Variables with public values.
    pub env: BTreeMap<String, String>,
    /// Variables that get a secret.
    pub secrets: Vec<ProgramSecret>,
    /// Its working directory, if its definition or its plugin gives it one.
    pub directory: Option<String>,
}

/// A variable of a program that gets a secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgramSecret {
    /// The variable that the program reads.
    pub name: String,
    /// The secret.
    pub secret: SecretName,
    /// The variable that has the value in the environment of a harness, if one has it.
    pub variable: LibraryVariable,
}

/// What starts the server `name` with stored secrets. None if it is not in the Library, or if
/// a harness reaches it through a URL.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if the server cannot be expressed.
pub fn program_of(
    library: &Library,
    name: &LibraryServerName,
    paths: &NodePaths,
) -> Result<Option<Program>> {
    let Some(entry) = library.index().servers.get(name) else {
        return Ok(None);
    };
    let Some(plain) = plain(entry, library.digest(), paths)? else {
        return Ok(None);
    };
    let credentials = entry.server.credentials(name)?;
    let secrets = credentials.into_iter().map(|one| ProgramSecret {
        name: one.name.to_owned(),
        secret: one.source.credential.clone(),
        variable: one.variable,
    });
    Ok(Some(Program {
        command: plain.command,
        args: plain.args,
        env: plain.env,
        secrets: secrets.collect(),
        directory: plain.directory,
    }))
}

/// Directories of the plugin that a server comes from.
struct PluginPaths {
    root: String,
    data: String,
}

impl PluginPaths {
    fn expand(&self, value: &str) -> String {
        literal::expand(value, &self.root, &self.data)
    }
}

/// Resolve a server for one harness. OMP gets the launcher for every server with literals in
/// `env`, because its adapter sets them in front of it.
pub(super) fn resolve(
    harness: HarnessId,
    name: &LibraryServerName,
    entry: &IndexedServer,
    digest: &Blake3Digest,
    paths: &NodePaths,
) -> Result<Resolved> {
    let credentials = entry.server.credentials(name)?;
    if let Transport::Http { url, headers, .. } = &entry.server.transport {
        return Ok(Resolved::Http {
            url: url.clone(),
            headers: literals(headers.iter().map(|(name, value)| (name.as_str(), value))),
            credentials: credentials
                .into_iter()
                .map(|c| (c.name.to_owned(), c.variable))
                .collect(),
        });
    }
    let plain = plain(entry, digest, paths)?;
    let plain = plain.ok_or_else(|| config_invalid("a server has neither a command nor a url"))?;
    let Plain {
        mut command,
        mut args,
        env,
        directory,
    } = plain;
    let secrets: Vec<_> = credentials.iter().map(|c| (c.name, &c.variable)).collect();
    let has_prefix = harness == HarnessId::Omp && !env.is_empty();
    if !secrets.is_empty() || directory.is_some() || has_prefix {
        args = launch(&secrets, directory, command, args);
        command = SHELL.into();
    }
    Ok(Resolved::Stdio {
        command,
        args,
        env,
        variables: credentials.into_iter().map(|c| c.variable).collect(),
    })
}

/// The program of a server with the absolute paths of this machine, or none if it has a URL.
fn plain(entry: &IndexedServer, digest: &Blake3Digest, paths: &NodePaths) -> Result<Option<Plain>> {
    let Transport::Stdio {
        command,
        args,
        env,
        cwd,
        ..
    } = &entry.server.transport
    else {
        return Ok(None);
    };
    let mut plain = Plain {
        command: command.clone(),
        args: args.clone(),
        env: literals(env.iter().map(|(name, value)| (name.as_str(), value))),
        directory: cwd.as_ref().map(|cwd| format!("{}/{cwd}", paths.home)),
    };
    if let Some(label) = &entry.plugin {
        let plugin = PluginPaths {
            root: format!("{}/plugins/{label}", paths.contents(digest)),
            data: paths.plugin_data(label),
        };
        plain.args = args.iter().map(|arg| plugin.expand(arg)).collect();
        for value in plain.env.values_mut() {
            *value = plugin.expand(value);
        }
        if let Some(file) = command.strip_prefix("./") {
            plain.command = format!("{}/{file}", plugin.root);
        }
        plain.directory = Some(plugin_directory(&plugin, cwd.as_deref())?);
        plain.env.insert("PLUGIN_ROOT".into(), plugin.root);
        plain.env.insert("PLUGIN_DATA".into(), plugin.data);
    }
    Ok(Some(plain))
}

fn literals<'a>(
    settings: impl Iterator<Item = (&'a str, &'a Setting)>,
) -> BTreeMap<String, String> {
    let literals = settings.filter_map(|(name, value)| match value {
        Setting::Literal(text) => Some((name.to_owned(), text.clone())),
        Setting::Credential(_) => None,
    });
    literals.collect()
}

/// The working directory of a plugin's server, which is the plugin's root unless it names one.
fn plugin_directory(plugin: &PluginPaths, cwd: Option<&str>) -> Result<String> {
    let (base, below) = split_plugin_cwd(cwd.unwrap_or(PLUGIN_ROOT))
        .ok_or_else(|| config_invalid("the cwd of a plugin is invalid"))?;
    let base = plugin.expand(base);
    debug_assert!(base.starts_with('/'));
    Ok(if below.is_empty() {
        base
    } else {
        format!("{base}/{below}")
    })
}

/// Arguments of `/bin/sh` that set each credential and the directory, and start the command.
///
/// The script never contains `$` and the name of a variable. Grok Build replaces that by the value
/// before the shell sees it, which would show the secret in the process list and run it as text.
fn launch(
    secrets: &[(&str, &LibraryVariable)],
    directory: Option<String>,
    command: String,
    args: Vec<String>,
) -> Vec<String> {
    let exports = secrets.iter().map(|(name, variable)| {
        format!(
            "if printenv {variable} >/dev/null; then \
             export {name}=\"$(printenv {variable})\"; fi; "
        )
    });
    let mut script: String = exports.collect();
    script += if directory.is_some() {
        "cd \"$1\" && shift && exec \"$@\""
    } else {
        "exec \"$@\""
    };
    let mut launched = vec!["-c".to_owned(), script, "sh".to_owned()];
    launched.extend(directory);
    launched.push(command);
    launched.extend(args);
    debug_assert!(launched.len() >= 4);
    launched
}
