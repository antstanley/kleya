//! Places in a project, and what Kleya writes there.
//!
//! The files of a project belong to a team, so Kleya never merges into one. It writes whole files
//! of its own, each beside a `.gitignore` that keeps it out of the repository.

use super::{ConfigFormat, ConfigTable, FileSource, Receivers, Rendered, RenderedFile};
use crate::{
    config_invalid,
    library::{
        config::ConfigFile,
        names::{HarnessId, LibraryServerName},
        server::{Setting, Transport},
        Library,
    },
};
use kleya_core::Result;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Name of the plugin with the servers of a project. Claude Code would use the plugin of the user
/// in place of one that has its name.
pub const PROJECT_PLUGIN: &str = "kleya-project";
/// Name of a file that is not complete yet. No skill can have it.
pub const TEMPORARY_FILE: &str = ".kleya-library.tmp";
/// The ignore file of Git, which `jj` reads too.
pub const IGNORE_FILE: &str = ".gitignore";
/// The ignore file in a directory that belongs to Kleya as a whole.
pub const IGNORE_ALL: &str = "*\n";
/// First line of what Kleya adds to an ignore file.
pub const IGNORE_BEGIN: &str = "# Kleya library, begin";
const IGNORE_END: &str = "# Kleya library, end";

const OPENCODE_DIRECTORY: &str = ".opencode";
/// What `OpenCode` writes into its directory. It hides them itself only if there is no ignore file.
const OPENCODE_FILES: [&str; 4] = [
    "node_modules",
    "package.json",
    "package-lock.json",
    "bun.lock",
];
/// `OpenCode` writes this key into a file that lacks it, which would then differ from ours.
const OPENCODE_SCHEMA: (&str, &str) = ("$schema", "https://opencode.ai/config.json");

const JSON: ConfigFormat = ConfigFormat::Jsonc;
const MCP_SERVERS: &[&[&str]] = &[&["mcpServers"]];
const OPENCODE_KEYS: &[&[&str]] = &[&["mcp", "servers"], &["mcp"]];

/// Another file of a project in which a harness looks for servers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RivalFile {
    /// Its path below the root of the project.
    pub path: &'static str,
    /// Its syntax.
    pub format: ConfigFormat,
    /// Keys that lead to each table with servers.
    pub tables: &'static [&'static [&'static str]],
}

const fn json(path: &'static str) -> RivalFile {
    RivalFile {
        path,
        format: JSON,
        tables: MCP_SERVERS,
    }
}

pub(super) const fn opencode(path: &'static str) -> RivalFile {
    RivalFile {
        path,
        format: JSON,
        tables: OPENCODE_KEYS,
    }
}

const GROK_RIVALS: &[RivalFile] = &[json(".mcp.json"), json(".cursor/mcp.json")];
const OMP_RIVALS: &[RivalFile] = &[
    json(".omp/.mcp.json"),
    json(".claude/.mcp.json"),
    json(".claude/mcp.json"),
    RivalFile {
        path: ".codex/config.toml",
        format: ConfigFormat::Toml,
        tables: &[&["mcp_servers"]],
    },
    opencode(".opencode/opencode.json"),
    opencode(".opencode/opencode.jsonc"),
    opencode("opencode.json"),
    opencode("opencode.jsonc"),
    json("mcp.json"),
    json(".mcp.json"),
];
const OPENCODE_RIVALS: &[RivalFile] = &[opencode("opencode.json"), opencode("opencode.jsonc")];

/// The files where `harness` finds servers in a project, besides the one of Kleya. A server there
/// would be hidden by one of the same name. Claude Code loads both, because ours is in a plugin.
#[must_use]
pub const fn rival_files(harness: HarnessId) -> &'static [RivalFile] {
    match harness {
        HarnessId::Antigravity | HarnessId::ClaudeCode | HarnessId::Codex | HarnessId::Kiro => &[],
        HarnessId::Grok => GROK_RIVALS,
        HarnessId::Omp => OMP_RIVALS,
        HarnessId::Opencode => OPENCODE_RIVALS,
    }
}

/// The other name that the configuration file at `path` can have in a project.
#[must_use]
pub fn other_project_name(path: &str) -> Option<&'static str> {
    (path == HarnessId::Opencode.servers_file(super::Scope::Project))
        .then_some(".opencode/opencode.jsonc")
}

/// Turn the tables into files of their own, and add the ignore files.
pub(super) fn finish(mut rendered: Rendered) -> Result<Rendered> {
    for table in std::mem::take(&mut rendered.tables) {
        let path = table.harness.servers_file(super::Scope::Project);
        let file = RenderedFile {
            source: FileSource::Generated(whole_file(&table)?),
            executable: false,
        };
        rendered.files.insert(path.to_owned(), file);
        let (directory, name) = path.rsplit_once('/').unwrap_or_default();
        debug_assert_ne!(directory, "", "{path}");
        rendered.ignores.insert(
            format!("{directory}/{IGNORE_FILE}"),
            ignore_lines(directory, name),
        );
    }
    let own: BTreeSet<String> = rendered
        .files
        .keys()
        .filter_map(|path| Some(own_directory(path)?.to_owned()))
        .collect();
    for directory in own {
        let file = RenderedFile {
            source: FileSource::Generated(IGNORE_ALL.into()),
            executable: false,
        };
        let path = format!("{directory}/{IGNORE_FILE}");
        let replaced = rendered.files.insert(path, file);
        debug_assert!(replaced.is_none(), "no skill has a name with a dot");
    }
    Ok(rendered)
}

/// The directory of the skill or plugin that has the file at `path`.
fn own_directory(path: &str) -> Option<&str> {
    let directory = super::directory_of(path);
    (directory != path).then_some(directory)
}

/// The lines for the ignore file in `directory`, where `name` is a file of Kleya. They name nothing
/// else, so that a file that somebody adds there later is not hidden.
fn ignore_lines(directory: &str, name: &str) -> String {
    let mut names = vec![name, TEMPORARY_FILE, IGNORE_FILE];
    if directory == OPENCODE_DIRECTORY {
        names.extend(OPENCODE_FILES);
    }
    let names = names.join("\n/");
    format!("{IGNORE_BEGIN}\n/{names}\n{IGNORE_END}\n")
}

/// A configuration file with nothing but the servers of a table.
pub(super) fn whole_file(table: &ConfigTable) -> Result<String> {
    let refused = |_| config_invalid("a server cannot be written");
    if table.format == JSON {
        // Not through the editor, which knows no value outside of the table.
        let mut value = Value::Object(serde_json::Map::new());
        if table.harness == HarnessId::Opencode {
            value[OPENCODE_SCHEMA.0] = OPENCODE_SCHEMA.1.into();
        }
        let mut at = &mut value;
        for key in table.keys {
            at = &mut at[*key];
        }
        let entries = table.entries.iter();
        *at = entries
            .map(|(name, entry)| (name.to_string(), entry.clone()))
            .collect();
        return Ok(format!("{value:#}\n"));
    }
    let mut file = ConfigFile::open(None, table.format, table.keys).map_err(refused)?;
    for (name, entry) in &table.entries {
        let fields = entry.as_object().cloned().unwrap_or_default();
        file.set(name, &[], &fields).map_err(refused)?;
    }
    let bytes = file.finish().map_err(refused)?;
    String::from_utf8(bytes).map_err(|_| config_invalid("a server is not UTF-8"))
}

impl Rendered {
    /// What nobody else may have in a project: the directory of each skill and plugin, and every
    /// other file.
    #[must_use]
    pub fn project_paths(&self) -> BTreeSet<String> {
        let files = self.files.keys().map(|path| super::directory_of(path));
        let ignores = self.ignores.keys().map(String::as_str);
        files.chain(ignores).map(str::to_owned).collect()
    }
}

/// The servers that `harness` gets in a project.
#[must_use]
pub fn project_servers(
    library: &Library,
    harness: HarnessId,
    receivers: &Receivers,
) -> BTreeSet<LibraryServerName> {
    let reader = super::Reader::Project(&[], receivers);
    let servers = library.index().servers.iter();
    let servers = servers.filter(|(name, entry)| reader.reads(harness, name, entry));
    servers.map(|(name, _)| name.clone()).collect()
}

/// Servers in the files of Codex and `OpenCode` that OMP does not get from its own file. It reads
/// theirs too.
#[must_use]
pub fn servers_that_omp_finds(
    library: &Library,
    harnesses: &[HarnessId],
    receivers: &Receivers,
) -> BTreeSet<LibraryServerName> {
    let of = |harness| {
        let is_in_use = harnesses.contains(&harness);
        let servers = is_in_use.then(|| project_servers(library, harness, receivers));
        servers.unwrap_or_default()
    };
    let mut found = of(HarnessId::Codex);
    found.extend(of(HarnessId::Opencode));
    &found - &of(HarnessId::Omp)
}

/// Refuse what is harmless in the file of its harness, but not where another program reads it.
pub(super) fn check(
    library: &Library,
    harnesses: &[HarnessId],
    receivers: &Receivers,
) -> Result<()> {
    let index = library.index();
    if index
        .skills
        .keys()
        .any(|name| name.as_str() == PROJECT_PLUGIN)
    {
        return Err(config_invalid(format!(
            "a Library with a skill called '{PROJECT_PLUGIN}' cannot be used in a project, \
             because the plugin with its servers has this name there"
        )));
    }
    // The file has no literal of a server that `kleya` starts.
    let found = servers_that_omp_finds(library, harnesses, receivers);
    for name in &found - &receivers.started {
        let settings: Vec<(String, &Setting)> = match &index.servers[&name].server.transport {
            Transport::Stdio { env, .. } => settings_of(env),
            Transport::Http { headers, .. } => settings_of(headers),
        };
        let is_command =
            |value: &Setting| matches!(value, Setting::Literal(text) if text.starts_with('!'));
        if let Some((key, _)) = settings.iter().find(|(_, value)| is_command(value)) {
            return Err(config_invalid(format!(
                "the value of {key} of the server '{name}' begins with '!'. In a project, omp \
                 also reads the files of codex and opencode, and would run it as a command"
            )));
        }
    }
    Ok(())
}

fn settings_of<K: ToString>(all: &BTreeMap<K, Setting>) -> Vec<(String, &Setting)> {
    all.iter()
        .map(|(key, value)| (key.to_string(), value))
        .collect()
}
