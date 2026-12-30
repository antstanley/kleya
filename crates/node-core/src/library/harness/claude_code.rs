//! Claude Code: a plugin in its skills directory, which holds the MCP servers.

use super::{launcher::Resolved, FileSource, RenderedFile};
use crate::library::names::LibraryServerName;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

pub(super) const SKILLS: &str = ".claude/skills";
pub(super) const MCP_FILE: &str = ".claude/skills/kleya-library/.mcp.json";
pub(super) const PROJECT_MCP_FILE: &str = ".claude/skills/kleya-project/.mcp.json";

/// Write the plugin `name` with the servers into `directory`.
pub(super) fn plugin(
    servers: &BTreeMap<LibraryServerName, Resolved>,
    (name, description): (&str, &str),
    directory: &str,
    files: &mut BTreeMap<String, RenderedFile>,
) {
    let entries: Map<_, _> = servers
        .iter()
        .map(|(name, server)| (name.to_string(), entry(server)))
        .collect();
    let about = json!({
        "name": name,
        "description": description,
    });
    for (path, value) in [
        (".claude-plugin/plugin.json", about),
        (".mcp.json", json!({ "mcpServers": entries })),
    ] {
        let file = RenderedFile {
            source: FileSource::Generated(format!("{value:#}\n")),
            executable: false,
        };
        let replaced = files.insert(format!("{directory}/{path}"), file);
        assert!(replaced.is_none(), "no skill has the reserved name");
    }
}

fn entry(server: &Resolved) -> Value {
    match server {
        Resolved::Stdio {
            command, args, env, ..
        } => json!({ "type": "stdio", "command": command, "args": args, "env": env }),
        Resolved::Http {
            url,
            headers,
            credentials,
        } => {
            let headers = with_references(headers, credentials);
            json!({ "type": "http", "url": url, "headers": headers })
        }
    }
}

/// Headers in which `${V:-}` stands for a credential. Claude Code and Grok Build replace it, by
/// nothing if `V` is not set.
pub(super) fn with_references(
    headers: &BTreeMap<String, String>,
    credentials: &BTreeMap<String, crate::library::LibraryVariable>,
) -> BTreeMap<String, String> {
    let mut all = headers.clone();
    let references = credentials.iter();
    all.extend(references.map(|(name, variable)| (name.clone(), format!("${{{variable}:-}}"))));
    debug_assert_eq!(all.len(), headers.len() + credentials.len());
    all
}
