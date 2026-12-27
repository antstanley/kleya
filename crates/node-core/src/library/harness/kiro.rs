//! Kiro CLI: `mcpServers.<name>` in `~/.kiro/settings/mcp.json`.
//!
//! Kiro replaces `${V}` in every string, once, and leaves the text if `V` is not set. The value
//! is not read again, so it can have any content, except that Kiro leaves the text for a value that
//! begins with `()`.

use super::{entries, launcher::Resolved, ConfigFormat, ConfigTable};
use crate::library::names::{HarnessId, LibraryServerName};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) const FILES: &[&str] = &[".kiro/settings/mcp.json"];
/// Its own directory: Kiro reads the shared one only since 3.7.1, and prefers this one.
pub(super) const SKILLS: &str = ".kiro/skills";

pub(super) fn table(servers: &BTreeMap<LibraryServerName, Resolved>) -> ConfigTable {
    ConfigTable {
        harness: HarnessId::Kiro,
        files: FILES,
        format: ConfigFormat::Jsonc,
        is_strict_json: false,
        keys: &["mcpServers"],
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
        } => {
            let mut all = headers.clone();
            let values = credentials.iter();
            all.extend(values.map(|(name, v)| (name.clone(), format!("${{{v}}}"))));
            debug_assert_eq!(all.len(), headers.len() + credentials.len());
            json!({ "url": url, "headers": all })
        }
    }
}
