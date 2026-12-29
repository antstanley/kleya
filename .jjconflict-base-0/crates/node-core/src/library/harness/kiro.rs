//! Kiro CLI: `mcpServers.<name>` in `~/.kiro/settings/mcp.json`.
//!
//! Kiro replaces `${V}` in every string, once, and leaves the text if `V` is not set. The value
//! is not read again, so it can have any content. Only a value that begins with `()` does not
//! arrive with its V3 engine, which drops such a variable: a header keeps the text, and a program
//! starts without the variable. The V2 engine ignores the whole file for a comment, a trailing
//! comma or a byte order mark. V3 reads it, so such a file is not refused.

use super::{entries, launcher::Resolved, ConfigFormat, ConfigTable};
use crate::library::names::{HarnessId, LibraryServerName};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) const FILES: &[&str] = &[".kiro/settings/mcp.json"];
/// Its own directory: the V2 engine does not read the shared one, and V3 only since 3.7.1. V3
/// loads the skill from here if both have it.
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
