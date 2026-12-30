//! Grok Build: `[mcp_servers.<name>]` in `~/.grok/config.toml`.

use super::{claude_code::with_references, entries, launcher::Resolved, ConfigFormat, ConfigTable};
use crate::library::names::{HarnessId, LibraryServerName};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) const FILES: &[&str] = &[".grok/config.toml"];
/// Its own directory in a project. The documentation names no other one there.
pub(super) const PROJECT_SKILLS: &str = ".grok/skills";

pub(super) fn table(servers: &BTreeMap<LibraryServerName, Resolved>) -> ConfigTable {
    ConfigTable {
        harness: HarnessId::Grok,
        files: FILES,
        format: ConfigFormat::Toml,
        is_strict_json: false,
        keys: &["mcp_servers"],
        entries: entries(servers, entry),
    }
}

fn entry(server: &Resolved) -> Value {
    match server {
        Resolved::Stdio {
            command, args, env, ..
        } => json!({ "command": command, "args": args, "env": env }),
        Resolved::Http {
            url,
            headers,
            credentials,
        } => json!({ "url": url, "headers": with_references(headers, credentials) }),
    }
}
