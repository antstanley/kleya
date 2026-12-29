//! A package in the vendor-neutral Agent Plugins 1.x format.

use super::{
    assemble::{LibraryFile, LibraryTree, Note},
    limits::LIBRARY_MANIFEST_BYTES_MAX,
    manifest::{PluginEntry, ServerSettings},
    names::{EnvName, HeaderName, LibraryLabel, LibraryServerName},
    server::{LibraryServer, Setting, Transport},
};
use crate::config_invalid;
use kleya_core::{sources::unique_map, Error, Result};
use serde::{de::IgnoredAny, Deserialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Fields that `plugin.json` can have.
const MANIFEST_FIELDS: [&str; 13] = [
    "$schema",
    "name",
    "version",
    "displayName",
    "description",
    "author",
    "homepage",
    "repository",
    "license",
    "privacyPolicyUrl",
    "termsOfServiceUrl",
    "keywords",
    "extensions",
];

/// The file in which a repository lists its plugins for the marketplace of a harness, such as
/// `.agents/plugins/marketplace.json`.
const MARKETPLACE_FILE: &str = "marketplace.json";

/// Fields with which an entry of a marketplace only describes its plugin and says where it is. Any
/// other can add something, such as `hooks` or `themes`, that a harness would have to support.
const LISTING_FIELDS: [&str; 20] = [
    "$schema",
    "author",
    "category",
    "defaultEnabled",
    "description",
    "displayName",
    "engines",
    "homepage",
    "interface",
    "keywords",
    "license",
    "metadata",
    "name",
    "policy",
    "relevance",
    "repository",
    "source",
    "strict",
    "tags",
    "version",
];

/// A plugin without the parts that its entry omits.
#[derive(Debug)]
pub(super) struct Plugin {
    pub servers: BTreeMap<LibraryServerName, LibraryServer>,
    pub files: LibraryTree,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpFile {
    #[serde(rename = "$schema")]
    schema: String,
    #[serde(rename = "mcpServers", deserialize_with = "unique_map")]
    servers: BTreeMap<String, McpServer>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum McpType {
    Stdio,
    StreamableHttp,
    Sse,
}

/// Every field of the three kinds of server.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct McpServer {
    r#type: McpType,
    command: Option<String>,
    args: Option<Vec<String>>,
    #[serde(default, deserialize_with = "optional_map")]
    env: Option<BTreeMap<String, String>>,
    cwd: Option<String>,
    url: Option<String>,
    #[serde(default, deserialize_with = "optional_map")]
    headers: Option<BTreeMap<String, String>>,
    extensions: Option<IgnoredAny>,
}

fn optional_map<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<BTreeMap<String, String>>, D::Error> {
    unique_map(d).map(Some)
}

/// What an entry leaves out, and which of it was found.
struct Omit<'a> {
    wanted: BTreeSet<&'a str>,
    found: BTreeSet<&'a str>,
}

impl<'a> Omit<'a> {
    fn new(entry: &'a PluginEntry) -> Result<Self> {
        let wanted: BTreeSet<&str> = entry.omit.iter().map(String::as_str).collect();
        if wanted.len() != entry.omit.len() {
            return Err(config_invalid("omit names something twice"));
        }
        Ok(Self {
            wanted,
            found: BTreeSet::new(),
        })
    }

    /// Refuse a part of the package, unless the entry omits it.
    fn part(&mut self, name: &str, what: &str) -> Result<()> {
        let Some(wanted) = self.wanted.get(name) else {
            return Err(config_invalid(format!(
                "{what} is not supported by every harness. Leave it out with omit = [\"{name}\"]"
            )));
        };
        self.found.insert(wanted);
        Ok(())
    }

    /// Note a part that needs no `omit`. An entry that has it all the same stays valid.
    fn harmless(&mut self, name: &str) {
        if let Some(wanted) = self.wanted.get(name) {
            self.found.insert(wanted);
        }
    }

    fn finish(&self) -> Result<()> {
        match self.wanted.difference(&self.found).next() {
            Some(name) => Err(config_invalid(format!(
                "omit names '{name}', which it does not have"
            ))),
            None => Ok(()),
        }
    }
}

/// Validate a plugin and take what every harness can use.
///
/// # Errors
///
/// Returns [`Error::ConfigInvalid`] if the package breaks a rule or has an unsupported part that
/// `entry` does not omit.
pub(super) fn read(
    label: &LibraryLabel,
    entry: &PluginEntry,
    mut files: LibraryTree,
    notes: &mut Vec<Note>,
) -> Result<Plugin> {
    let item = format!("plugins.{label}");
    let mut omit = Omit::new(entry)?;
    let manifest = files.get("plugin.json").ok_or_else(|| {
        config_invalid("it has no plugin.json at its root, so it is not a neutral plugin")
    })?;
    if read_manifest(manifest, &item, notes)? {
        omit.part("extensions", "the field 'extensions' of plugin.json")?;
    }
    let roots: BTreeSet<String> = files
        .keys()
        .map(|path| path.split_inclusive('/').next().unwrap_or(path).to_owned())
        .collect();
    for root in &roots {
        match root.strip_suffix('/') {
            Some(directory) if directory.contains('.') => {
                let why = leave_out(root, &files, &mut omit)?;
                files.retain(|path, _| !path.starts_with(root.as_str()));
                notes.push(Note::new(&item, format!("'{root}' is left out{why}")));
            }
            None if root == "hooks.json" => {
                omit.part("hooks", "hooks.json")?;
                files.remove("hooks.json");
                notes.push(Note::new(&item, "hooks.json is left out"));
            }
            _ if matches!(root.as_str(), "skills/" | "plugin.json" | "mcp.json") => {}
            _ => notes.push(Note::new(
                &item,
                format!("'{root}' is sent with the package"),
            )),
        }
    }
    let servers = match files.get("mcp.json") {
        Some(file) => read_servers(file, entry, &mut omit, &item, notes)?,
        None => BTreeMap::new(),
    };
    omit.finish()?;
    if let Some(name) = entry.mcp.keys().find(|name| !servers.contains_key(*name)) {
        return Err(config_invalid(format!("it has no server '{name}'")));
    }
    assert!(files.contains_key("plugin.json") && !files.contains_key("hooks.json"));
    Ok(Plugin { servers, files })
}

/// Check that the directory `root`, which belongs to one client, may be left out. Return what the
/// note about it adds.
fn leave_out(root: &str, files: &LibraryTree, omit: &mut Omit<'_>) -> Result<&'static str> {
    assert!(root.ends_with('/'), "a directory");
    let mut inside = files.iter().filter(|(path, _)| path.starts_with(root));
    let Some((path, _)) = inside.find(|(path, file)| !lists_plugins(path, file)) else {
        // Every harness gets the skills and servers from Kleya, so none misses this.
        omit.harmless("extensions");
        return Ok(", because it only lists plugins for a marketplace");
    };
    omit.part("extensions", &format!("'{path}' in the directory '{root}'"))?;
    Ok("")
}

/// Whether `file` is the list of a marketplace and nothing else.
fn lists_plugins(path: &str, file: &LibraryFile) -> bool {
    #[derive(Deserialize)]
    struct Marketplace {
        plugins: Vec<serde_json::Map<String, Value>>,
    }

    if path.rsplit('/').next() != Some(MARKETPLACE_FILE) {
        return false;
    }
    parse_json::<Marketplace>(file, MARKETPLACE_FILE).is_ok_and(|marketplace| {
        let mut fields = marketplace.plugins.iter().flat_map(serde_json::Map::keys);
        fields.all(|field| LISTING_FIELDS.contains(&field.as_str()))
    })
}

/// Parse JSON without quoting it in an error, because it could hold a secret.
fn parse_json<'a, T: Deserialize<'a>>(file: &'a LibraryFile, name: &str) -> Result<T> {
    if file.contents.len() > LIBRARY_MANIFEST_BYTES_MAX {
        return Err(config_invalid(format!(
            "{name} is larger than {LIBRARY_MANIFEST_BYTES_MAX} bytes"
        )));
    }
    serde_json::from_slice(&file.contents).map_err(|e| {
        config_invalid(format!(
            "{name}, line {} column {}: check the syntax, field names, types and duplicate keys",
            e.line(),
            e.column()
        ))
    })
}

/// Accept the schema of any release of version 1.
fn check_schema(schema: &str, file: &str) -> Result<()> {
    let version = schema
        .strip_prefix("https://agent-plugins.org/schemas/1.")
        .and_then(|rest| rest.strip_suffix(&format!("/{file}.schema.json")));
    let known = version.is_some_and(|version| {
        version.split('.').count() == 2
            && version
                .split('.')
                .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    });
    if !known {
        return Err(config_invalid(format!(
            "{file}.json does not name a schema of Agent Plugins 1.x"
        )));
    }
    Ok(())
}

/// Validate `plugin.json`, and return whether it has the field `extensions`.
fn read_manifest(file: &LibraryFile, item: &str, notes: &mut Vec<Note>) -> Result<bool> {
    #[derive(Deserialize)]
    struct Fields(#[serde(deserialize_with = "unique_map")] BTreeMap<String, Value>);

    let Fields(fields) = parse_json(file, "plugin.json")?;
    let text = |field: &str| {
        fields
            .get(field)
            .and_then(Value::as_str)
            .unwrap_or_default()
    };
    check_schema(text("$schema"), "plugin")?;
    let name = text("name");
    let alphanumeric = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    let valid = (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| alphanumeric(b) || matches!(b, b'.' | b'-'))
        && name.bytes().next().is_some_and(alphanumeric)
        && name.bytes().last().is_some_and(alphanumeric)
        && !name.contains("--")
        && !name.contains("..");
    if !valid {
        return Err(config_invalid("plugin.json has no valid name"));
    }
    for field in fields
        .keys()
        .filter(|field| !MANIFEST_FIELDS.contains(&field.as_str()))
    {
        notes.push(Note::new(
            item,
            format!("plugin.json has the unknown field '{field}'"),
        ));
    }
    Ok(fields.contains_key("extensions"))
}

fn read_servers(
    file: &LibraryFile,
    entry: &PluginEntry,
    omit: &mut Omit<'_>,
    item: &str,
    notes: &mut Vec<Note>,
) -> Result<BTreeMap<LibraryServerName, LibraryServer>> {
    let mcp: McpFile = parse_json(file, "mcp.json")?;
    check_schema(&mcp.schema, "mcp")?;
    let mut servers = BTreeMap::new();
    for (name, server) in mcp.servers {
        let part = format!("mcp.{name}");
        let is_sse = matches!(server.r#type, McpType::Sse);
        if is_sse || omit.wanted.contains(part.as_str()) {
            omit.part(
                &part,
                &format!("the server '{name}' with the transport sse"),
            )?;
            notes.push(Note::new(item, format!("the server '{name}' is left out")));
            continue;
        }
        if server.extensions.is_some() {
            omit.part(
                "extensions",
                &format!("the field 'extensions' of the server '{name}'"),
            )?;
        }
        let name = LibraryServerName::new(name)?;
        let settings = entry.mcp.get(&name).cloned().unwrap_or_default();
        let server = convert(server, settings)
            .map_err(|e| super::skill::in_file(&format!("server '{name}'"), &e))?;
        servers.insert(name, server);
    }
    Ok(servers)
}

/// Combine a server of the package with the settings of the manifest.
fn convert(server: McpServer, settings: ServerSettings) -> Result<LibraryServer> {
    let transport = match (server.r#type, server.command, server.url) {
        (McpType::Stdio, Some(command), None) if server.headers.is_none() => {
            if !settings.headers.is_empty() || settings.bearer.is_some() {
                return Err(config_invalid(
                    "it has a command and cannot get headers or bearer",
                ));
            }
            let own = server.env.unwrap_or_default();
            Transport::Stdio {
                command,
                args: server.args.unwrap_or_default(),
                env: combine(own, settings.env, EnvName::new)?,
                cwd: server.cwd,
                floating: settings.floating.unwrap_or_default(),
            }
        }
        (McpType::StreamableHttp, None, Some(url))
            if server.args.is_none() && server.env.is_none() && server.cwd.is_none() =>
        {
            if !settings.env.is_empty() || settings.floating.is_some() {
                return Err(config_invalid(
                    "it has a url and cannot get env or floating",
                ));
            }
            let own = server.headers.unwrap_or_default();
            Transport::Http {
                url,
                headers: combine(own, settings.headers, HeaderName::new)?,
                bearer: settings.bearer,
            }
        }
        _ => {
            return Err(config_invalid(
                "mcp.json gives it fields that do not belong to its type",
            ))
        }
    };
    Ok(LibraryServer {
        transport,
        harnesses: settings.harnesses,
    })
}

/// Join the literals of the package with the credentials of the manifest, which replace none.
fn combine<K: Ord + std::fmt::Display>(
    literals: BTreeMap<String, String>,
    credentials: BTreeMap<K, super::server::CredentialRef>,
    name: fn(String) -> Result<K, Error>,
) -> Result<BTreeMap<K, Setting>> {
    let mut settings = BTreeMap::new();
    for (key, value) in literals {
        settings.insert(name(key)?, Setting::Literal(value));
    }
    for (key, source) in credentials {
        if settings.contains_key(&key) {
            return Err(config_invalid(format!("the plugin already sets '{key}'")));
        }
        settings.insert(key, Setting::Credential(source));
    }
    Ok(settings)
}
