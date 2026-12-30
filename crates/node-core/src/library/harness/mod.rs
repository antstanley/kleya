//! One adapter for each coding harness: from a Library to the files and entries that it reads.
//!
//! An adapter is a pure function. It writes the name of a credential's variable, never a value.

mod antigravity;
mod claude_code;
mod codex;
mod grok;
mod kiro;
mod launcher;
mod omp;
mod opencode;
mod project;
mod run;

use super::{
    bundle::Library,
    index::IndexedServer,
    literal::{self, Placeholders},
    names::{HarnessId, LibraryLabel, LibraryServerName},
    server::{split_plugin_cwd, Transport},
    Note,
};
use crate::config_invalid;
use kleya_core::{model::primitives::LIBRARY_RESERVED_NAME, Blake3Digest, Result};
use launcher::Resolved;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub use launcher::{program_of, Program, ProgramSecret};
pub use project::{
    other_project_name, project_servers, rival_files, servers_that_omp_finds, RivalFile,
    IGNORE_ALL, IGNORE_BEGIN, IGNORE_FILE, PROJECT_PLUGIN, TEMPORARY_FILE,
};
pub use run::{merged_files, render_run, MergedFiles, RenderedRun, RUN_PLUGIN};

/// Directory for skills that most harnesses read, below the home directory or the
/// root of a project.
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

    /// The path of `below` in the state directory.
    fn below_state(&self, below: &str) -> String {
        format!("{}/{below}", self.state_dir)
    }

    /// The data directory of a plugin, which survives an update.
    #[must_use]
    pub fn plugin_data(&self, label: &LibraryLabel) -> String {
        format!("{}/library/data/{label}", self.state_dir)
    }
}

/// How servers on the machine of the operator get their credentials. A server that needs one and is
/// not named here is left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Receivers {
    /// Absolute path of `kleya`, as entries name it.
    pub kleya: String,
    /// What `kleya library start-server` calls the set.
    pub set: String,
    /// Servers with a program that `kleya library start-server` starts.
    pub started: BTreeSet<LibraryServerName>,
    /// Servers with a URL, for which the harness itself has the credentials in its environment, as
    /// on a Node. Only for one process of a harness.
    pub in_environment: BTreeSet<LibraryServerName>,
}

impl Receivers {
    fn has(&self, name: &LibraryServerName) -> bool {
        self.started.contains(name) || self.in_environment.contains(name)
    }

    /// What starts the server `name`, if that is `kleya`.
    fn start(&self, name: &LibraryServerName) -> Result<Option<Resolved>> {
        if !self.started.contains(name) {
            return Ok(None);
        }
        if !self.kleya.starts_with('/') {
            return Err(config_invalid("the path of kleya is not absolute"));
        }
        literal::check("the path of kleya", &self.kleya, Placeholders::Refused)?;
        let args = ["library", "start-server", &self.set, name.as_str()];
        Ok(Some(Resolved::Stdio {
            command: self.kleya.clone(),
            args: args.map(str::to_owned).to_vec(),
            env: BTreeMap::new(),
            variables: Vec::new(),
        }))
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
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
    /// Whether the harness ignores the whole file for a comment or a trailing comma, or a part of it
    /// for a byte order mark. This is no format of its own, because the record of a Node stores the
    /// format.
    pub is_strict_json: bool,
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
    /// Lines of ignore files by their path, only in a project. Somebody else can have a file there.
    pub ignores: BTreeMap<String, String>,
}

/// For whom the files of a harness are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// The user, below the home directory.
    User,
    /// One project, below its root.
    Project,
}

impl HarnessId {
    /// Where the harness finds skills, below the directory of the scope.
    #[must_use]
    pub const fn skills_directory(self, scope: Scope) -> &'static str {
        match (self, scope) {
            (Self::ClaudeCode, _) => claude_code::SKILLS,
            (Self::Kiro, _) => kiro::SKILLS,
            (Self::Grok, Scope::Project) => grok::PROJECT_SKILLS,
            (Self::Antigravity | Self::Codex | Self::Grok | Self::Omp | Self::Opencode, _) => {
                SHARED_SKILLS
            }
        }
    }

    /// Where the harness finds MCP servers, below the directory of the scope.
    #[must_use]
    pub const fn servers_file(self, scope: Scope) -> &'static str {
        match (self, scope) {
            (Self::Antigravity, Scope::User) => antigravity::FILES[0],
            (Self::Antigravity, Scope::Project) => ".agents/mcp_config.json",
            (Self::ClaudeCode, Scope::User) => claude_code::MCP_FILE,
            (Self::ClaudeCode, Scope::Project) => claude_code::PROJECT_MCP_FILE,
            // These have the same path in both.
            (Self::Codex, _) => codex::FILES[0],
            (Self::Grok, _) => grok::FILES[0],
            (Self::Kiro, _) => kiro::FILES[0],
            (Self::Omp, Scope::User) => omp::FILES[0],
            (Self::Omp, Scope::Project) => ".omp/mcp.json",
            (Self::Opencode, Scope::User) => opencode::FILES[0],
            (Self::Opencode, Scope::Project) => ".opencode/opencode.json",
        }
    }

    /// The environment variables that move the user configuration of the harness.
    #[must_use]
    pub const fn directory_variables(self) -> &'static [&'static str] {
        match self {
            Self::Antigravity => &[],
            Self::ClaudeCode => &["CLAUDE_CONFIG_DIR"],
            Self::Codex => &["CODEX_HOME"],
            Self::Grok => &["GROK_HOME"],
            Self::Kiro => &["KIRO_HOME"],
            Self::Omp => omp::DIRECTORY_VARIABLES,
            Self::Opencode => &["XDG_CONFIG_HOME"],
        }
    }
}

/// The variable that moves the file or directory at `path`, and the directory below the home
/// directory that its value replaces. The variables of OMP replace none, but choose between several.
#[must_use]
pub fn moving_variable(path: &str) -> Option<(&'static str, &'static str)> {
    let known = [
        ("CLAUDE_CONFIG_DIR", ".claude"),
        ("CODEX_HOME", ".codex"),
        ("GROK_HOME", ".grok"),
        ("KIRO_HOME", ".kiro"),
        ("XDG_CONFIG_HOME", ".config"),
    ];
    known.into_iter().find(|(_, directory)| {
        path.strip_prefix(directory)
            .is_some_and(|below| below.is_empty() || below.starts_with('/'))
    })
}

/// Every name that the configuration file of `harness` can have, and the file beside it that Kleya
/// only reads. Claude Code has none, because its servers are in a file of their own.
#[must_use]
pub const fn config_files(harness: HarnessId) -> (&'static [&'static str], Option<&'static str>) {
    match harness {
        HarnessId::Antigravity => (antigravity::FILES, None),
        HarnessId::ClaudeCode => (&[], None),
        HarnessId::Codex => (codex::FILES, None),
        HarnessId::Grok => (grok::FILES, None),
        HarnessId::Kiro => (kiro::FILES, None),
        HarnessId::Omp => (omp::FILES, Some(omp::SECOND_FILE)),
        HarnessId::Opencode => (opencode::FILES, None),
    }
}

/// Every name that the configuration file at `path` can have, or none for another file.
#[must_use]
pub fn config_names(path: &str) -> Option<&'static [&'static str]> {
    let all = HarnessId::ALL.map(|harness| config_files(harness).0);
    all.into_iter().find(|files| files.contains(&path))
}

/// Whether an engine of the harness ignores all of the configuration file at `path` if it is not
/// [strict JSON](super::config::is_strict_json), while another engine reads it.
///
/// Such a file is not refused, but it deserves a warning.
#[must_use]
pub fn may_ignore_loose_json(path: &str) -> bool {
    kiro::FILES.contains(&path)
}

/// Keys of another table in the configuration file at `path` where its harness looks for servers.
#[must_use]
pub fn rival_keys(path: &str) -> Option<&'static [&'static str]> {
    opencode::FILES
        .contains(&path)
        .then_some(opencode::RIVAL_KEYS)
}

/// Another file of the user where the harness of the configuration file at `path` looks for
/// servers. A server at `path` hides one of the same name there.
#[must_use]
pub fn second_file(path: &str) -> Option<&'static str> {
    omp::FILES.contains(&path).then_some(omp::SECOND_FILE)
}

/// The directory of a skill or plugin that a rendered file belongs to.
#[must_use]
pub fn directory_of(path: &str) -> &str {
    // `.agents/skills/<name>/…`, and the same below `.claude` and `.kiro`.
    let end = path
        .match_indices('/')
        .nth(2)
        .map_or(path.len(), |(at, _)| at);
    &path[..end]
}

/// Run the adapter of every harness that the Library names.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if a server cannot be expressed.
pub fn render(library: &Library, paths: &NodePaths) -> Result<Rendered> {
    let mut rendered = Rendered::default();
    copy_skills(library, SHARED_SKILLS, &mut rendered);
    render_into(&mut rendered, library, paths, Reader::Node)?;
    Ok(rendered)
}

/// Run the adapters of `harnesses` for the machine of the operator. A server that needs a
/// credential is there only if `receivers` names it, and the shared directory for skills only if
/// one of these harnesses reads it.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if a server cannot be expressed.
pub fn render_here(
    library: &Library,
    paths: &NodePaths,
    harnesses: &[HarnessId],
    receivers: &Receivers,
) -> Result<Rendered> {
    let mut rendered = Rendered::default();
    if harnesses
        .iter()
        .any(|harness| harness.skills_directory(Scope::User) == SHARED_SKILLS)
    {
        copy_skills(library, SHARED_SKILLS, &mut rendered);
    }
    render_into(
        &mut rendered,
        library,
        paths,
        Reader::Here(harnesses, receivers),
    )?;
    Ok(rendered)
}

/// Run the adapters of `harnesses` for one project on the machine of the operator. Every file is
/// one of Kleya, and none is hidden from Git without a line in an ignore file.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if a server cannot be expressed, or if the Library
/// has something that a project cannot have.
pub fn render_project(
    library: &Library,
    paths: &NodePaths,
    harnesses: &[HarnessId],
    receivers: &Receivers,
) -> Result<Rendered> {
    project::check(library, harnesses, receivers)?;
    let mut rendered = Rendered::default();
    render_into(
        &mut rendered,
        library,
        paths,
        Reader::Project(harnesses, receivers),
    )?;
    project::finish(rendered)
}

/// Who reads what the adapters write.
#[derive(Clone, Copy)]
enum Reader<'a> {
    /// Every harness of the Library on a Node.
    Node,
    /// These harnesses on the machine of the operator.
    Here(&'a [HarnessId], &'a Receivers),
    /// These harnesses in one project.
    Project(&'a [HarnessId], &'a Receivers),
}

impl Reader<'_> {
    fn reads(self, harness: HarnessId, name: &LibraryServerName, entry: &IndexedServer) -> bool {
        let harnesses = entry.server.harnesses.as_deref().unwrap_or_default();
        let is_open = || {
            let credentials = entry.server.credentials(name);
            credentials.is_ok_and(|credentials| credentials.is_empty())
        };
        harnesses.contains(&harness)
            && match self.receivers() {
                None => true,
                Some(receivers) => receivers.has(name) || is_open(),
            }
    }

    /// Who gets a credential. None if every server does.
    const fn receivers(&self) -> Option<&Receivers> {
        match self {
            Self::Node => None,
            Self::Here(_, receivers) | Self::Project(_, receivers) => Some(receivers),
        }
    }

    const fn scope(self) -> Scope {
        match self {
            Self::Node | Self::Here(..) => Scope::User,
            Self::Project(..) => Scope::Project,
        }
    }

    const fn plugin_description(self) -> &'static str {
        match self {
            Self::Node => "MCP servers of the Kleya Library of this Node",
            Self::Here(..) => "MCP servers of the Kleya Library in use here",
            Self::Project(..) => "MCP servers of the Kleya Library in use in this project",
        }
    }
}

fn render_into(
    rendered: &mut Rendered,
    library: &Library,
    paths: &NodePaths,
    reader: Reader<'_>,
) -> Result<()> {
    let index = library.index();
    let is_read = |harness: &&HarnessId| match reader {
        Reader::Node => true,
        Reader::Here(harnesses, _) | Reader::Project(harnesses, _) => harnesses.contains(harness),
    };
    for harness in index.harnesses.iter().filter(is_read) {
        let servers = servers_of(library, *harness, paths, reader)?;
        let skills = harness.skills_directory(reader.scope());
        // On a Node and for the user, the shared one has been written already.
        if skills != SHARED_SKILLS || reader.scope() == Scope::Project {
            copy_skills(library, skills, rendered);
        }
        if servers.is_empty() {
            continue;
        }
        match harness {
            HarnessId::Antigravity => rendered.tables.push(antigravity::table(&servers)?),
            HarnessId::ClaudeCode => {
                let name = match reader.scope() {
                    Scope::User => LIBRARY_RESERVED_NAME,
                    Scope::Project => PROJECT_PLUGIN,
                };
                let about = (name, reader.plugin_description());
                let directory = format!("{skills}/{name}");
                claude_code::plugin(&servers, about, &directory, &mut rendered.files);
            }
            HarnessId::Codex => rendered.tables.push(codex::table(&servers)),
            HarnessId::Grok => rendered.tables.push(grok::table(&servers)),
            HarnessId::Kiro => rendered.tables.push(kiro::table(&servers)),
            HarnessId::Omp => rendered.tables.push(omp::table(&servers)?),
            HarnessId::Opencode => rendered.tables.push(opencode::table(&servers)),
        }
    }
    debug_assert!(rendered.tables.len() <= index.harnesses.len());
    Ok(())
}

/// The servers that `harness` gets.
fn servers_of(
    library: &Library,
    harness: HarnessId,
    paths: &NodePaths,
    reader: Reader<'_>,
) -> Result<BTreeMap<LibraryServerName, Resolved>> {
    let mut servers = BTreeMap::new();
    for (name, entry) in &library.index().servers {
        if reader.reads(harness, name, entry) {
            let start = reader.receivers().map(|to| to.start(name)).transpose()?;
            let resolved = match start.flatten() {
                Some(start) => start,
                None => launcher::resolve(harness, name, entry, library.digest(), paths)?,
            };
            servers.insert(name.clone(), resolved);
        }
    }
    debug_assert!(servers.len() <= library.index().servers.len());
    Ok(servers)
}

/// What a harness may do with the servers of a Library that the operator does not expect.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if a server cannot be expressed.
pub fn notes(library: &Library) -> Result<Vec<Note>> {
    // The directories of the Node are not known here. OMP looks at arguments with paths too.
    let paths = NodePaths::new("/home/user", "/home/user/.local/state/kleya/nodes")?;
    let servers = servers_of(library, HarnessId::Omp, &paths, Reader::Node)?;
    Ok(omp::notes(&omp::table(&servers)?))
}

/// Directories that the plugins of a Library need below the one for plugin data: one for each
/// plugin, and each `cwd` that a server has there.
#[must_use]
pub fn plugin_data_directories(library: &Library) -> BTreeSet<String> {
    let index = library.index();
    let mut needed: BTreeSet<_> = index.plugins.iter().map(ToString::to_string).collect();
    for entry in index.servers.values() {
        let (Some(label), Transport::Stdio { cwd: Some(cwd), .. }) =
            (&entry.plugin, &entry.server.transport)
        else {
            continue;
        };
        if let Some((literal::PLUGIN_DATA, below)) = split_plugin_cwd(cwd) {
            if !below.is_empty() {
                needed.insert(format!("{label}/{below}"));
            }
        }
    }
    debug_assert!(needed.len() >= index.plugins.len());
    needed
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
