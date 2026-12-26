//! Validated persistent machine configuration, job snapshots, and terminal
//! launch adapters.

use crate::{config_invalid, FILE_MAX, FRAME_MAX};
use kleya_core::{remote::MemorySize, Result};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::{
    collections::BTreeMap,
    path::{Component, Path},
};

/// Maximum number of arguments in a [`RemoteArgv`], including the executable.
pub const ARGV_MAX_LEN: usize = 256;
/// Maximum number of direct commands in a [`RemoteJob`].
pub const JOB_COMMANDS_MAX: usize = 64;

const _: () = assert!(ARGV_MAX_LEN >= 1);
const _: () = assert!(JOB_COMMANDS_MAX >= 1);

/// Job or machine environment overlay.
pub type Environment = BTreeMap<String, String>;

/// Parse a bounded JSON document without echoing untrusted user input in diagnostics.
fn parse_bounded<'a, T: Deserialize<'a>>(input: &'a [u8], max: usize) -> Result<T> {
    assert!(max > 0, "document size bound must be positive");
    if input.len() > max {
        return Err(config_invalid("remote document exceeds size limit"));
    }
    serde_json::from_slice(input).map_err(|e| {
        config_invalid(format!(
            "invalid remote document at line {} column {}",
            e.line(),
            e.column()
        ))
    })
}

// Missing fields are optional, but explicit JSON `null` is only legal where allowed.
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// Reject absolute, escaping, NUL-containing, or ambiguous paths.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if `path` is empty, contains a
/// NUL byte, or includes root/parent/prefix components.
pub fn relative(path: &str) -> Result<()> {
    if path.is_empty()
        || path.contains('\0')
        || !Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(config_invalid(
            "expected a home-relative path without traversal",
        ));
    }
    Ok(())
}

/// Validate a literal argv slice, preserving empty non-program arguments.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if `args` is empty, has an
/// empty program name, exceeds [`ARGV_MAX_LEN`], or contains NUL bytes.
pub fn validate_argv(args: &[String]) -> Result<()> {
    if args.first().is_none_or(String::is_empty)
        || args.len() > ARGV_MAX_LEN
        || args.iter().any(|s| s.contains('\0'))
    {
        return Err(config_invalid(
            "expected a nonempty program and at most 256 NUL-free arguments including the program",
        ));
    }
    Ok(())
}

fn validate_settings(version: u8, cwd: Option<&str>, env: &Environment) -> Result<()> {
    if version != 1 {
        return Err(config_invalid("expected remote document version 1"));
    }
    if let Some(path) = cwd {
        relative(path)?;
    }
    for (name, value) in env {
        if name.is_empty()
            || name.as_bytes()[0].is_ascii_digit()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            || value.contains('\0')
        {
            return Err(config_invalid("invalid remote environment variable"));
        }
    }
    Ok(())
}

/// Validated direct process invocation (`program` plus literal arguments).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteArgv(Vec<String>);

impl RemoteArgv {
    /// Construct a validated [`RemoteArgv`].
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if [`validate_argv`] fails.
    pub fn new(args: Vec<String>) -> Result<Self> {
        validate_argv(&args)?;
        debug_assert!((1..=ARGV_MAX_LEN).contains(&args.len()));
        Ok(Self(args))
    }

    /// Borrow the literal argv slice (executable first).
    #[must_use]
    pub fn as_slice(&self) -> &[String] {
        &self.0
    }

    /// Borrow the executable name (guaranteed nonempty).
    #[must_use]
    pub fn program(&self) -> &str {
        &self.0[0]
    }

    /// Borrow arguments after the executable.
    #[must_use]
    pub fn args(&self) -> &[String] {
        &self.0[1..]
    }

    /// Consume and return the underlying `Vec<String>`.
    #[must_use]
    pub fn into_vec(self) -> Vec<String> {
        self.0
    }
}

impl AsRef<[String]> for RemoteArgv {
    fn as_ref(&self) -> &[String] {
        &self.0
    }
}

impl From<RemoteArgv> for Vec<String> {
    fn from(value: RemoteArgv) -> Self {
        value.0
    }
}

impl TryFrom<Vec<String>> for RemoteArgv {
    type Error = kleya_core::Error;

    fn try_from(value: Vec<String>) -> Result<Self> {
        Self::new(value)
    }
}

impl Serialize for RemoteArgv {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RemoteArgv {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = Vec::<String>::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// Terminal session creation response syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdapterResult {
    /// Single line reference.
    Line,
    /// Rex JSON creation result (`{"session_id": "..."}`).
    RexJson,
}

/// Operator-selected terminal launcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalAdapter {
    /// Display name.
    pub name: String,
    /// Executable and fixed literal arguments.
    pub launch: RemoteArgv,
    /// Creation result contract.
    pub result: AdapterResult,
}

impl TerminalAdapter {
    /// Validate invariants on an already constructed adapter.
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if `name` is empty or contains NUL,
    /// or if `launch` fails validation.
    pub fn validate(&self) -> Result<()> {
        if self.name.is_empty() || self.name.contains('\0') {
            return Err(config_invalid("invalid adapter name"));
        }
        validate_argv(self.launch.as_slice())
    }

    /// Parse and validate a standalone local adapter JSON document (`<= 1 MiB`).
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] on size, syntax, or validation failure.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let adapter: Self = parse_bounded(bytes, FILE_MAX)?;
        adapter.validate()?;
        Ok(adapter)
    }
}

/// Persistent Node machine settings, replaced atomically as a unit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteMachine {
    /// Format version (must be `1`).
    pub version: u8,
    /// Default working directory beneath the development user's home.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    /// Non-secret environment defaults.
    #[serde(default, deserialize_with = "kleya_core::sources::unique_map")]
    pub env: Environment,
    /// Managed UTF-8 files under `.config/` (excluding `.config/kleya`).
    #[serde(default, deserialize_with = "kleya_core::sources::unique_map")]
    pub files: BTreeMap<String, String>,
    /// Optional terminal launcher on the Node.
    pub terminal: Option<TerminalAdapter>,
    /// Memory for each session that has no limit of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemorySize>,
}

impl RemoteMachine {
    /// Validate a constructed [`RemoteMachine`].
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if any field violates contract bounds.
    pub fn validate(&self) -> Result<()> {
        validate_settings(self.version, self.cwd.as_deref(), &self.env)?;
        if let Some(t) = &self.terminal {
            t.validate()?;
        }
        for (path, contents) in &self.files {
            let suffix = path
                .strip_prefix(".config/")
                .ok_or_else(|| config_invalid("files must be below .config/"))?;
            relative(suffix)?;
            if Path::new(path)
                .ancestors()
                .skip(1)
                .filter_map(Path::to_str)
                .any(|parent| self.files.contains_key(parent))
            {
                return Err(config_invalid("a machine file cannot also be a directory"));
            }
            if suffix.split('/').any(|s| s.is_empty() || s == ".")
                || Path::new(suffix).starts_with("kleya")
                || contents.contains('\0')
            {
                return Err(config_invalid("invalid or reserved machine file"));
            }
        }
        Ok(())
    }

    /// Parse and validate a full replacement machine JSON document (`<= 1 MiB`).
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] on size, syntax, or validation failure.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let machine: Self = parse_bounded(bytes, FILE_MAX)?;
        machine.validate()?;
        Ok(machine)
    }
}

/// Immutable job snapshot. Script paths are resolved on the controller only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteJob {
    /// Format version (must be `1`).
    pub version: u8,
    /// Override of the machine working directory.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    /// Environment overrides for the lifetime of this job.
    #[serde(default, deserialize_with = "kleya_core::sources::unique_map")]
    pub env: Environment,
    /// Relative script path resolved against the local job document directory.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub script: Option<String>,
    /// Ordered direct invocations (`1..=64`).
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub commands: Option<Vec<RemoteArgv>>,
}

impl RemoteJob {
    /// Validate a constructed [`RemoteJob`].
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] if commands, script, cwd, or env are invalid.
    pub fn validate(&self) -> Result<()> {
        validate_settings(self.version, self.cwd.as_deref(), &self.env)?;
        if let Some(path) = &self.script {
            relative(path)?;
        }
        if let Some(commands) = &self.commands {
            if !(1..=JOB_COMMANDS_MAX).contains(&commands.len()) {
                return Err(config_invalid("expected 1 to 64 commands"));
            }
            for command in commands {
                validate_argv(command.as_slice())?;
            }
        } else if self.script.is_none() {
            return Err(config_invalid("expected a script or commands"));
        }
        Ok(())
    }

    /// Parse and validate a job JSON document (`<= 64 KiB`).
    ///
    /// # Errors
    ///
    /// Returns [`kleya_core::Error::ConfigInvalid`] on size, syntax, or validation failure.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let job: Self = parse_bounded(bytes, FRAME_MAX)?;
        job.validate()?;
        Ok(job)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_argv_enforces_bounds() {
        assert!(RemoteArgv::new(vec![]).is_err());
        assert!(RemoteArgv::new(vec![String::new()]).is_err());
        assert!(RemoteArgv::new(vec!["sh".into(), "a\0b".into()]).is_err());
        let at_limit = vec!["x".to_string(); ARGV_MAX_LEN];
        assert!(RemoteArgv::new(at_limit).is_ok());
        let above_limit = vec!["x".to_string(); ARGV_MAX_LEN + 1];
        assert!(RemoteArgv::new(above_limit).is_err());

        // Empty non-program arguments are preserved.
        let argv = RemoteArgv::new(vec!["echo".into(), String::new()]).unwrap();
        assert_eq!(argv.program(), "echo");
        assert_eq!(argv.args(), &[String::new()]);
        let json = serde_json::to_string(&argv).unwrap();
        assert_eq!(json, r#"["echo",""]"#);
        let roundtrip: RemoteArgv = serde_json::from_str(&json).unwrap();
        assert_eq!(roundtrip, argv);
    }

    #[test]
    fn strict_machine_documents() {
        for text in [
            r#"{"version":2}"#,
            r#"{"version":1,"env":{"A":"a","A":"b"}}"#,
            r#"{"version":1,"version":1}"#,
            r#"{"version":1,"cwd":null}"#,
            r#"{"version":1,"cwd":"../escape"}"#,
            r#"{"version":1,"env":{"9X":"x"}}"#,
            r#"{"version":1,"files":{".config/kleya/key":""}}"#,
            r#"{"version":1,"files":{".config/../a":""}}"#,
            r#"{"version":1,"files":{".config/a":"x",".config/a/b":"y"}}"#,
            r#"{"version":1,"files":{"outside":"x"}}"#,
            r#"{"version":1,"terminal":{"name":"a","launch":[""],"result":"line"}}"#,
            r#"{"version":1,"unknown":true}"#,
        ] {
            assert!(
                RemoteMachine::parse(text.as_bytes()).is_err(),
                "expected rejection for {text}"
            );
        }
        let valid =
            RemoteMachine::parse(br#"{"version":1,"files":{".config/a":"x"},"terminal":null}"#)
                .unwrap();
        assert_eq!(valid.files.get(".config/a").map(String::as_str), Some("x"));
        assert!(valid.terminal.is_none());
    }

    #[test]
    fn strict_job_documents_and_size_boundary() {
        for text in [
            r#"{"version":1,"script":"/x"}"#,
            r#"{"version":1,"commands":[]}"#,
            r#"{"version":1,"script":"a","commands":null}"#,
            r#"{"version":1,"commands":[["a","\u0000"]]}"#,
            r#"{"version":1,"script":"../x"}"#,
            r#"{"version":1}"#,
        ] {
            assert!(
                RemoteJob::parse(text.as_bytes()).is_err(),
                "expected rejection for {text}"
            );
        }
        let mut data = br#"{"version":1,"commands":[["a",""]]}"#.to_vec();
        data.resize(FRAME_MAX, b' ');
        assert!(RemoteJob::parse(&data).is_ok_and(|j| j.cwd.is_none()));
        data.push(b' ');
        assert!(RemoteJob::parse(&data).is_err());
    }

    #[test]
    fn terminal_adapter_roundtrip() {
        let raw = br#"{"name":"rex","launch":["/usr/bin/rex","new"],"result":"rex-json"}"#;
        let parsed = TerminalAdapter::parse(raw).unwrap();
        assert_eq!(parsed.name, "rex");
        assert_eq!(parsed.result, AdapterResult::RexJson);
        assert_eq!(parsed.launch.program(), "/usr/bin/rex");
        let serialized = serde_json::to_vec(&parsed).unwrap();
        assert_eq!(TerminalAdapter::parse(&serialized).unwrap(), parsed);
    }
}
