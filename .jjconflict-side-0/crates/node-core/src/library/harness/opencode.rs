//! `OpenCode` 1 and 2: `mcp.servers.<name>` in its user configuration. Both also read servers that
//! are directly under `mcp`.

use super::{entries, launcher::Resolved, ConfigFormat, ConfigTable};
use crate::library::names::{HarnessId, LibraryServerName};
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) const FILES: &[&str] = &[
    ".config/opencode/opencode.json",
    ".config/opencode/opencode.jsonc",
];

/// Where servers are too.
pub(super) const RIVAL_KEYS: &[&str] = &["mcp"];

pub(super) fn table(servers: &BTreeMap<LibraryServerName, Resolved>) -> ConfigTable {
    ConfigTable {
        harness: HarnessId::Opencode,
        files: FILES,
        format: ConfigFormat::Jsonc,
        is_strict_json: false,
        keys: &["mcp", "servers"],
        entries: entries(servers, entry),
    }
}

fn entry(server: &Resolved) -> Value {
    match server {
        Resolved::Stdio {
            command, args, env, ..
        } => {
            let line: Vec<_> = std::iter::once(command).chain(args).collect();
            json!({ "type": "local", "command": line, "environment": env })
        }
        Resolved::Http {
            url,
            headers,
            credentials,
        } => {
            let mut all = headers.clone();
            let references = credentials.iter();
            all.extend(references.map(|(name, v)| (name.clone(), format!("{{env:{v}}}"))));
            let mut entry = json!({ "type": "remote", "url": url, "headers": all });
            if !credentials.is_empty() {
                // It would otherwise try to log in if the server refuses the credential.
                entry["oauth"] = json!(false);
            }
            entry
        }
    }
}
