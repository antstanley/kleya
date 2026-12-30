//! Secrets for the MCP servers of a Library: which server gets which, and the packet for a Node.

use super::{
    delivery::{ask_noded, prepare_to_send, unreadable, NOT_KNOWN},
    invalid, io, now_unix,
    plan::{Consented, Outgoing, Values},
    variables_of, Result, StoredUse,
};
use crate::{
    bus::KleyadBus,
    creds::{DeliveredAs, SecretInfo, SecretStore, ServerDigests},
};
use kleya_core::{util::shell_word, Blake3Digest, Error, SecretName};
use kleya_ipc::HostBinding;
use node_core::{
    library::{
        limits::LIBRARY_CONTROL_BYTES_MAX, IndexedServer, Library, LibraryPacket, LibraryServer,
        LibraryServerName, LibraryVariable, ServerCredential, Setting as LibrarySetting, Transport,
    },
    NodeControlReply, NodeControlRequest,
};
use std::{collections::BTreeMap, ffi::OsString, io::Write};
use tokio::process::Command;

/// Keep the credentials for MCP servers, which a harness or shell on a Node has in its
/// environment, from `daemon`. It outlives both, and also the end of the credentials.
pub(crate) fn withhold_from(daemon: &mut Command) {
    withhold(daemon, std::env::vars_os().map(|(name, _)| name));
}

fn withhold(daemon: &mut Command, inherited: impl Iterator<Item = OsString>) {
    for name in inherited {
        if name.to_str().is_some_and(is_for_a_server) {
            daemon.env_remove(name);
        }
    }
}

pub(crate) fn is_for_a_server(name: &str) -> bool {
    LibraryVariable::new(name).is_ok()
}

/// Longest command or URL in a question, in characters. The rest is left out, and that is said.
const SHOWN_CHARS_MAX: usize = 256;

/// One credential of one server.
#[derive(Debug, Clone)]
pub struct Need<'a> {
    name: &'a LibraryServerName,
    /// Of the whole definition of the server.
    digest: Blake3Digest,
    credential: ServerCredential<'a>,
    /// Its command or URL, as the operator reads it.
    shown: String,
    /// What else its definition has.
    rest: Vec<String>,
}

/// What the servers of `library` need, in the order of the servers.
///
/// # Errors
///
/// Returns [`Error::ConfigInvalid`] for a variable that its preset never has, so that nobody is
/// asked in vain.
pub(crate) fn needs_of(library: &Library) -> Result<Vec<Need<'_>>> {
    needs_of_some(library, |_, _| true)
}

/// [`needs_of`] for the servers that `is_wanted` names.
pub(crate) fn needs_of_some(
    library: &Library,
    is_wanted: impl Fn(&LibraryServerName, &LibraryServer) -> bool,
) -> Result<Vec<Need<'_>>> {
    let mut needs = Vec::new();
    for (name, entry) in &library.index().servers {
        if !is_wanted(name, &entry.server) {
            continue;
        }
        let credentials = entry.server.credentials(name)?;
        if credentials.is_empty() {
            continue;
        }
        let digest = library.server_digest(name)?;
        let digest = digest.ok_or_else(|| io("a server was left out"))?;
        for credential in credentials {
            check_variable(name, &credential)?;
            needs.push(Need {
                name,
                digest: digest.clone(),
                credential,
                shown: shown(&entry.server),
                rest: rest(entry),
            });
        }
    }
    Ok(needs)
}

fn check_variable(name: &LibraryServerName, credential: &ServerCredential<'_>) -> Result<()> {
    let preset = credential.source.credential.as_str();
    let known = variables_of(preset).unwrap_or_default();
    match &credential.source.variable {
        Some(variable) if !known.contains(&variable.as_str()) => {
            // It is not repeated, because it can be the secret itself.
            Err(invalid(&format!(
                "the server '{name}' names a variable that the credential '{preset}' does not \
                 have, which has {}",
                known.join(", ")
            )))
        }
        _ => Ok(()),
    }
}

/// The command line or URL of a server, cut if it is long.
fn shown(server: &LibraryServer) -> String {
    let whole = match &server.transport {
        Transport::Stdio { command, args, .. } => {
            let words = std::iter::once(command).chain(args);
            let words: Vec<_> = words.map(|word| shell_word(word)).collect();
            words.join(" ")
        }
        Transport::Http { url, .. } => url.clone(),
    };
    if whole.chars().count() <= SHOWN_CHARS_MAX {
        return whole;
    }
    let begin: String = whole.chars().take(SHOWN_CHARS_MAX).collect();
    format!("{begin}… cut, see kleya library check")
}

/// What a definition has beside the command line or URL and the credentials, by name. A value can
/// be long, and that of a header is shown nowhere.
fn rest(entry: &IndexedServer) -> Vec<String> {
    let mut parts = Vec::new();
    let mut add = |what: &str, name: &str, value: &LibrarySetting| {
        if value.credential().is_none() {
            parts.push(format!("the {what} {name}"));
        }
    };
    match &entry.server.transport {
        Transport::Stdio {
            env, cwd, floating, ..
        } => {
            for (name, value) in env {
                add("variable", name.as_str(), value);
            }
            if let Some(cwd) = cwd {
                parts.push(format!("the directory {}", shell_word(cwd)));
            }
            if *floating {
                parts.push("a program without an exact version".to_owned());
            }
        }
        Transport::Http { headers, .. } => {
            for (name, value) in headers {
                add("header", name.as_str(), value);
            }
        }
    }
    if let Some(plugin) = &entry.plugin {
        parts.push(format!("the files of the plugin {plugin}"));
    }
    parts
}

impl Need<'_> {
    pub(crate) fn secret(&self) -> &SecretName {
        &self.credential.source.credential
    }

    pub(crate) const fn server_name(&self) -> &LibraryServerName {
        self.name
    }

    pub(crate) const fn digest(&self) -> &Blake3Digest {
        &self.digest
    }

    /// The server, as in `docs (https://mcp.example.com/docs)`.
    pub(crate) fn server(&self) -> String {
        format!("{} ({})", self.name, self.shown)
    }

    /// The secret and what gets it, as in `docs as Authorization`.
    pub(crate) fn credential(&self) -> String {
        let (secret, name) = (self.secret(), self.credential.name);
        match &self.credential.source.variable {
            Some(variable) if variable.as_str() != name => {
                format!("{variable} of {secret} as {name}")
            }
            _ => format!("{secret} as {name}"),
        }
    }

    /// The one value that this server gets of those that its source has.
    fn pick<'v>(&self, values: &'v Values) -> Result<&'v str> {
        let found = match &self.credential.source.variable {
            Some(variable) => values.get(variable.as_str()),
            None if values.len() == 1 => values.values().next(),
            None => None,
        };
        let found = found.map(|value| value.as_str());
        found.ok_or_else(|| {
            invalid(&format!(
                "{} did not give the value for the server '{}'; nothing was sent",
                self.secret(),
                self.name
            ))
        })
    }
}

/// The servers among `needs` that get the secret `secret`, each with the digest of its definition.
pub(crate) fn servers_with(needs: &[Need<'_>], secret: &SecretName) -> ServerDigests {
    let own = needs.iter().filter(|need| need.secret() == secret);
    own.map(|need| (need.name.clone(), need.digest.clone()))
        .collect()
}

/// One line for each server that gets one of `secrets`: name, fingerprint and server.
pub(crate) fn table_of_servers<'s>(
    secrets: impl Iterator<Item = &'s SecretInfo>,
    needs: &[Need<'_>],
) -> Vec<String> {
    let secrets: Vec<_> = secrets.collect();
    let width = secrets.iter().map(|it| it.name.as_str().len()).max();
    let width = width.unwrap_or(0);
    let rows = secrets.iter().flat_map(|info| {
        let own = needs.iter().filter(|need| *need.secret() == info.name);
        let (name, print) = (info.name.as_str(), &info.fingerprint);
        own.map(move |need| format!("  {name:width$}  {print}  for {}", need.server()))
    });
    let mut rows: Vec<String> = rows.collect();
    // A server can use one secret twice.
    rows.dedup();
    debug_assert!(rows.len() >= secrets.len());
    rows
}

/// One line for each server that gets one of `secrets` and has more than [`table_of_servers`]
/// shows.
pub(crate) fn rest_of_servers(secrets: &[SecretInfo], needs: &[Need<'_>]) -> Vec<String> {
    let is_named = |need: &&Need<'_>| secrets.iter().any(|it| it.name == *need.secret());
    rest_of_needs(needs.iter().filter(is_named))
}

/// One line for each server of `needs` that has more than its command line or URL.
pub(crate) fn rest_of_needs<'n>(needs: impl Iterator<Item = &'n Need<'n>>) -> Vec<String> {
    let own = needs.filter(|need| !need.rest.is_empty());
    let mut rows: Vec<String> = own
        .map(|need| format!("  {} has {}", need.name, need.rest.join(", ")))
        .collect();
    // The needs of one server follow each other.
    rows.dedup();
    rows
}

/// The servers of a Library as the receivers of stored secrets.
#[derive(Debug, Clone, Copy)]
pub struct ToServers<'a> {
    /// The Library, as the operator named it.
    pub library: &'a str,
    pub needs: &'a [Need<'a>],
    /// Whether somebody has changed on the Node what Kleya wrote there. A server can then be
    /// another one than in the Library.
    pub changed_on_node: bool,
}

impl ToServers<'_> {
    /// The servers that get the secret `name`.
    pub(super) fn of(&self, name: &SecretName) -> ServerDigests {
        servers_with(self.needs, name)
    }
}

/// Values for the servers of one Library, which the operator has agreed to send to one Node.
pub(crate) struct ForServers<'a> {
    store: &'a SecretStore,
    library: Blake3Digest,
    packet: LibraryPacket,
    stored: Vec<StoredUse>,
    copy_hours: Option<u64>,
    to: ToServers<'a>,
}

impl<'a> ForServers<'a> {
    /// Get the values, and give each server its own.
    pub(crate) fn issue(
        consented: &Consented<'_, 'a>,
        library: &Library,
        to: ToServers<'a>,
    ) -> Result<Self> {
        let needs = to.needs;
        let (all, expires) = consented.values()?;
        let mut stored = Vec::new();
        let mut packet = LibraryPacket {
            expires,
            values: BTreeMap::new(),
        };
        for need in needs {
            let values = all.get(need.secret());
            let secret = need.pick(values.ok_or_else(|| io("a credential was left out"))?)?;
            let value = need.credential.value_for(secret);
            let mut value = value.map_err(|error| not_for(need, error))?;
            let variable = need.credential.variable.clone();
            if let Some(found) = consented.stored(need.secret()) {
                stored.push(StoredUse {
                    delivered_as: DeliveredAs::Library(variable.clone()),
                    ..found.clone()
                });
            }
            packet.values.insert(variable, std::mem::take(&mut *value));
        }
        // What the Node will check too.
        packet.check(library, now_unix()?)?;
        assert_eq!(packet.values.len(), needs.len());
        Ok(Self {
            store: consented.store(),
            library: library.digest().clone(),
            packet,
            stored,
            copy_hours: consented.copy_hours(),
            to,
        })
    }

    /// The values for a harness that this command starts right after that.
    pub(crate) fn for_harness(self) -> Result<LibraryPacket> {
        let outgoing = Outgoing {
            stored: &self.stored,
            servers: Some(self.to),
            copy_hours: self.copy_hours,
            expires: self.packet.expires,
        };
        prepare_to_send(self.store, None, &outgoing, None)?;
        Ok(self.packet)
    }

    /// Take the last steps before the values leave this machine: their size, the trust in the
    /// Node, the clock and the list of deliveries. The caller sends right after that.
    pub(crate) fn prepare(self, node: (&str, &HostBinding)) -> Result<Ready> {
        let expires = self.packet.expires;
        let request = NodeControlRequest::LibraryCredentials {
            library: self.library,
            packet: self.packet,
        };
        check_size(&request)?;
        let outgoing = Outgoing {
            stored: &self.stored,
            servers: Some(self.to),
            copy_hours: self.copy_hours,
            expires,
        };
        prepare_to_send(self.store, Some(node), &outgoing, Some(expires))?;
        Ok(Ready { request, expires })
    }
}

#[cfg(test)]
impl ForServers<'_> {
    pub(super) const fn packet(&self) -> &LibraryPacket {
        &self.packet
    }

    pub(super) fn stored(&self) -> &[StoredUse] {
        &self.stored
    }
}

fn not_for(need: &Need<'_>, error: Error) -> Error {
    match error {
        Error::ConfigInvalid { reason } => invalid(&format!(
            "the server '{}' cannot get {}: {reason}; nothing was sent",
            need.name,
            need.secret()
        )),
        other => other,
    }
}

/// Counts what is written, and leaves no copy of it behind.
struct Count(usize);

impl Write for Count {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Refuse a request that the Node would not take, before it is in the list of deliveries.
fn check_size(request: &NodeControlRequest) -> Result<()> {
    let mut size = Count(0);
    serde_json::to_writer(&mut size, request).map_err(|_| io("cannot encode the credentials"))?;
    if size.0 > LIBRARY_CONTROL_BYTES_MAX {
        return Err(invalid(&format!(
            "the credentials of this Library are too large together for one delivery, which has at \
             most {LIBRARY_CONTROL_BYTES_MAX} bytes; nothing was sent"
        )));
    }
    Ok(())
}

/// A request that is in the list of deliveries and has not been sent.
pub(crate) struct Ready {
    request: NodeControlRequest,
    /// Unix time at which the Node wipes the values.
    pub(crate) expires: u64,
}

impl Ready {
    /// Send the values. An error means that the Node can have them nevertheless, unless it is the
    /// answer of the Node itself.
    pub(crate) async fn send(self, bus: &mut KleyadBus, binding: &HostBinding) -> Result<Taken> {
        match ask_noded(bus, binding, &self.request, NOT_KNOWN).await? {
            NodeControlReply::Ok => Ok(Taken::Yes),
            NodeControlReply::Invalid { reason } => Ok(Taken::No(reason)),
            NodeControlReply::Health { .. } => Err(unreadable(NOT_KNOWN)),
        }
    }
}

/// What the Node says about a delivery.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Taken {
    Yes,
    /// With its reason. It has kept nothing of it.
    No(String),
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(super) mod tests {
    use super::*;
    use crate::creds::store_tests;
    use node_core::library::{assemble, LibrarySources};

    /// A Library with the servers `mcp`.
    pub(in crate::session) fn library(mcp: &serde_json::Value) -> Library {
        let manifest = serde_json::json!({
            "version": 1, "name": "team", "harnesses": ["codex"], "mcp": mcp,
        });
        let manifest = serde_json::from_value(manifest).unwrap();
        assemble(&manifest, LibrarySources::default()).unwrap().0
    }

    fn with_argument(argument: &str) -> Library {
        library(&serde_json::json!({"issues": {
            "command": "sh", "args": [argument],
            "env": {"ISSUES_TOKEN": {"credential": "github"}},
        }}))
    }

    #[test]
    fn a_daemon_gets_every_variable_but_those_of_servers() {
        let mut daemon = Command::new("kleyad");
        let names = ["PATH", "KLEYA_MCP_DOCS__TOKEN", "KLEYA_RUNTIME_DIR"];
        withhold(&mut daemon, names.into_iter().map(OsString::from));
        let removed: Vec<_> = daemon.as_std().get_envs().collect();
        assert_eq!(removed, [("KLEYA_MCP_DOCS__TOKEN".as_ref(), None)]);
    }

    #[test]
    fn a_long_command_is_cut_and_that_is_said() {
        let room = SHOWN_CHARS_MAX - "sh ".len();
        for (chars, is_whole) in [(room - 1, true), (room, true), (room + 1, false)] {
            let argument = "x".repeat(chars);
            let library = with_argument(&argument);
            let server = needs_of(&library).unwrap()[0].server();
            assert_eq!(server == format!("issues (sh {argument})"), is_whole);
            assert_eq!(server.contains("… cut, see"), !is_whole, "{server}");
        }
        // Where an argument ends is to be seen.
        let library = with_argument("a b) and other (sh");
        let server = needs_of(&library).unwrap()[0].server();
        assert_eq!(server, "issues (sh 'a b) and other (sh')");
    }

    #[test]
    fn what_a_line_does_not_show_of_a_server_is_named() {
        let library = library(&serde_json::json!({
            "docs": {"url": "https://a.example", "bearer": {"credential": "docs"},
                "headers": {"X-Key": {"credential": "docs"}, "X-Mode": "public-value"}},
            "other": {"command": "sh", "cwd": "o",
                "env": {"KEY": {"credential": "npm"}}},
            "plain": {"command": "sh", "env": {"KEY": {"credential": "docs"}}},
            "tool": {"command": "npx", "args": ["tool"], "cwd": "my work", "floating": true,
                "env": {"HOST": "public-value", "KEY": {"credential": "docs"}}},
        }));
        let mut needs = needs_of(&library).unwrap();
        let docs = |name| {
            let tmp = tempfile::tempdir().unwrap();
            let store = SecretStore::at(tmp.path().join("creds"), None);
            let (value, variable) = (store_tests::value("marker"), store_tests::variable("A_KEY"));
            store.store(&store_tests::name(name), variable, value, 7)
        };
        let secrets = [docs("docs").unwrap()];
        let expected = [
            "  docs has the header X-Mode",
            "  tool has the variable HOST, the directory 'my work', a program without an exact \
             version",
        ];
        assert_eq!(rest_of_servers(&secrets, &needs), expected);
        needs.retain(|need| need.name.as_str() == "plain");
        assert_eq!(rest_of_servers(&secrets, &needs), Vec::<String>::new());

        let mut entry = library.index().servers.values().next().unwrap().clone();
        entry.plugin = Some(node_core::library::LibraryLabel::new("p").unwrap());
        let of_plugin = ["the header X-Mode", "the files of the plugin p"];
        assert_eq!(rest(&entry), of_plugin);
    }

    #[test]
    fn a_variable_that_its_preset_does_not_have_is_refused_and_not_repeated() {
        for (preset, variable, is_known) in [
            ("aws", "AWS_SESSION_TOKEN", true),
            ("azure", "AZURE_CLIENT_SECRET", true),
            ("aws", "MARKER_0815", false),
            ("azure", "AWS_SESSION_TOKEN", false),
        ] {
            let library = library(&serde_json::json!({"cloud": {
                "command": "sh",
                "env": {"CLOUD_KEY": {"credential": preset, "variable": variable}},
            }}));
            match needs_of(&library) {
                Ok(needs) => {
                    assert!(is_known);
                    let expected = format!("{variable} of {preset} as CLOUD_KEY");
                    assert_eq!(needs[0].credential(), expected);
                }
                Err(error) => {
                    let text = error.to_string();
                    assert!(!is_known && text.contains("the server 'cloud'"), "{text}");
                    assert!(!text.contains(variable), "{text}");
                }
            }
        }
    }

    #[test]
    fn a_name_without_a_variable_stands_for_one_value() {
        let library = with_argument("x");
        let need = &needs_of(&library).unwrap()[0];
        let values = |names: &[&str]| -> Values {
            let marked = |name: &&str| ((*name).to_owned(), "marker-value".to_owned().into());
            names.iter().map(marked).collect()
        };
        assert_eq!(need.pick(&values(&["A_TOKEN"])).unwrap(), "marker-value");
        // Which of two is meant is not for kleya to guess.
        for names in [&[][..], &["A_TOKEN", "B_TOKEN"]] {
            let refused = need.pick(&values(names)).unwrap_err().to_string();
            assert!(refused.contains("nothing was sent") && !refused.contains("marker"));
        }
    }

    #[test]
    fn a_variable_of_the_same_name_is_shown_once() {
        let library = library(&serde_json::json!({"cloud": {
            "command": "sh",
            "env": {"AWS_SESSION_TOKEN": {
                "credential": "aws", "variable": "AWS_SESSION_TOKEN",
            }},
        }}));
        let needs = needs_of(&library).unwrap();
        assert_eq!(needs[0].credential(), "aws as AWS_SESSION_TOKEN");
    }

    #[test]
    fn a_request_has_a_limit() {
        let request = |bytes: usize| {
            let library = with_argument("x");
            let variable = needs_of(&library).unwrap()[0].credential.variable.clone();
            NodeControlRequest::LibraryCredentials {
                library: library.digest().clone(),
                packet: LibraryPacket {
                    expires: 1,
                    values: [(variable, "x".repeat(bytes))].into(),
                },
            }
        };
        let around = serde_json::to_vec(&request(0)).unwrap().len();
        let most = LIBRARY_CONTROL_BYTES_MAX - around;
        for (bytes, fits) in [(most - 1, true), (most, true), (most + 1, false)] {
            let checked = check_size(&request(bytes));
            assert_eq!(checked.is_ok(), fits, "{bytes}");
            let too_large = checked.err().map(|error| error.to_string());
            assert!(!too_large.is_some_and(|text| text.contains("xxx")));
        }
    }
}
