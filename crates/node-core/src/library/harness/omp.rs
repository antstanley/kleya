//! OMP: `mcpServers.<name>` in `~/.omp/agent/mcp.json`.
//!
//! OMP replaces `${…}` in every string. It then resolves each value of `env` and `headers` again:
//! one that begins with `!` runs as a shell command, one that is the name of a variable becomes
//! its value, and an empty one is left out. No value here can be taken for one of these by
//! accident. The rules are those of OMP 19.8.14.

use super::{launcher::Resolved, ConfigFormat, ConfigTable};
use crate::{
    config_invalid,
    library::{
        names::{HarnessId, LibraryServerName},
        Note,
    },
};
use kleya_core::Result;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) const FILES: &[&str] = &[".omp/agent/mcp.json"];
/// OMP reads this file too. Of two servers with one name, it takes the one in `mcp.json`.
pub(super) const SECOND_FILE: &str = ".omp/agent/.mcp.json";
/// Variables that move or replace `~/.omp/agent`.
pub(super) const DIRECTORY_VARIABLES: &[&str] = &[
    "PI_CODING_AGENT_DIR",
    "PI_CONFIG_DIR",
    "OMP_PROFILE",
    "PI_PROFILE",
];

/// Sets the literals of `env`, which OMP would resolve again.
const ENV_PROGRAM: &str = "/usr/bin/env";

/// Servers that OMP takes for one of Exa or one that controls a browser, in lower case. Copied from
/// `mcp/config.ts` and `mcp/transforms.ts`.
const EXA_NAME: &str = "exa";
const EXA_HOST: &str = "mcp.exa.ai";
const BROWSER_NAMES: [&str; 6] = [
    "puppeteer",
    "playwright",
    "browserbase",
    "browser-tools",
    "browser-use",
    "browser",
];
const BROWSER_PACKAGES: [&str; 10] = [
    "@modelcontextprotocol/server-puppeteer",
    "@playwright/mcp",
    "@browserbasehq/mcp-server-browserbase",
    "@agentdeskai/browser-tools-mcp",
    "@agent-infra/mcp-server-browser",
    "puppeteer-mcp",
    "playwright-mcp",
    "pptr-mcp",
    "browser-use-mcp",
    "mcp-browser-use",
];
const BROWSER_HOSTS: [&str; 2] = ["browserbase.com", "browser-use.com"];
const NODE_REPL: &str = "node_repl";

pub(super) fn table(servers: &BTreeMap<LibraryServerName, Resolved>) -> Result<ConfigTable> {
    let mut entries = BTreeMap::new();
    for (name, server) in servers {
        entries.insert(name.clone(), entry(server)?);
    }
    Ok(ConfigTable {
        harness: HarnessId::Omp,
        files: FILES,
        format: ConfigFormat::Jsonc,
        is_strict_json: true,
        keys: &["mcpServers"],
        entries,
    })
}

fn entry(server: &Resolved) -> Result<Value> {
    match server {
        Resolved::Stdio {
            command, args, env, ..
        } => {
            let (command, args) = command_line(command, args, env);
            Ok(json!({ "type": "stdio", "command": command, "args": args }))
        }
        Resolved::Http {
            url,
            headers,
            credentials,
        } => {
            let mut all = BTreeMap::new();
            for (name, value) in headers {
                all.insert(name, literal_header(value)?);
            }
            // The bare name. OMP would run the value of `${V}` if it begins with `!`.
            all.extend(credentials.iter().map(|(name, v)| (name, v.to_string())));
            debug_assert_eq!(all.len(), headers.len() + credentials.len());
            Ok(json!({ "type": "http", "url": url, "headers": all }))
        }
    }
}

/// The command and its arguments, with the literals of `env` in front of them.
fn command_line(
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> (String, Vec<String>) {
    if env.is_empty() {
        return (command.to_owned(), args.to_vec());
    }
    // `env` would take a command with a `=` for a variable.
    debug_assert_eq!(command, super::launcher::SHELL);
    let literals = env.iter().map(|(name, value)| format!("{name}={value}"));
    let line: Vec<String> = literals
        .chain([command.to_owned()])
        .chain(args.iter().cloned())
        .collect();
    debug_assert_eq!(line.len(), env.len() + 1 + args.len());
    (ENV_PROGRAM.to_owned(), line)
}

/// A form of a literal header that OMP resolves to the literal itself.
fn literal_header(value: &str) -> Result<String> {
    if value.is_empty() {
        return Err(config_invalid("omp leaves out a header without a value"));
    }
    if !value.starts_with('!') && !is_variable_name(value) {
        return Ok(value.to_owned());
    }
    Ok(format!("!printf %s '{}'", value.replace('\'', "'\\''")))
}

/// Whether a variable of the harness can have this name, however long it is.
fn is_variable_name(value: &str) -> bool {
    value.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Name each server that OMP may leave out by itself. Its settings decide, so none is refused.
///
/// `table` is what OMP reads, because it looks at the arguments that the launcher adds too.
pub(super) fn notes(table: &ConfigTable) -> Vec<Note> {
    let mut notes = Vec::new();
    for (at, (name, entry)) in table.entries.iter().enumerate() {
        let item = format!("server {name}");
        if let Some(own) = replaced_by(name.as_str(), entry) {
            notes.push(Note {
                item: item.clone(),
                note: format!("omp may leave it out, because {own}"),
            });
        }
        let mut earlier = table.entries.iter().take(at);
        if let Some((same, _)) = earlier.find(|(_, other)| *other == entry) {
            notes.push(Note {
                item,
                note: format!("omp starts only one of it and '{same}', which are the same"),
            });
        }
    }
    debug_assert!(notes.len() <= 2 * table.entries.len());
    notes
}

/// What OMP has itself in place of a server.
fn replaced_by(name: &str, entry: &Value) -> Option<&'static str> {
    let text = |key: &str| {
        let text = entry[key].as_str().unwrap_or_default();
        text.to_ascii_lowercase()
    };
    let (command, url) = (text("command"), text("url"));
    let args = entry["args"].as_array().into_iter().flatten();
    let args: Vec<String> = args
        .filter_map(|arg| Some(arg.as_str()?.to_ascii_lowercase()))
        .collect();
    let is_exa = |text: &String| text.contains(EXA_HOST);
    if name == EXA_NAME || is_exa(&url) || args.iter().any(is_exa) {
        return Some("it has a search with Exa of its own");
    }
    let is_package = |text: &String| BROWSER_PACKAGES.iter().any(|name| text.contains(name));
    if BROWSER_NAMES.contains(&name)
        || BROWSER_HOSTS.iter().any(|host| url.contains(host))
        || is_package(&command)
        || args.iter().any(is_package)
    {
        return Some("it has a browser of its own");
    }
    let file = command.rsplit(['/', '\\']).next().unwrap_or_default();
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    (stem == NODE_REPL).then_some("it runs JavaScript itself")
}
