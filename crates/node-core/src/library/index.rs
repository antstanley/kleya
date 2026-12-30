//! The index of a bundle: what a Library contains, in one form for equal contents.

use super::{
    limits::{
        LIBRARY_CREDENTIAL_VALUES_MAX, LIBRARY_FILES_MAX, LIBRARY_INDEX_BYTES_MAX,
        LIBRARY_PLUGINS_MAX, LIBRARY_SERVERS_MAX, LIBRARY_SKILLS_MAX,
    },
    names::{HarnessId, LibraryLabel, LibraryServerName, SkillName},
    paths::check_files,
    server::{sorted_harnesses, LibraryServer, Transport},
    skill::{in_file, SKILL_FILE},
};
use crate::config_invalid;
use kleya_core::{LibraryName, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// First part of a bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryIndex {
    /// Format version (must be `1`).
    pub version: u8,
    /// Name of the Library.
    pub name: LibraryName,
    /// Harnesses that the Library configures, sorted.
    pub harnesses: Vec<HarnessId>,
    /// Directory of each skill: `skills/<name>` or `plugins/<label>/skills/<name>`.
    pub skills: BTreeMap<SkillName, String>,
    /// Plugins, sorted.
    pub plugins: Vec<LibraryLabel>,
    /// MCP servers.
    pub servers: BTreeMap<LibraryServerName, IndexedServer>,
    /// Files, sorted by path.
    pub files: Vec<IndexedFile>,
}

/// An MCP server, and the plugin that it comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexedServer {
    /// The server, with its harnesses written out.
    pub server: LibraryServer,
    /// The plugin, whose files its command and placeholders refer to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plugin: Option<LibraryLabel>,
}

/// One file of the bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexedFile {
    /// Path, which begins with that of a skill or plugin.
    pub path: String,
    /// Size in bytes.
    pub size: usize,
    /// Whether its owner can execute it.
    pub executable: bool,
}

impl LibraryIndex {
    /// Apply every rule that does not need the contents of the files.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] for the first rule that is broken.
    pub fn validate(&self) -> Result<()> {
        if self.version != 1 {
            return Err(config_invalid("version must be 1"));
        }
        if sorted_harnesses(self.harnesses.clone())? != self.harnesses {
            return Err(config_invalid("harnesses are not sorted"));
        }
        for (what, count, max) in [
            ("skills", self.skills.len(), LIBRARY_SKILLS_MAX),
            ("servers", self.servers.len(), LIBRARY_SERVERS_MAX),
            ("plugins", self.plugins.len(), LIBRARY_PLUGINS_MAX),
            ("files", self.files.len(), LIBRARY_FILES_MAX),
        ] {
            if count > max {
                return Err(config_invalid(format!(
                    "the Library has more than {max} {what}"
                )));
            }
        }
        if !self.plugins.windows(2).all(|pair| pair[0] < pair[1]) {
            return Err(config_invalid("plugins are not sorted"));
        }
        self.validate_files()?;
        self.validate_servers()
    }

    /// Check that each file belongs to a skill or plugin, and each of them has its first file.
    fn validate_files(&self) -> Result<()> {
        if !self
            .files
            .windows(2)
            .all(|pair| pair[0].path < pair[1].path)
        {
            return Err(config_invalid("files are not sorted"));
        }
        check_files(self.files.iter().map(|file| file.path.as_str()))?;
        let paths: BTreeSet<&str> = self.files.iter().map(|file| file.path.as_str()).collect();
        for (name, directory) in &self.skills {
            let own = format!("skills/{name}");
            let of_plugin = |label: &LibraryLabel| *directory == format!("plugins/{label}/{own}");
            if *directory != own && !self.plugins.iter().any(of_plugin) {
                return Err(config_invalid(format!(
                    "the skill '{name}' has another directory"
                )));
            }
            if !paths.contains(format!("{directory}/{SKILL_FILE}").as_str()) {
                return Err(config_invalid(format!(
                    "the skill '{name}' has no {SKILL_FILE}"
                )));
            }
        }
        for label in &self.plugins {
            if !paths.contains(format!("plugins/{label}/plugin.json").as_str()) {
                return Err(config_invalid(format!(
                    "the plugin '{label}' has no plugin.json"
                )));
            }
        }
        for path in paths {
            let mut parts = path.splitn(3, '/');
            let known = match (parts.next(), parts.next(), parts.next()) {
                (Some("skills"), Some(name), Some(_)) => self
                    .skills
                    .iter()
                    .any(|(skill, at)| skill.as_str() == name && !at.starts_with("plugins/")),
                (Some("plugins"), Some(label), Some(_)) => {
                    self.plugins.iter().any(|plugin| plugin.as_str() == label)
                }
                _ => false,
            };
            if !known {
                return Err(config_invalid(format!("'{path}' is in no skill or plugin")));
            }
        }
        Ok(())
    }

    fn validate_servers(&self) -> Result<()> {
        let mut credentials = 0;
        for (name, IndexedServer { server, plugin }) in &self.servers {
            let named = |error| in_file(&format!("server '{name}'"), &error);
            let harnesses = server.harnesses.as_deref().unwrap_or_default();
            if harnesses.is_empty() || !harnesses.iter().all(|id| self.harnesses.contains(id)) {
                return Err(named(config_invalid(
                    "its harnesses must be some of those of the Library",
                )));
            }
            if plugin
                .as_ref()
                .is_some_and(|label| !self.plugins.contains(label))
            {
                return Err(named(config_invalid("its plugin does not exist")));
            }
            server.validate(name, plugin.as_ref()).map_err(named)?;
            credentials += server.credentials(name).map_err(named)?.len();
            let file = plugin.as_ref().and_then(|label| server.package_file(label));
            if file.is_some_and(|path| self.file(&path).is_none()) {
                return Err(named(config_invalid(
                    "its command is no file of the plugin",
                )));
            }
        }
        if credentials > LIBRARY_CREDENTIAL_VALUES_MAX {
            return Err(config_invalid(format!(
                "the Library has more than {LIBRARY_CREDENTIAL_VALUES_MAX} credentials"
            )));
        }
        Ok(())
    }

    /// The entry of a file.
    #[must_use]
    pub fn file(&self, path: &str) -> Option<&IndexedFile> {
        let at = self
            .files
            .binary_search_by(|file| file.path.as_str().cmp(path));
        at.ok().map(|at| &self.files[at])
    }

    /// The index as canonical JSON: keys sorted by bytes, and no whitespace.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] above `LIBRARY_INDEX_BYTES_MAX`.
    pub fn to_canonical_json(&self) -> Result<Vec<u8>> {
        let json = canonical_json(self)?;
        if json.len() > LIBRARY_INDEX_BYTES_MAX {
            return Err(config_invalid(format!(
                "the index is larger than {LIBRARY_INDEX_BYTES_MAX} bytes"
            )));
        }
        debug_assert!(json.starts_with('{') && json.ends_with('}'));
        Ok(json.into_bytes())
    }

    /// Read an index, which must be canonical, and apply [`Self::validate`].
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] for other JSON or a broken rule.
    pub fn from_canonical_json(json: &[u8]) -> Result<Self> {
        if json.len() > LIBRARY_INDEX_BYTES_MAX {
            return Err(config_invalid("the index is too large"));
        }
        let index: Self = serde_json::from_slice(json).map_err(|e| {
            config_invalid(format!("the index is not valid at column {}", e.column()))
        })?;
        index.validate()?;
        // This also finds a duplicate key, which would otherwise be read as its last value.
        if index.to_canonical_json()? != json {
            return Err(config_invalid("the index is not canonical"));
        }
        Ok(index)
    }
}

impl LibraryServer {
    /// Path in the bundle of the file that this server of the plugin `label` starts.
    #[must_use]
    pub fn package_file(&self, label: &LibraryLabel) -> Option<String> {
        match &self.transport {
            Transport::Stdio { command, .. } => {
                let file = command.strip_prefix("./")?;
                Some(format!("plugins/{label}/{file}"))
            }
            Transport::Http { .. } => None,
        }
    }
}

/// `value` as JSON with keys sorted by bytes, and no whitespace.
pub(super) fn canonical_json(value: &impl Serialize) -> Result<String> {
    let value = serde_json::to_value(value)
        .map_err(|_| config_invalid("the index cannot be written as JSON"))?;
    let mut json = String::new();
    write_canonical(&value, &mut json);
    Ok(json)
}

/// Write `value` with sorted keys. The depth is that of the types of the index.
fn write_canonical(value: &Value, json: &mut String) {
    match value {
        Value::Object(entries) => {
            // A feature of `serde_json` can keep the order of insertion.
            let sorted: BTreeMap<&String, &Value> = entries.iter().collect();
            json.push('{');
            for (at, (key, value)) in sorted.into_iter().enumerate() {
                if at > 0 {
                    json.push(',');
                }
                json.push_str(&Value::from(key.as_str()).to_string());
                json.push(':');
                write_canonical(value, json);
            }
            json.push('}');
        }
        Value::Array(items) => {
            json.push('[');
            for (at, item) in items.iter().enumerate() {
                if at > 0 {
                    json.push(',');
                }
                write_canonical(item, json);
            }
            json.push(']');
        }
        _ => json.push_str(&value.to_string()),
    }
}
