//! Shared, provider-independent service input contracts.
use crate::{Error, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Component, Path},
};

mod memory;

pub use memory::MemorySize;

/// Maximum machine config, adapter config or script size.
pub const FILE_MAX: usize = 1024 * 1024;
/// Maximum job document or control frame size.
pub const FRAME_MAX: usize = 64 * 1024;
/// A direct process invocation, including the executable.
pub type Argv = Vec<String>;
/// Job or machine environment overlay.
pub type Environment = BTreeMap<String, String>;

fn invalid(reason: &str) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}

/// Parse without including user input in diagnostics.
fn parse<'a, T: Deserialize<'a>>(input: &'a [u8], max: usize) -> Result<T> {
    if input.len() > max {
        return Err(invalid("remote document exceeds size limit"));
    }
    serde_json::from_slice(input).map_err(|e| {
        invalid(&format!(
            "invalid remote document at line {} column {}",
            e.line(),
            e.column()
        ))
    })
}

// Missing fields are optional, but explicit null is only legal for terminal and memory.
fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}
/// Reject escaping or ambiguous paths before filesystem-specific checks.
pub fn relative(path: &str) -> Result<()> {
    if path.is_empty()
        || path.contains('\0')
        || !Path::new(path)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return Err(invalid("expected a home-relative path without traversal"));
    }
    Ok(())
}
fn settings(version: u8, cwd: Option<&str>, env: &Environment) -> Result<()> {
    if version != 1 {
        return Err(invalid("expected remote document version 1"));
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
            return Err(invalid("invalid remote environment variable"));
        }
    }
    Ok(())
}
/// Validate literal arguments, preserving empty non-program arguments.
pub fn validate_argv(args: &[String]) -> Result<()> {
    if args.first().is_none_or(String::is_empty)
        || args.len() > 256
        || args.iter().any(|s| s.contains('\0'))
    {
        return Err(invalid(
            "expected a nonempty program and at most 256 NUL-free arguments including the program",
        ));
    }
    Ok(())
}
/// Terminal session creation response syntax.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AdapterResult {
    /// Single line reference.
    Line,
    /// Rex creation result.
    RexJson,
}
/// Operator-selected terminal launcher.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalAdapter {
    /// Display name.
    pub name: String,
    /// Executable and fixed arguments.
    pub launch: Argv,
    /// Creation result contract.
    pub result: AdapterResult,
}
impl TerminalAdapter {
    fn validate(&self) -> Result<()> {
        if self.name.is_empty() || self.name.contains('\0') {
            return Err(invalid("invalid adapter name"));
        }
        validate_argv(&self.launch)
    }
    /// Validate a standalone local adapter.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let adapter: Self = parse(bytes, FILE_MAX)?;
        adapter.validate()?;
        Ok(adapter)
    }
}
/// Persistent settings, replaced as a unit.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteMachine {
    /// Format version.
    pub version: u8,
    /// Default directory beneath home.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub cwd: Option<String>,
    /// Non-secret environment defaults.
    #[serde(default, deserialize_with = "crate::sources::unique_map")]
    pub env: Environment,
    /// Managed UTF-8 files.
    #[serde(default, deserialize_with = "crate::sources::unique_map")]
    pub files: BTreeMap<String, String>,
    /// Optional launcher on the box.
    pub terminal: Option<TerminalAdapter>,
    /// Memory for each session that has no limit of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemorySize>,
}
impl RemoteMachine {
    /// Validate a full replacement before any effects.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let machine: Self = parse(bytes, FILE_MAX)?;
        settings(machine.version, machine.cwd.as_deref(), &machine.env)?;
        if let Some(t) = &machine.terminal {
            t.validate()?;
        }
        for (path, contents) in &machine.files {
            let suffix = path
                .strip_prefix(".config/")
                .ok_or_else(|| invalid("files must be below .config/"))?;
            relative(suffix)?;
            if Path::new(path)
                .ancestors()
                .skip(1)
                .filter_map(Path::to_str)
                .any(|parent| machine.files.contains_key(parent))
            {
                return Err(invalid("a machine file cannot also be a directory"));
            }
            if suffix.split('/').any(|s| s.is_empty() || s == ".")
                || Path::new(suffix).starts_with("kleya")
                || contents.contains('\0')
            {
                return Err(invalid("invalid or reserved machine file"));
            }
        }
        Ok(machine)
    }
}
/// An immutable job snapshot. Script paths are resolved by the controller only.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteJob {
    /// Format version.
    pub version: u8,
    /// Override of the machine directory.
    #[serde(default, deserialize_with = "present")]
    pub cwd: Option<String>,
    /// Overrides for the lifetime of this job.
    #[serde(default, deserialize_with = "crate::sources::unique_map")]
    pub env: Environment,
    /// Relative to the local document.
    #[serde(default, deserialize_with = "present")]
    pub script: Option<String>,
    /// Ordered direct invocations.
    #[serde(default, deserialize_with = "present")]
    pub commands: Option<Vec<Argv>>,
}
impl RemoteJob {
    /// Validate commands and script reference before dispatch.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let job: Self = parse(bytes, FRAME_MAX)?;
        settings(job.version, job.cwd.as_deref(), &job.env)?;
        if let Some(path) = &job.script {
            relative(path)?;
        }
        if let Some(commands) = &job.commands {
            if !(1..=64).contains(&commands.len()) {
                return Err(invalid("expected 1 to 64 commands"));
            }
            for command in commands {
                validate_argv(command)?;
            }
        } else if job.script.is_none() {
            return Err(invalid("expected a script or commands"));
        }
        Ok(job)
    }
}

/// Selected trust ceremony. Never change methods on network failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Enrollment {
    /// Challenge-response using a workload-bound envelope.
    Secret,
    /// Operator supplies an independent fingerprint.
    Fingerprint,
}

/// What a Node runs on, as a provider reports it and a host binding records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NodeKind {
    /// AWS EC2 instance.
    AwsEc2,
    /// Task on AWS Fargate.
    AwsFargate,
    /// AWS Lambda `MicroVM`.
    AwsMicrovm,
    /// Bare-metal Linux server.
    BareMetal,
    /// macOS workstation or Mac Studio Node.
    Macos,
    /// Containerized Linux Node.
    Container,
}

/// Public context authenticated by an enrollment adapter.
pub struct Delivery<'a> {
    /// Provider resource ID, verified independently at each end.
    pub instance: &'a str,
    /// Public launch correlation token.
    pub nonce: &'a str,
    /// Controller endpoint.
    pub controller: &'a str,
    /// Box endpoint.
    pub service: &'a str,
}

/// A provider may expose only one direction on a given host.
#[async_trait::async_trait]
pub trait EnrollmentProvider: Send + Sync {
    /// Encrypt for a single workload.
    async fn seal(&self, context: &Delivery<'_>, secret: &[u8; 32]) -> Result<Vec<u8>>;
    /// Recover the secret using the box's workload identity.
    async fn open(
        &self,
        context: &Delivery<'_>,
        envelope: &[u8],
    ) -> Result<zeroize::Zeroizing<[u8; 32]>>;
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn strict_documents() {
        for text in [
            r#"{"version":1,"env":{"A":"a","A":"b"}}"#,
            r#"{"version":1,"version":1}"#,
            r#"{"version":1,"cwd":null}"#,
            r#"{"version":1,"env":{"9X":"x"}}"#,
            r#"{"version":1,"files":{".config/kleya/key":""}}"#,
            r#"{"version":1,"files":{".config/../a":""}}"#,
            r#"{"version":1,"terminal":{"name":"a","launch":[""],"result":"line"}}"#,
        ] {
            assert!(RemoteMachine::parse(text.as_bytes()).is_err());
        }
        assert!(RemoteMachine::parse(
            br#"{"version":1,"files":{".config/a":"x"},"terminal":null}"#
        )
        .is_ok());
    }
    #[test]
    fn strict_jobs() {
        for text in [
            r#"{"version":1,"script":"/x"}"#,
            r#"{"version":1,"commands":[]}"#,
            r#"{"version":1,"script":"a","commands":null}"#,
            r#"{"version":1,"commands":[["a","\u0000"]]}"#,
            r#"{"version":1,"script":"../x"}"#,
        ] {
            assert!(RemoteJob::parse(text.as_bytes()).is_err());
        }
        let mut data = br#"{"version":1,"commands":[["a",""]]}"#.to_vec();
        data.resize(FRAME_MAX, b' ');
        assert!(RemoteJob::parse(&data).is_ok_and(|j| j.cwd.is_none()));
        data.push(b' ');
        assert!(RemoteJob::parse(&data).is_err());
    }
}
