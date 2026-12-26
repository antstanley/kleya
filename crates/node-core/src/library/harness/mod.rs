//! One adapter for each coding harness: from a Library to the files and entries that it reads.
//!
//! An adapter is a pure function. It writes the name of a credential's variable, never a value.

mod antigravity;
mod claude_code;
mod codex;
mod grok;
mod launcher;
mod opencode;

use super::{
    bundle::Library,
    literal::{self, Placeholders},
    names::{HarnessId, LibraryLabel, LibraryServerName},
};
use crate::config_invalid;
use kleya_core::{model::primitives::LIBRARY_RESERVED_NAME, Blake3Digest, Result};
use launcher::Resolved;
use serde_json::Value;
use std::collections::BTreeMap;

/// Directory for skills that most harnesses read, below the home directory.
pub const SHARED_SKILLS: &str = ".agents/skills";

/// Directories of a Node that adapters write into entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodePaths {
    home: String,
    state_dir: String,
}

impl NodePaths {
    /// Accept the home directory of the development user and the state directory of `kleya-noded`.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] for a path that is not absolute and
    /// normalized, or that a harness would expand.
    pub fn new(home: &str, state_dir: &str) -> Result<Self> {
        for path in [home, state_dir] {
            let parts = path.strip_prefix('/').map(|below| below.split('/'));
            let normal = |mut parts: std::str::Split<'_, char>| {
                parts.all(|part| !matches!(part, "" | "." | ".."))
            };
            if !parts.is_some_and(normal) {
                return Err(config_invalid(
                    "a directory of the Node is not an absolute path",
                ));
            }
            literal::check("a directory of the Node", path, Placeholders::Refused)?;
        }
        Ok(Self {
            home: home.to_owned(),
            state_dir: state_dir.to_owned(),
        })
    }

    /// Where the contents of the Library with this digest are.
    #[must_use]
    pub fn contents(&self, digest: &Blake3Digest) -> String {
        format!("{}/library/{digest}", self.state_dir)
    }

    /// The data directory of a plugin, which survives an update.
    #[must_use]
    pub fn plugin_data(&self, label: &LibraryLabel) -> String {
        format!("{}/library/data/{label}", self.state_dir)
    }
}

/// Where the bytes of a file come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileSource {
    /// A file of the bundle, by its path in the index.
    Bundle(String),
    /// Text that the adapter wrote.
    Generated(String),
}

/// A file that belongs to Kleya as a whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedFile {
    /// Its contents.
    pub source: FileSource,
    /// Whether its owner can execute it.
    pub executable: bool,
}

/// Syntax of a configuration file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigFormat {
    /// JSON, in which some harnesses allow comments.
    Jsonc,
    /// TOML.
    Toml,
}

/// The table for MCP servers in a configuration file that also holds the user's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigTable {
    /// The harness that reads it.
    pub harness: HarnessId,
    /// Possible paths below the home directory. The first is for a new file. At most one exists.
    pub files: &'static [&'static str],
    /// Syntax.
    pub format: ConfigFormat,
    /// Keys that lead to the table.
    pub keys: &'static [&'static str],
    /// Entry of each server.
    pub entries: BTreeMap<LibraryServerName, Value>,
}

/// Everything that a Library writes on a Node.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rendered {
    /// Files by their path below the home directory.
    pub files: BTreeMap<String, RenderedFile>,
    /// Entries in configuration files.
    pub tables: Vec<ConfigTable>,
}

impl HarnessId {
    /// Where the harness finds skills, below the home directory.
    #[must_use]
    pub const fn skills_directory(self) -> &'static str {
        match self {
            Self::ClaudeCode => claude_code::SKILLS,
            Self::Antigravity | Self::Codex | Self::Grok | Self::Opencode => SHARED_SKILLS,
        }
    }

    /// Where the harness finds MCP servers, below the home directory.
    #[must_use]
    pub const fn servers_file(self) -> &'static str {
        match self {
            Self::Antigravity => antigravity::FILES[0],
            Self::ClaudeCode => claude_code::MCP_FILE,
            Self::Codex => codex::FILES[0],
            Self::Grok => grok::FILES[0],
            Self::Opencode => opencode::FILES[0],
        }
    }
}

/// Run the adapter of every harness that the Library names.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if a server cannot be expressed.
pub fn render(library: &Library, paths: &NodePaths) -> Result<Rendered> {
    let index = library.index();
    let mut rendered = Rendered::default();
    copy_skills(library, SHARED_SKILLS, &mut rendered);
    for harness in &index.harnesses {
        let mut servers = BTreeMap::new();
        for (name, entry) in &index.servers {
            let harnesses = entry.server.harnesses.as_deref().unwrap_or_default();
            if harnesses.contains(harness) {
                let resolved = launcher::resolve(name, entry, library.digest(), paths)?;
                servers.insert(name.clone(), resolved);
            }
        }
        if *harness == HarnessId::ClaudeCode {
            copy_skills(library, claude_code::SKILLS, &mut rendered);
        }
        if servers.is_empty() {
            continue;
        }
        match harness {
            HarnessId::Antigravity => rendered.tables.push(antigravity::table(&servers)?),
            HarnessId::ClaudeCode => claude_code::plugin(&servers, &mut rendered.files),
            HarnessId::Codex => rendered.tables.push(codex::table(&servers)),
            HarnessId::Grok => rendered.tables.push(grok::table(&servers)),
            HarnessId::Opencode => rendered.tables.push(opencode::table(&servers)),
        }
    }
    debug_assert!(rendered.tables.len() <= index.harnesses.len());
    Ok(rendered)
}

/// Copy every skill to `directory`. Only some harnesses document that they follow symlinks.
fn copy_skills(library: &Library, directory: &str, rendered: &mut Rendered) {
    for (name, source) in &library.index().skills {
        assert_ne!(name.as_str(), LIBRARY_RESERVED_NAME);
        let prefix = format!("{source}/");
        for file in &library.index().files {
            let Some(below) = file.path.strip_prefix(&prefix) else {
                continue;
            };
            let copy = RenderedFile {
                source: FileSource::Bundle(file.path.clone()),
                executable: file.executable,
            };
            rendered
                .files
                .insert(format!("{directory}/{name}/{below}"), copy);
        }
    }
}

/// Turn each server into the entry of one harness.
fn entries(
    servers: &BTreeMap<LibraryServerName, Resolved>,
    entry: fn(&Resolved) -> Value,
) -> BTreeMap<LibraryServerName, Value> {
    let entries = servers
        .iter()
        .map(|(name, server)| (name.clone(), entry(server)));
    entries.collect()
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
