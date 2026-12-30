//! One MCP server of a Library, and the rules that both the operator's machine and a Node apply.

use super::{
    limits::{LIBRARY_ARGS_MAX, LIBRARY_COMMAND_CHARS_MAX, LIBRARY_ENV_MAX, LIBRARY_HEADERS_MAX},
    literal::{self, Placeholders, PLUGIN_DATA, PLUGIN_ROOT},
    names::{EnvName, HarnessId, HeaderName, LibraryLabel, LibraryServerName, LibraryVariable},
    paths::safe_path,
    pinned,
};
use crate::config_invalid;
use kleya_core::{Result, SecretName};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A secret that the operator has stored, or a session preset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "RawCredential")]
pub struct CredentialRef {
    /// The name of the secret or preset.
    pub credential: SecretName,
    /// Which of the values of `aws` or `azure`. Any other name stands for one value.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variable: Option<EnvName>,
}

/// The one form of a credential. Its errors never repeat the input, which can be the secret itself.
#[derive(Deserialize)]
#[serde(
    untagged,
    expecting = "a credential must be { credential = \"NAME\" } with the name of a stored secret or \
                 preset (a-z, 0-9 and -, a letter first, at most 32), and a variable only for aws \
                 and azure"
)]
enum RawCredential {
    Table(CredentialTable),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CredentialTable {
    credential: SecretName,
    variable: Option<EnvName>,
}

impl From<RawCredential> for CredentialRef {
    fn from(RawCredential::Table(raw): RawCredential) -> Self {
        Self {
            credential: raw.credential,
            variable: raw.variable,
        }
    }
}

impl CredentialRef {
    /// Refuse the presets that no server can use, and a missing or needless `variable`.
    fn validate(&self) -> Result<()> {
        let name = self.credential.as_str();
        match (name, &self.variable) {
            ("agent" | "git", _) => Err(config_invalid(format!(
                "an MCP server cannot use the preset '{name}'"
            ))),
            ("aws" | "azure", None) => Err(config_invalid(format!(
                "the credential '{name}' has several values and needs a variable"
            ))),
            ("aws" | "azure", Some(_)) | (_, None) => Ok(()),
            // The variable is not repeated, because it can be the secret itself.
            (_, Some(_)) => Err(config_invalid(format!(
                "the credential '{name}' stands for one value and takes no variable"
            ))),
        }
    }
}

/// The value of an environment variable or header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    untagged,
    expecting = "a value must be text, or { credential = \"NAME\" } with the name of a stored \
                 secret or preset (a-z, 0-9 and -, a letter first, at most 32), and a variable \
                 only for aws and azure"
)]
pub enum Setting {
    /// Public text.
    Literal(String),
    /// A value that is delivered separately and never written to a file.
    Credential(CredentialRef),
}

/// How a harness reaches a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Transport {
    /// A program that the harness starts.
    Stdio {
        /// Name on the `PATH`, absolute path, or `./` and a file of the plugin.
        command: String,
        /// Arguments.
        args: Vec<String>,
        /// Environment.
        env: BTreeMap<EnvName, Setting>,
        /// Working directory, below the home directory or in the plugin.
        cwd: Option<String>,
        /// Accept a command that fetches a program without an exact version.
        floating: bool,
    },
    /// Streamable HTTP.
    Http {
        /// Endpoint.
        url: String,
        /// Headers.
        headers: BTreeMap<HeaderName, Setting>,
        /// Credential for `Authorization: Bearer`.
        bearer: Option<CredentialRef>,
    },
}

/// An MCP server, as in `library.toml` and in the index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawServer", into = "RawServer")]
pub struct LibraryServer {
    /// How to reach it.
    pub transport: Transport,
    /// Harnesses that get it, sorted. `None` in a manifest means all of the Library.
    pub harnesses: Option<Vec<HarnessId>>,
}

/// Every field of both kinds of server. Empty ones are left out, so equal servers are equal text.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawServer {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    env: Option<BTreeMap<EnvName, Setting>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    floating: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    headers: Option<BTreeMap<HeaderName, Setting>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bearer: Option<CredentialRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    harnesses: Option<Vec<HarnessId>>,
}

impl TryFrom<RawServer> for LibraryServer {
    type Error = kleya_core::Error;

    fn try_from(raw: RawServer) -> Result<Self> {
        let transport = match (raw.command, raw.url) {
            (Some(command), None) => {
                if raw.headers.is_some() || raw.bearer.is_some() {
                    return Err(config_invalid(
                        "a server with a command cannot have headers or bearer",
                    ));
                }
                Transport::Stdio {
                    command,
                    args: raw.args.unwrap_or_default(),
                    env: raw.env.unwrap_or_default(),
                    cwd: raw.cwd,
                    floating: raw.floating.unwrap_or_default(),
                }
            }
            (None, Some(url)) => {
                let stdio = raw.args.is_some() || raw.env.is_some() || raw.cwd.is_some();
                if stdio || raw.floating.is_some() {
                    return Err(config_invalid(
                        "a server with a url cannot have args, env, cwd or floating",
                    ));
                }
                Transport::Http {
                    url,
                    headers: raw.headers.unwrap_or_default(),
                    bearer: raw.bearer,
                }
            }
            _ => {
                return Err(config_invalid(
                    "a server needs either a command or a url, and not both",
                ))
            }
        };
        let harnesses = raw.harnesses.map(sorted_harnesses).transpose()?;
        Ok(Self {
            transport,
            harnesses,
        })
    }
}

impl From<LibraryServer> for RawServer {
    fn from(server: LibraryServer) -> Self {
        let mut raw = Self {
            command: None,
            args: None,
            env: None,
            cwd: None,
            floating: None,
            url: None,
            headers: None,
            bearer: None,
            harnesses: server.harnesses,
        };
        match server.transport {
            Transport::Stdio {
                command,
                args,
                env,
                cwd,
                floating,
            } => {
                raw.command = Some(command);
                raw.args = Some(args).filter(|args| !args.is_empty());
                raw.env = Some(env).filter(|env| !env.is_empty());
                raw.cwd = cwd;
                raw.floating = floating.then_some(true);
            }
            Transport::Http {
                url,
                headers,
                bearer,
            } => {
                raw.url = Some(url);
                raw.headers = Some(headers).filter(|headers| !headers.is_empty());
                raw.bearer = bearer;
            }
        }
        raw
    }
}

/// Sort harnesses, of which there must be at least one and none twice.
pub(super) fn sorted_harnesses(mut harnesses: Vec<HarnessId>) -> Result<Vec<HarnessId>> {
    harnesses.sort_unstable();
    if harnesses.is_empty() || harnesses.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(config_invalid(
            "harnesses must name at least one harness and none twice",
        ));
    }
    debug_assert!(harnesses.len() <= HarnessId::ALL.len());
    Ok(harnesses)
}

/// How a server gets a credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialPlace {
    /// As an environment variable.
    Variable,
    /// As a header.
    Header,
    /// As the token of `Authorization: Bearer`.
    Bearer,
}

/// A credential of a server, with the variable that holds it on a Node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerCredential<'a> {
    /// The environment variable or header that gets the value.
    pub name: &'a str,
    /// What the server does with the value.
    pub place: CredentialPlace,
    /// Where the value comes from.
    pub source: &'a CredentialRef,
    /// The variable on the Node.
    pub variable: LibraryVariable,
}

impl LibraryServer {
    /// The credentials of this server, in the order of their names.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if two names give the same variable.
    pub fn credentials(&self, name: &LibraryServerName) -> Result<Vec<ServerCredential<'_>>> {
        use CredentialPlace::{Bearer, Header, Variable};
        let mut found: Vec<(&str, CredentialPlace, &CredentialRef)> = Vec::new();
        match &self.transport {
            Transport::Stdio { env, .. } => {
                found.extend(
                    env.iter()
                        .filter_map(|(k, v)| Some((k.as_str(), Variable, v.credential()?))),
                );
            }
            Transport::Http {
                headers, bearer, ..
            } => {
                found.extend(
                    bearer
                        .iter()
                        .map(|source| ("Authorization", Bearer, source)),
                );
                found.extend(
                    headers
                        .iter()
                        .filter_map(|(k, v)| Some((k.as_str(), Header, v.credential()?))),
                );
            }
        }
        let mut credentials: Vec<ServerCredential<'_>> = Vec::with_capacity(found.len());
        for (key, place, source) in found {
            let variable = LibraryVariable::of(name, key)?;
            if let Some(other) = credentials.iter().find(|c| c.variable == variable) {
                return Err(config_invalid(format!(
                    "'{}' and '{key}' would use the same variable {variable}",
                    other.name
                )));
            }
            credentials.push(ServerCredential {
                name: key,
                place,
                source,
                variable,
            });
        }
        Ok(credentials)
    }

    /// Apply every rule for one server, whose harnesses are already resolved.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] for the first rule that it breaks.
    pub fn validate(&self, name: &LibraryServerName, plugin: Option<&LibraryLabel>) -> Result<()> {
        match &self.transport {
            Transport::Stdio { .. } => self.check_stdio(plugin.is_some())?,
            Transport::Http {
                url,
                headers,
                bearer,
            } => {
                literal::check_url(url)?;
                check_headers(headers, bearer.is_some())?;
            }
        }
        for credential in self.credentials(name)? {
            credential.source.validate()?;
        }
        self.check_harnesses()
    }

    fn check_stdio(&self, plugin: bool) -> Result<()> {
        let Transport::Stdio {
            command,
            args,
            env,
            cwd,
            floating,
        } = &self.transport
        else {
            return Ok(());
        };
        let placeholders = if plugin {
            Placeholders::Allowed
        } else {
            Placeholders::Refused
        };
        check_command(command, plugin)?;
        check_count("args", args.len(), LIBRARY_ARGS_MAX)?;
        for (at, arg) in args.iter().enumerate() {
            literal::check(&format!("argument {}", at + 1), arg, placeholders)?;
        }
        check_count("env", env.len(), LIBRARY_ENV_MAX)?;
        let named = env.iter().map(|(name, value)| (name.as_str(), value));
        check_settings("variable", named, placeholders)?;
        if let Some(cwd) = cwd {
            check_cwd(cwd, plugin)?;
        }
        let reserved = |name: &EnvName| matches!(name.as_str(), "PLUGIN_ROOT" | "PLUGIN_DATA");
        if plugin && env.keys().any(reserved) {
            return Err(config_invalid(
                "env of a plugin sets PLUGIN_ROOT or PLUGIN_DATA",
            ));
        }
        if !floating && pinned::is_floating(command, args) {
            return Err(config_invalid(format!(
                "'{command}' fetches a program without an exact version. Pin it, or set \
                 floating = true"
            )));
        }
        Ok(())
    }

    /// Refuse a harness that cannot express this server.
    fn check_harnesses(&self) -> Result<()> {
        let Transport::Http {
            headers, bearer, ..
        } = &self.transport
        else {
            return Ok(());
        };
        let secret = bearer.is_some() || headers.values().any(|v| v.credential().is_some());
        let harnesses = self.harnesses.as_deref().unwrap_or(&HarnessId::ALL);
        if secret && harnesses.contains(&HarnessId::Antigravity) {
            return Err(config_invalid(
                "antigravity reads only literal headers and cannot use a credential here. Leave it \
                 out with harnesses, or give it a server with a command, which gets the \
                 credential in env",
            ));
        }
        let is_empty = |value: &Setting| matches!(value, Setting::Literal(text) if text.is_empty());
        let empty = headers.iter().find(|(_, value)| is_empty(value));
        if let Some((header, _)) = empty.filter(|_| harnesses.contains(&HarnessId::Omp)) {
            return Err(config_invalid(format!(
                "omp leaves out the header '{header}', because it is empty. Give it a value, or \
                 leave omp out with harnesses"
            )));
        }
        Ok(())
    }
}

impl Setting {
    /// The credential, if the value is one.
    #[must_use]
    pub const fn credential(&self) -> Option<&CredentialRef> {
        match self {
            Self::Literal(_) => None,
            Self::Credential(source) => Some(source),
        }
    }
}

fn check_count(what: &str, count: usize, max: usize) -> Result<()> {
    if count > max {
        return Err(config_invalid(format!(
            "{what} has more than {max} entries"
        )));
    }
    Ok(())
}

/// Check literal values, none of which may be a secret.
fn check_settings<'a>(
    what: &str,
    settings: impl Iterator<Item = (&'a str, &'a Setting)>,
    placeholders: Placeholders,
) -> Result<()> {
    for (name, value) in settings {
        let Setting::Literal(value) = value else {
            continue;
        };
        if literal::names_secret(name) {
            return Err(config_invalid(format!(
                "the {what} '{name}' must be a credential, because its name says that it is secret"
            )));
        }
        literal::check(&format!("the {what} '{name}'"), value, placeholders)?;
    }
    Ok(())
}

fn check_headers(headers: &BTreeMap<HeaderName, Setting>, bearer: bool) -> Result<()> {
    check_count("headers", headers.len(), LIBRARY_HEADERS_MAX)?;
    let mut lower: Vec<_> = headers
        .keys()
        .map(|name| name.as_str().to_ascii_lowercase())
        .collect();
    lower.extend(bearer.then(|| "authorization".to_owned()));
    lower.sort_unstable();
    if let Some([twice, _]) = lower.array_windows().find(|[one, two]| one == two) {
        return Err(config_invalid(format!("the header '{twice}' is set twice")));
    }
    let named = headers.iter().map(|(name, value)| (name.as_str(), value));
    check_settings("header", named, Placeholders::Refused)
}

/// Accept a name on the `PATH` and an absolute path, and for a plugin `./` and a path in it.
fn check_command(command: &str, plugin: bool) -> Result<()> {
    if command.is_empty() || command.chars().count() > LIBRARY_COMMAND_CHARS_MAX {
        return Err(config_invalid(format!(
            "command must have 1 to {LIBRARY_COMMAND_CHARS_MAX} characters"
        )));
    }
    literal::check("command", command, Placeholders::Refused)?;
    if command.starts_with('-') {
        return Err(config_invalid("command begins with '-'"));
    }
    if !command.contains('/') {
        return Ok(());
    }
    if plugin {
        let file = command.strip_prefix("./").ok_or_else(|| {
            config_invalid("command of a plugin must be a name or begin with './'")
        })?;
        return safe_path(file);
    }
    if !command.starts_with('/') {
        return Err(config_invalid("command must be a name or an absolute path"));
    }
    Ok(())
}

/// Accept a directory below the home directory, or for a plugin one below its root or data.
fn check_cwd(cwd: &str, plugin: bool) -> Result<()> {
    if cwd.is_empty() || cwd.chars().count() > LIBRARY_COMMAND_CHARS_MAX {
        return Err(config_invalid(format!(
            "cwd must have 1 to {LIBRARY_COMMAND_CHARS_MAX} characters"
        )));
    }
    if !plugin {
        literal::check("cwd", cwd, Placeholders::Refused)?;
        return safe_path(cwd);
    }
    let (_, below) = split_plugin_cwd(cwd).ok_or_else(|| {
        config_invalid("cwd of a plugin must begin with './', '${PLUGIN_ROOT}' or '${PLUGIN_DATA}'")
    })?;
    if below.is_empty() {
        return Ok(());
    }
    literal::check("cwd", below, Placeholders::Refused)?;
    safe_path(below)
}

/// Split the `cwd` of a plugin into the directory it begins in and the path below that.
pub(super) fn split_plugin_cwd(cwd: &str) -> Option<(&'static str, &str)> {
    if let Some(below) = cwd.strip_prefix("./") {
        return Some((PLUGIN_ROOT, below));
    }
    [PLUGIN_ROOT, PLUGIN_DATA].into_iter().find_map(|base| {
        let rest = cwd.strip_prefix(base)?;
        match rest.strip_prefix('/') {
            Some(below) => Some((base, below)),
            None => rest.is_empty().then_some((base, "")),
        }
    })
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
