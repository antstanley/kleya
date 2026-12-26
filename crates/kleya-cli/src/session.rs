//! Explicit, independently authorized operator session grants.
//!
//! Never consults cloud provisioning credential chains. Issued `SessionPacket` payloads are
//! returned in `Zeroizing` memory for delivery to `kleya-spaced` (never via legacy SSH `SendEnv`).

mod consent;
mod plan;
mod providers;
mod stores;
mod tool;

pub use consent::{AtTerminal, Consent};
pub use plan::{Authorized, Plan, Receiver, Sources, Terms};

use kleya_core::{
    secrets::{SecretVariable, AGENT_VARIABLES},
    Error, Result,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fmt,
    path::Path,
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroize;

/// Maximum serialized `SessionPacket` size (`48 KiB`, matching `space-core::SESSION_PACKET_BYTES_MAX`).
pub const SESSION_PACKET_MAX: usize = 48 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Identity {
    identity: String,
    verified: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    identity: String,
    verified: bool,
    expires: u64,
    #[serde(deserialize_with = "kleya_core::sources::unique_map")]
    values: BTreeMap<String, String>,
}

impl Drop for Grant {
    fn drop(&mut self) {
        self.identity.zeroize();
        self.expires.zeroize();
        for value in self.values.values_mut() {
            value.zeroize();
        }
        self.values.clear();
    }
}

/// Authorized memory-only session credential packet ready for sealing into `SealedCredentials`.
#[derive(Clone, Serialize, Deserialize)]
pub struct SessionPacket {
    pub generation: u64,
    pub expires: u64,
    pub values: BTreeMap<String, String>,
}

impl fmt::Debug for SessionPacket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The variables, and none of their values.
        f.debug_struct("SessionPacket")
            .field("generation", &self.generation)
            .field("expires", &self.expires)
            .field("variables", &self.values.keys())
            .finish_non_exhaustive()
    }
}

impl Drop for SessionPacket {
    fn drop(&mut self) {
        self.generation.zeroize();
        self.expires.zeroize();
        for value in self.values.values_mut() {
            value.zeroize();
        }
        self.values.clear();
    }
}

fn invalid(reason: &str) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}

fn io(reason: &str) -> Error {
    Error::Io(std::io::Error::other(reason.to_owned()))
}

/// Variables that a grant of `preset` can have. `None` if its name is not a preset, and its one
/// variable can be any that a secret may have.
fn variables_of(preset: &str) -> Option<&'static [&'static str]> {
    Some(match preset {
        "aws" => &[
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
        ],
        "github" => &["GH_TOKEN"],
        "agent" => AGENT_VARIABLES,
        "gcp" => &["CLOUDSDK_AUTH_ACCESS_TOKEN"],
        "azure" => &["AZURE_CLIENT_ID", "AZURE_TENANT_ID", "AZURE_CLIENT_SECRET"],
        "cloudflare" => &["CLOUDFLARE_API_TOKEN"],
        "git" => &[
            "GIT_AUTHOR_NAME",
            "GIT_AUTHOR_EMAIL",
            "GIT_COMMITTER_NAME",
            "GIT_COMMITTER_EMAIL",
        ],
        _ => return None,
    })
}

fn allowed(preset: &str, grant: &Grant) -> bool {
    let keys = variables_of(preset);
    let count = grant.values.len();
    let valid_count = match (preset, keys) {
        ("git", _) => count > 0,
        ("agent", _) | (_, None) => count == 1,
        (_, Some(keys)) => count == keys.len(),
    };
    let is_known = |variable: &String| {
        keys.map_or_else(
            || SecretVariable::new(variable.as_str()).is_ok(),
            |keys| keys.contains(&variable.as_str()),
        )
    };
    valid_count
        && grant
            .values
            .iter()
            .all(|(k, v)| is_known(k) && !v.trim().is_empty() && !v.contains('\0'))
}

fn verify_identity(preset: &str, name: &str) -> bool {
    if name.is_empty()
        || name.len() > 256
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.@:/+=".contains(&b))
    {
        return false;
    }
    match preset {
        "aws" => name.split_once('/').is_some_and(|(account, role)| {
            account.len() == 12 && account.bytes().all(|b| b.is_ascii_digit()) && !role.is_empty()
        }),
        "git" => name.starts_with("SHA256:"),
        _ => true,
    }
}

/// Unix time in seconds.
pub(crate) fn now_unix() -> Result<u64> {
    now().map(|time| time.as_secs())
}

fn now() -> Result<std::time::Duration> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| io("session clock unavailable"))
}

// Keep all subprocess output private. Never propagate provider errors or JSON.
fn source<T: serde::de::DeserializeOwned>(
    provider: &Path,
    action: &str,
    preset: &str,
) -> Result<T> {
    let mut cmd = Command::new(provider);
    cmd.args([action, preset]);
    let reply = tool::capture(cmd, &[])?;
    // The provider does not follow the protocol. A refusal would be `ConfigInvalid`.
    serde_json::from_slice(&reply).map_err(|_| io("invalid provider response"))
}

fn parse<T: serde::de::DeserializeOwned>(data: &[u8]) -> Result<T> {
    serde_json::from_slice(data).map_err(|_| invalid("invalid provider response"))
}

/// Name and email address in the global Git settings of the user. `None` unless both can be read.
pub(crate) fn git_author() -> Option<(String, String)> {
    let name = providers::global_git_setting("user.name").ok()?;
    let email = providers::global_git_setting("user.email").ok()?;
    Some((name, email))
}

fn fingerprint() -> Result<String> {
    let keys = tool::text(tool::local("ssh-add", &["-l", "-E", "sha256"]))?;
    keys.split_whitespace()
        .nth(1)
        .filter(|s| keys.lines().count() == 1 && kleya_core::sources::valid_identity("git", s))
        .map(str::to_owned)
        .ok_or_else(|| invalid("load exactly one SSH key"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::unused_async_trait_impl)] // Fakes answer at once.
mod tests;
