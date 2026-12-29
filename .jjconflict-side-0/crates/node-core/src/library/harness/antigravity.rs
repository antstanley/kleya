//! Antigravity CLI: `mcpServers.<name>` in `~/.gemini/config/mcp_config.json`.

use super::{launcher::Resolved, ConfigFormat, ConfigTable};
use crate::{
    config_invalid,
    library::names::{HarnessId, LibraryServerName},
};
use kleya_core::Result;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) const FILES: &[&str] = &[".gemini/config/mcp_config.json"];

pub(super) fn table(servers: &BTreeMap<LibraryServerName, Resolved>) -> Result<ConfigTable> {
    let mut entries = BTreeMap::new();
    for (name, server) in servers {
        entries.insert(name.clone(), entry(server)?);
    }
    Ok(ConfigTable {
        harness: HarnessId::Antigravity,
        files: FILES,
        format: ConfigFormat::Jsonc,
        is_strict_json: false,
        keys: &["mcpServers"],
        entries,
    })
}

fn entry(server: &Resolved) -> Result<Value> {
    match server {
        Resolved::Stdio {
            command, args, env, ..
        } => Ok(json!({ "command": command, "args": args, "env": env })),
        Resolved::Http { credentials, .. } if !credentials.is_empty() => Err(config_invalid(
            "antigravity reads only literal headers and cannot use a credential",
        )),
        Resolved::Http { url, headers, .. } => Ok(json!({ "serverUrl": url, "headers": headers })),
    }
}
