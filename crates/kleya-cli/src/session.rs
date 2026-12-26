//! Explicit, independently authorized operator session grants.
//!
//! Never consults cloud provisioning credential chains. Issued `SessionPacket` payloads are
//! returned in `Zeroizing` memory for delivery to `kleya-spaced` (never via legacy SSH `SendEnv`).

mod providers;
mod stores;
mod tool;

use kleya_core::{sources::SessionSources, Error, Result};
use providers::Choice;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::IsTerminal as _,
    path::{Path, PathBuf},
    process::Command,
    time::{SystemTime, UNIX_EPOCH},
};
use zeroize::{Zeroize, Zeroizing};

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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionPacket {
    pub generation: u64,
    pub expires: u64,
    pub values: BTreeMap<String, String>,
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

/// Variables of the `agent` preset, each of which is a login. A program gets one of them.
pub(crate) const AGENT_VARIABLES: &[&str] = &[
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "CLAUDE_CODE_OAUTH_TOKEN",
];

fn allowed(preset: &str, grant: &Grant) -> bool {
    let keys: &[&str] = match preset {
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
        _ => return false,
    };
    let count = grant.values.len();
    let valid_count = match preset {
        "git" => count > 0,
        "agent" => count == 1,
        _ => count == keys.len(),
    };
    valid_count
        && grant
            .values
            .iter()
            .all(|(k, v)| keys.contains(&k.as_str()) && !v.trim().is_empty() && !v.contains('\0'))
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

fn verify_agent(identity: &str) -> Result<()> {
    if fingerprint()? != identity {
        return Err(invalid("SSH agent identity changed"));
    }
    Ok(())
}

/// Interactive two-phase (`describe`, consent prompt on stderr, `issue`) authorization
/// for a requested list of session presets (`aws`, `github`, `agent`, `gcp`, `azure`, `cloudflare`, `git`).
///
/// Resolves providers in order:
/// 1. Explicit `KLEYA_SESSION_PROVIDER` override (absolute path)
/// 2. Trusted `kleya-auth-<preset>` plugin in `bin_dir` (if installed)
/// 3. Configured `SessionSources` binding (`[credentials]` or `SpaceConfig.credential_sources`)
/// 4. Built-in default (`git` -> `ssh-agent`, `github` -> `gh`)
pub fn authorize_presets(
    presets: &[&str],
    sources: &SessionSources,
    bin_dir: Option<&Path>,
    target: &str,
    ask: &mut impl FnMut(&str) -> Result<bool>,
) -> Result<(SessionPacket, Zeroizing<Vec<u8>>)> {
    if presets.is_empty() {
        return Err(invalid("at least one credential preset is required"));
    }
    let env_provider = std::env::var_os("KLEYA_SESSION_PROVIDER").map(PathBuf::from);
    authorize_with_provider(
        presets,
        sources,
        bin_dir,
        env_provider.as_deref(),
        target,
        ask,
    )
}

pub(crate) fn authorize_with_provider(
    presets: &[&str],
    sources: &SessionSources,
    bin_dir: Option<&Path>,
    external_override: Option<&Path>,
    target: &str,
    ask: &mut impl FnMut(&str) -> Result<bool>,
) -> Result<(SessionPacket, Zeroizing<Vec<u8>>)> {
    let mut resolved = Vec::new();
    for &preset in presets {
        let auth_plugin = match (external_override, bin_dir) {
            (Some(ext), _) => Some(ext.to_path_buf()),
            (None, Some(dir)) => crate::plugin::discover_auth_plugin(dir, preset)?,
            (None, None) => None,
        };
        let choice = Choice::resolve(preset, auth_plugin, sources.get(preset))?;
        let (public, git) = choice.describe().map_err(|e| choice.diagnostic(e))?;
        if !public.verified || !verify_identity(preset, &public.identity) {
            return Err(choice.diagnostic(invalid("unverified session identity")));
        }
        let label = if preset == "aws" {
            "AWS account/role"
        } else {
            preset
        };
        if !ask(&format!(
            "Authorize {label} {} via {} for {target}",
            public.identity,
            choice.name()
        ))? {
            return Err(Error::UserAborted);
        }
        let consent_time = now()?.as_secs();
        let approved = git.approve(ask)?;
        resolved.push((choice, public.identity, approved, consent_time));
    }

    let now_secs = now()?.as_secs();
    let mut packet = SessionPacket {
        generation: now_secs,
        expires: u64::MAX,
        values: BTreeMap::new(),
    };
    for (choice, identity, approved, consent_time) in resolved {
        let preset = choice.preset;
        if preset == "git" {
            verify_agent(&identity).map_err(|e| choice.diagnostic(e))?;
        }
        let grant = choice
            .issue(&identity, approved)
            .map_err(|e| choice.diagnostic(e))?;
        if !grant.verified
            || grant.identity != identity
            || !allowed(preset, &grant)
            || grant.expires <= now()?.as_secs()
        {
            return Err(choice.diagnostic(invalid(
                "session authorization invalid, expired or identity changed",
            )));
        }
        if preset == "git" && !choice.is_external() {
            packet.expires = packet.expires.min(consent_time + 900);
        }
        packet.expires = packet.expires.min(grant.expires);
        for (k, v) in &grant.values {
            packet.values.insert(k.clone(), v.clone());
        }
    }
    if packet.expires <= now()?.as_secs() {
        return Err(invalid("session expired during authorization"));
    }
    let bytes = Zeroizing::new(
        serde_json::to_vec(&packet).map_err(|_| io("cannot encode session packet"))?,
    );
    if bytes.len() > SESSION_PACKET_MAX {
        return Err(invalid("session packet exceeds 48 KiB limit"));
    }
    Ok((packet, bytes))
}

/// Interactive terminal consent callback writing prompts to stderr only.
pub fn consent(prompt: &str) -> Result<bool> {
    let asks = std::io::stdin().is_terminal() && crate::output::stderr_is_terminal();
    Ok(asks && crate::dispatch::confirm(prompt)?)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::{fs, os::unix::fs::PermissionsExt as _};

    fn write_script(path: &Path, body: &str) {
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    const MOCK_AUTH: &str = r#"
if [ "$1" = describe ]; then
  echo '{"identity":"alice","verified":true}'
else
  echo '{"identity":"alice","verified":true,"expires":4102444800,"values":{"GH_TOKEN":"synthetic-secret"}}'
fi"#;

    #[test]
    fn authorize_with_trusted_kleya_auth_plugin_in_bin_dir() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let bin_dir = tmp.path().join("bin");
        fs::create_dir(&bin_dir).unwrap();
        fs::set_permissions(&bin_dir, fs::Permissions::from_mode(0o700)).unwrap();
        write_script(&bin_dir.join("kleya-auth-github"), MOCK_AUTH);

        let (packet, bytes) = authorize_with_provider(
            &["github"],
            &SessionSources::new(),
            Some(&bin_dir),
            None,
            "space:demo",
            &mut |prompt| {
                assert!(prompt.contains("alice"));
                assert!(!prompt.contains("synthetic-secret"));
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(
            packet.values.get("GH_TOKEN").map(String::as_str),
            Some("synthetic-secret")
        );
        assert!(bytes.len() <= SESSION_PACKET_MAX);
    }

    #[test]
    fn reject_declined_consent_and_expired_or_tampered_grants() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let provider = tmp.path().join("kleya-auth-github");
        write_script(&provider, MOCK_AUTH);
        let aborted = authorize_with_provider(
            &["github"],
            &SessionSources::new(),
            None,
            Some(&provider),
            "space:demo",
            &mut |_| Ok(false),
        );
        assert!(matches!(aborted, Err(Error::UserAborted)));

        for bad in [
            MOCK_AUTH.replace(
                "alice\",\"verified\":true,\"expires",
                "bob\",\"verified\":true,\"expires",
            ),
            MOCK_AUTH.replace("4102444800", "1"),
            MOCK_AUTH.replace("GH_TOKEN", "UNEXPECTED"),
            MOCK_AUTH.replace("true", "false"),
        ] {
            write_script(&provider, &bad);
            let err = authorize_with_provider(
                &["github"],
                &SessionSources::new(),
                None,
                Some(&provider),
                "space:demo",
                &mut |_| Ok(true),
            )
            .unwrap_err();
            assert!(!err.to_string().contains("synthetic-secret"));
        }
    }

    /// The error of an authorization in which `provider` runs `body`.
    fn refusal_of(provider: &Path, body: &str) -> Error {
        write_script(provider, body);
        authorize_with_provider(
            &["github"],
            &SessionSources::new(),
            None,
            Some(provider),
            "space:demo",
            &mut |_| Ok(true),
        )
        .unwrap_err()
    }

    #[test]
    fn a_reply_outside_the_protocol_is_an_io_error_that_does_not_quote_it() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let provider = tmp.path().join("kleya-auth-github");
        for broken in [
            "echo not-json-synthetic-secret",
            "printf '\\377'",
            r#"echo '{"identity":"alice","verified":true,"expires":1,"note":"synthetic-secret"}'"#,
            "head -c 131073 /dev/zero | tr '\\0' x",
        ] {
            let describe =
                format!("if [ \"$1\" = describe ]; then {broken}; exit; fi\n{MOCK_AUTH}");
            let issue = format!("if [ \"$1\" = issue ]; then {broken}; exit; fi\n{MOCK_AUTH}");
            for body in [describe, issue] {
                let refusal = refusal_of(&provider, &body);
                assert!(matches!(refusal, Error::Io(_)), "{body}: {refusal}");
                let text = refusal.to_string();
                assert!(
                    !text.contains("synthetic") && !text.contains("note"),
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn a_well_formed_grant_that_is_refused_is_a_config_error() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let provider = tmp.path().join("kleya-auth-github");
        let identity = r#"alice","verified":true,"expires"#;
        for body in [
            MOCK_AUTH.replace(identity, r#"bob","verified":true,"expires"#),
            MOCK_AUTH.replace(identity, r#"alice","verified":false,"expires"#),
            MOCK_AUTH.replace(r#""verified":true}"#, r#""verified":false}"#),
            MOCK_AUTH.replace("4102444800", "1"),
            MOCK_AUTH.replace("GH_TOKEN", "UNEXPECTED"),
        ] {
            assert_ne!(body, MOCK_AUTH);
            let refusal = refusal_of(&provider, &body);
            assert!(
                matches!(refusal, Error::ConfigInvalid { .. }),
                "{body}: {refusal}"
            );
        }
    }

    #[test]
    fn a_question_that_cannot_be_printed_ends_the_authorization() {
        let tmp = tempfile::tempdir_in("/tmp").unwrap();
        let provider = tmp.path().join("kleya-auth-github");
        write_script(&provider, MOCK_AUTH);
        let outcome = authorize_with_provider(
            &["github"],
            &SessionSources::new(),
            None,
            Some(&provider),
            "space:demo",
            &mut |_| Err(io("closed")),
        );
        assert!(matches!(outcome, Err(Error::Io(_))));
    }
}
