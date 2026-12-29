//! Which machine settings of a Node keep a Library from working there.

use super::{
    bundle::Library,
    harness::{config_names, render, NodePaths},
    names::HarnessId,
};
use crate::RemoteMachine;
use kleya_core::Result;
use std::collections::BTreeSet;

/// What the settings of a machine manage there: variables by their name, and files by their path
/// below the home directory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Managed {
    /// Names of environment variables that have a value.
    pub variables: BTreeSet<String>,
    /// Paths as they were written, which can have more than one spelling.
    pub files: BTreeSet<String>,
}

impl From<&RemoteMachine> for Managed {
    fn from(machine: &RemoteMachine) -> Self {
        Self {
            variables: machine.env.keys().cloned().collect(),
            files: machine.files.keys().cloned().collect(),
        }
    }
}

/// Every directory that leads to `path`, without the home directory.
pub fn directories_to(path: &str) -> impl Iterator<Item = &str> {
    path.match_indices('/').map(|(at, _)| &path[..at])
}

/// Variables of the machine settings that move the files of one of `harnesses`.
pub fn moved<'a>(
    harnesses: &'a [HarnessId],
    machine: &'a Managed,
) -> impl Iterator<Item = &'static str> + 'a {
    let variables = harnesses
        .iter()
        .flat_map(|harness| harness.directory_variables().iter().copied());
    let all = ["HOME"].into_iter().chain(variables);
    all.filter(|name| machine.variables.contains(*name))
}

/// Files of the machine settings that are, or stand in the way of, one of `paths`. Names that
/// differ only by case are one file on most Macs, and count as one everywhere.
pub fn managed<'a>(paths: impl Iterator<Item = &'a str>, machine: &Managed) -> Vec<String> {
    let mut names: BTreeSet<&str> = BTreeSet::new();
    for path in paths {
        names.insert(path);
        names.extend(config_names(path).unwrap_or_default());
    }
    let ways: BTreeSet<&str> = names.iter().copied().flat_map(directories_to).collect();
    let managed = machine.files.iter().filter(|file| {
        // Written as in the document, which can have more than one spelling of a path.
        let file: Vec<_> = file
            .split('/')
            .filter(|part| !matches!(*part, "" | "."))
            .collect();
        let file = file.join("/").to_ascii_lowercase();
        names.contains(file.as_str()) || ways.contains(file.as_str())
    });
    managed.cloned().collect()
}

/// The variables and files of `machine` with which every Node would refuse `library`.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if the Library cannot be written for a harness.
pub fn conflicts_with(library: &Library, machine: &RemoteMachine) -> Result<Vec<String>> {
    // Only the text of entries depends on these, and not where a file is.
    let anywhere = NodePaths::new("/home/node", "/home/node/state")?;
    let rendered = render(library, &anywhere)?;
    let machine = Managed::from(machine);
    let files = rendered.files.keys().map(String::as_str);
    let configs = rendered.tables.iter().map(|table| table.files[0]);
    let mut found: Vec<String> = moved(&library.index().harnesses, &machine)
        .map(str::to_owned)
        .collect();
    found.extend(managed(files.chain(configs), &machine));
    debug_assert!(found.len() <= machine.variables.len() + machine.files.len());
    Ok(found)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::library::{assemble, LibraryManifest, LibrarySources};

    /// A Library with one server for Codex and `OpenCode`.
    fn library() -> Library {
        let manifest = serde_json::json!({
            "version": 1, "name": "team", "harnesses": ["codex", "opencode"],
            "mcp": { "local": { "command": "serve" } },
        });
        let manifest: LibraryManifest = serde_json::from_value(manifest).unwrap();
        assemble(&manifest, LibrarySources::default()).unwrap().0
    }

    #[test]
    fn each_variable_of_a_harness_excludes_only_that_harness() {
        let mut count = 0;
        for harness in HarnessId::ALL {
            for name in harness.directory_variables() {
                count += 1;
                let text = serde_json::json!({ "version": 1, "env": { *name: "x" } });
                let machine = RemoteMachine::parse(text.to_string().as_bytes()).unwrap();
                let machine = Managed::from(&machine);
                let others = HarnessId::ALL.into_iter().filter(|other| *other != harness);
                let others: Vec<_> = others.collect();
                assert_eq!(moved(&[harness], &machine).collect::<Vec<_>>(), [*name]);
                assert_eq!(moved(&others, &machine).count(), 0, "{name}");
            }
        }
        assert!(count >= 8, "{count}");
    }

    #[test]
    fn settings_that_every_node_would_refuse_are_found_without_one() {
        let found = |text: &str| {
            let machine = RemoteMachine::parse(text.as_bytes()).unwrap();
            conflicts_with(&library(), &machine).unwrap()
        };
        for (settings, conflicts) in [
            (r#""env":{"HOME":"/x"}"#, &["HOME"][..]),
            (
                r#""env":{"XDG_CONFIG_HOME":"/x","CODEX_HOME":"/x"}"#,
                &["CODEX_HOME", "XDG_CONFIG_HOME"],
            ),
            // The other name of the file that `OpenCode` reads, and what is in its way.
            (
                r#""files":{".config/opencode/opencode.jsonc":"{}"}"#,
                &[".config/opencode/opencode.jsonc"],
            ),
            (
                r#""env":{"CODEX_HOME":"/x"},"files":{".config/OpenCode":"x"}"#,
                &["CODEX_HOME", ".config/OpenCode"],
            ),
            // Of a harness that the Library leaves out, and another file.
            (
                r#""env":{"GROK_HOME":"/x"},"files":{".config/opencode/theme":"x"}"#,
                &[],
            ),
        ] {
            let text = format!(r#"{{"version":1,{settings}}}"#);
            assert_eq!(found(&text), conflicts, "{text}");
        }
        assert_eq!(found(r#"{"version":1}"#), [""; 0]);
    }
}
