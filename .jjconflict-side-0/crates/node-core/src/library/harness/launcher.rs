//! What a harness must start or call for a server, before it is written in the form of a harness.

use super::NodePaths;
use crate::config_invalid;
use crate::library::{
    index::IndexedServer,
    literal::{self, PLUGIN_ROOT},
    names::{HarnessId, LibraryServerName, LibraryVariable},
    server::{split_plugin_cwd, Setting, Transport},
};
use kleya_core::{Blake3Digest, Result};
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
    match &entry.server.transport {
        Transport::Http { url, headers, .. } => Ok(Resolved::Http {
            url: url.clone(),
            headers: literals(headers.iter().map(|(name, value)| (name.as_str(), value))),
            credentials: credentials
                .into_iter()
                .map(|c| (c.name.to_owned(), c.variable))
                .collect(),
        }),
        Transport::Stdio {
            command,
            args,
            env,
            cwd,
            ..
        } => {
            let plugin = entry.plugin.as_ref().map(|label| PluginPaths {
                root: format!("{}/plugins/{label}", paths.contents(digest)),
                data: paths.plugin_data(label),
            });
            let mut env = literals(env.iter().map(|(name, value)| (name.as_str(), value)));
            let mut args = args.clone();
            let mut command = command.clone();
            let mut directory = cwd.as_ref().map(|cwd| format!("{}/{cwd}", paths.home));
            if let Some(plugin) = &plugin {
                args = args.iter().map(|arg| plugin.expand(arg)).collect();
                for value in env.values_mut() {
                    *value = plugin.expand(value);
                }
                env.insert("PLUGIN_ROOT".into(), plugin.root.clone());
                env.insert("PLUGIN_DATA".into(), plugin.data.clone());
                if let Some(file) = command.strip_prefix("./") {
                    command = format!("{}/{file}", plugin.root);
                }
                directory = Some(plugin_directory(plugin, cwd.as_deref())?);
            }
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
    }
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
