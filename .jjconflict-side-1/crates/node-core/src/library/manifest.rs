//! `library.toml`, which the operator writes.

use super::{
    limits::LIBRARY_PLUGINS_MAX,
    names::{EnvName, HarnessId, HeaderName, LibraryLabel, LibraryServerName},
    paths::{is_ignored, safe_path},
    server::{sorted_harnesses, CredentialRef, LibraryServer},
};
use crate::config_invalid;
use kleya_core::{LibraryName, Result};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::BTreeMap;

/// Contents of `library.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryManifest {
    /// Format version (must be `1`).
    pub version: u8,
    /// Name of the Library.
    pub name: LibraryName,
    /// Harnesses that the Library configures.
    #[serde(default = "every_harness", deserialize_with = "harnesses")]
    pub harnesses: Vec<HarnessId>,
    /// Skills, and directories of skills.
    #[serde(default)]
    pub skills: BTreeMap<LibraryLabel, SkillEntry>,
    /// MCP servers.
    #[serde(default)]
    pub mcp: BTreeMap<LibraryServerName, LibraryServer>,
    /// Neutral plugins.
    #[serde(default)]
    pub plugins: BTreeMap<LibraryLabel, PluginEntry>,
}

/// Where a skill or a directory of skills is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SkillEntry {
    /// Directory below that of the Library.
    pub path: String,
}

/// Where a plugin is, and what the operator decided about it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginEntry {
    /// Directory below that of the Library.
    pub path: String,
    /// Parts that are left out: `hooks`, `extensions` or `mcp.<server>`.
    #[serde(default)]
    pub omit: Vec<String>,
    /// Settings for servers of the plugin.
    #[serde(default)]
    pub mcp: BTreeMap<LibraryServerName, ServerSettings>,
}

/// What an entry adds to a server of its plugin.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerSettings {
    /// Credentials in the environment.
    #[serde(default)]
    pub env: BTreeMap<EnvName, CredentialRef>,
    /// Credentials in headers.
    #[serde(default)]
    pub headers: BTreeMap<HeaderName, CredentialRef>,
    /// Credential for `Authorization: Bearer`.
    pub bearer: Option<CredentialRef>,
    /// Accept a command that fetches a program without an exact version.
    pub floating: Option<bool>,
    /// Harnesses that get the server.
    #[serde(default, deserialize_with = "some_harnesses")]
    pub harnesses: Option<Vec<HarnessId>>,
}

fn every_harness() -> Vec<HarnessId> {
    HarnessId::ALL.to_vec()
}

fn harnesses<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<Vec<HarnessId>, D::Error> {
    sorted_harnesses(Vec::deserialize(d)?).map_err(serde::de::Error::custom)
}

fn some_harnesses<'de, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<Vec<HarnessId>>, D::Error> {
    harnesses(d).map(Some)
}

impl LibraryManifest {
    /// Check what the types do not.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] for another version, an unsafe path, an
    /// unknown part in `omit`, or too many plugins.
    pub fn validate(&self) -> Result<()> {
        if self.version != 1 {
            return Err(config_invalid("version must be 1"));
        }
        if self.plugins.len() > LIBRARY_PLUGINS_MAX {
            return Err(config_invalid(format!(
                "more than {LIBRARY_PLUGINS_MAX} plugins"
            )));
        }
        let skills = self.skills.values().map(|entry| &entry.path);
        for path in skills.chain(self.plugins.values().map(|entry| &entry.path)) {
            safe_path(path)?;
            if path.split('/').any(is_ignored) {
                return Err(config_invalid(format!("'{path}' is always left out")));
            }
        }
        for part in self.plugins.values().flat_map(|entry| &entry.omit) {
            let server = part
                .strip_prefix("mcp.")
                .is_some_and(|name| !name.is_empty());
            if !server && !matches!(part.as_str(), "hooks" | "extensions") {
                return Err(config_invalid(format!(
                    "omit has '{part}', but knows only hooks, extensions and mcp.<server>"
                )));
            }
        }
        Ok(())
    }
}
