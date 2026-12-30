//! What one process of a harness gets from `kleya library run`, without a file in its own places.

use super::{
    claude_code, codex, copy_skills, opencode,
    project::{opencode as opencode_file, whole_file},
    servers_of, ConfigFormat, FileSource, NodePaths, Reader, Receivers, Rendered, RenderedFile,
    RivalFile,
};
use crate::{
    config_invalid,
    library::{
        config::to_toml_line,
        names::{HarnessId, LibraryServerName},
        Library,
    },
};
use kleya_core::{Error, Result};
use serde_json::Value;
use std::collections::BTreeMap;

/// Name of the plugin for one process of Claude Code. Its skills are called `<this>:<name>` there.
pub const RUN_PLUGIN: &str = "kleya-library-run";
/// The variable that names one more directory with settings of `OpenCode` 1.
const OPENCODE_VARIABLE: &str = "OPENCODE_CONFIG_DIR";
const PLUGIN_DIRECTORY: &str = "plugin";
const OPENCODE_DIRECTORY: &str = "opencode";

const fn codex_file(path: &'static str) -> RivalFile {
    RivalFile {
        path,
        format: ConfigFormat::Toml,
        tables: &[&["mcp_servers"]],
    }
}

const CODEX_USER_FILES: &[RivalFile] = &[
    codex_file(codex::FILES[0]),
    codex_file("/etc/codex/config.toml"),
];
const CODEX_PROJECT_FILES: &[RivalFile] = &[codex_file(codex::FILES[0])];
const OPENCODE_USER_FILES: &[RivalFile] = &[
    opencode_file(opencode::FILES[0]),
    opencode_file(opencode::FILES[1]),
    opencode_file(".config/opencode/config.json"),
    opencode_file(".opencode/opencode.json"),
    opencode_file(".opencode/opencode.jsonc"),
];
const OPENCODE_PROJECT_FILES: &[RivalFile] = &[
    opencode_file("opencode.json"),
    opencode_file("opencode.jsonc"),
    opencode_file(".opencode/opencode.json"),
    opencode_file(".opencode/opencode.jsonc"),
];

/// What a harness needs to have a Library for one process.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RenderedRun {
    /// Files by their path below the state directory of the run.
    pub files: BTreeMap<String, RenderedFile>,
    /// Arguments, which stand before those of the operator.
    pub args: Vec<String>,
    /// A variable of the environment and its value.
    pub variable: Option<(&'static str, String)>,
    /// Servers that the harness merges field by field with one of the same name in
    /// [`merged_files`].
    pub merged: BTreeMap<LibraryServerName, Value>,
}

/// Files whose servers a harness merges with those that it gets for one process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MergedFiles {
    /// Below the home directory, or where [`super::moving_variable`] says. An absolute path is that
    /// of the whole machine.
    pub user: &'static [RivalFile],
    /// Below the current directory and each one above it.
    pub project: &'static [RivalFile],
}

/// The files with which `harness` merges [`RenderedRun::merged`].
#[must_use]
pub const fn merged_files(harness: HarnessId) -> MergedFiles {
    let (user, project) = match harness {
        HarnessId::Codex => (CODEX_USER_FILES, CODEX_PROJECT_FILES),
        HarnessId::Opencode => (OPENCODE_USER_FILES, OPENCODE_PROJECT_FILES),
        HarnessId::Antigravity
        | HarnessId::ClaudeCode
        | HarnessId::Grok
        | HarnessId::Kiro
        | HarnessId::Omp => (&[] as &[_], &[] as &[_]),
    };
    MergedFiles { user, project }
}

/// Render a Library for one process of `harness`. `paths` has the state directory of the run. A
/// server that needs a credential is there only if `receivers` names it.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if the harness cannot get a Library this way, or
/// would get nothing of this one.
pub fn render_run(
    library: &Library,
    paths: &NodePaths,
    harness: HarnessId,
    with_skills: bool,
    receivers: &Receivers,
) -> Result<RenderedRun> {
    // First, because no change of the Library or of the options would help.
    if !matches!(
        harness,
        HarnessId::ClaudeCode | HarnessId::Codex | HarnessId::Opencode
    ) {
        return Err(not_possible(harness));
    }
    let servers = servers_of(library, harness, paths, Reader::Here(&[harness], receivers))?;
    let has_skills = with_skills && !library.index().skills.is_empty();
    refuse(library, harness, (has_skills, !servers.is_empty()))?;
    let skills_in = |directory: &str| {
        let mut rendered = Rendered::default();
        if has_skills {
            copy_skills(library, &format!("{directory}/skills"), &mut rendered);
        }
        rendered.files
    };
    let mut run = RenderedRun::default();
    match harness {
        HarnessId::ClaudeCode => {
            run.files = skills_in(PLUGIN_DIRECTORY);
            let about = (RUN_PLUGIN, "The Kleya Library of this session");
            claude_code::plugin(&servers, about, PLUGIN_DIRECTORY, &mut run.files);
            run.args = vec!["--plugin-dir".into(), paths.below_state(PLUGIN_DIRECTORY)];
        }
        HarnessId::Opencode => {
            run.files = skills_in(OPENCODE_DIRECTORY);
            let table = opencode::table(&servers);
            let file = RenderedFile {
                source: FileSource::Generated(whole_file(&table)?),
                executable: false,
            };
            let path = format!("{OPENCODE_DIRECTORY}/opencode.json");
            run.files.insert(path, file);
            run.variable = Some((OPENCODE_VARIABLE, paths.below_state(OPENCODE_DIRECTORY)));
            run.merged = table.entries;
        }
        HarnessId::Codex => {
            run.merged = codex::table(&servers).entries;
            run.args = codex_arguments(&run.merged)?;
        }
        other => return Err(not_possible(other)),
    }
    debug_assert_ne!(run.args.is_empty(), run.variable.is_none());
    Ok(run)
}

/// Each server as an override of the configuration of Codex.
fn codex_arguments(servers: &BTreeMap<LibraryServerName, Value>) -> Result<Vec<String>> {
    let mut args = Vec::with_capacity(servers.len() * 2);
    for (name, entry) in servers {
        let entry = to_toml_line(entry)
            .ok_or_else(|| config_invalid("a server cannot be written as TOML"))?;
        args.push("-c".into());
        args.push(format!("mcp_servers.{name}={entry}"));
    }
    Ok(args)
}

fn not_possible(harness: HarnessId) -> Error {
    config_invalid(format!(
        "{harness} cannot get a Library for one process. Give it one for this machine or for a \
         project with kleya library use"
    ))
}

/// Refuse a harness that would get less than the operator expects, or nothing.
fn refuse(
    library: &Library,
    harness: HarnessId,
    (has_skills, has_servers): (bool, bool),
) -> Result<()> {
    let index = library.index();
    if !index.harnesses.contains(&harness) {
        return Err(config_invalid(format!(
            "the Library '{}' is not for the harness '{harness}'",
            index.name
        )));
    }
    if harness == HarnessId::Codex && has_skills {
        return Err(config_invalid(
            "codex cannot get the skills of a Library for one process. Add --without-skills to \
             start it with the servers only",
        ));
    }
    if !has_servers && !has_skills {
        return Err(config_invalid(format!(
            "the Library '{}' has nothing for {harness} here: neither a skill nor a server that \
             can start",
            index.name
        )));
    }
    Ok(())
}
