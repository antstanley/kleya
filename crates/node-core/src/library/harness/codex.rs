//! Codex: `[mcp_servers.<name>]` in `~/.codex/config.toml`.

use super::{entries, launcher::Resolved, ConfigFormat, ConfigTable};
use crate::library::names::{HarnessId, LibraryServerName};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub(super) const FILES: &[&str] = &[".codex/config.toml"];

pub(super) fn table(servers: &BTreeMap<LibraryServerName, Resolved>) -> ConfigTable {
    ConfigTable {
        harness: HarnessId::Codex,
        files: FILES,
        format: ConfigFormat::Toml,
        is_strict_json: false,
        keys: &["mcp_servers"],
        entries: entries(servers, entry),
    }
}

fn entry(server: &Resolved) -> Value {
    let mut fields = Map::new();
    match server {
        Resolved::Stdio {
            command,
            args,
            env,
            variables,
        } => {
            fields.insert("command".into(), json!(command));
            fields.insert("args".into(), json!(args));
            if !env.is_empty() {
                fields.insert("env".into(), json!(env));
            }
            // Codex passes no other variables on.
            if !variables.is_empty() {
                fields.insert("env_vars".into(), json!(variables));
            }
        }
        Resolved::Http {
            url,
            headers,
            credentials,
        } => {
            fields.insert("url".into(), json!(url));
            if !headers.is_empty() {
                fields.insert("http_headers".into(), json!(headers));
            }
            if !credentials.is_empty() {
                fields.insert("env_http_headers".into(), json!(credentials));
            }
        }
    }
    Value::Object(fields)
}
