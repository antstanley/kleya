//! Explicit, independently authorized session grants. No provisioning credentials.
mod providers;
mod stores;
mod tool;
use base64::{engine::general_purpose::STANDARD, Engine as _};
use kleya_core::{commands::connect::ConnectPlan, credentials::Delivery, Error, Result};
use providers::Choice;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{IsTerminal as _, Write as _},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

const CAPABILITY: &str = "if test -x /usr/local/bin/kleya-session; then \
    /usr/local/bin/kleya-session capability; else echo unsupported; fi";
// Revocation must work even if sshd no longer accepts the delivery environment.
// A missing helper is benign only on boxes without managed state.
const REVOKE: &str = r#"if test -x /usr/local/bin/kleya-session; then
    /usr/local/bin/kleya-session clean
elif test -e "$HOME/.kleya-session" || test -L "$HOME/.kleya-session"; then
    exit 74
fi"#;
const CLEAN: &str = "/usr/local/bin/kleya-session clean";
const INSTALL: &str = "/usr/local/bin/kleya-session install";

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

#[derive(Serialize)]
struct Packet {
    generation: String,
    expires: u64,
    git: bool,
    #[serde(skip)]
    fingerprint: Option<String>,
    values: BTreeMap<String, String>,
}

fn invalid(reason: &str) -> Error {
    Error::ConfigInvalid {
        reason: reason.into(),
    }
}
fn io(reason: &str) -> Error {
    Error::Io(std::io::Error::other(reason.to_owned()))
}

fn allowed(preset: &str, grant: &Grant) -> bool {
    let keys: &[&str] = match preset {
        "aws" => &[
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
        ],
        "github" => &["GH_TOKEN"],
        "agent" => &[
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "CLAUDE_CODE_OAUTH_TOKEN",
        ],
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
    parse(&tool::capture(cmd, &[])?)
}

fn parse<T: serde::de::DeserializeOwned>(data: &[u8]) -> Result<T> {
    serde_json::from_slice(data).map_err(|_| invalid("invalid provider response"))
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

pub(crate) fn preflight(ssh: &kleya_core::config::SshCfg) -> Result<()> {
    let provider = std::env::var_os("KLEYA_SESSION_PROVIDER").map(PathBuf::from);
    for preset in ssh.credentials.names() {
        Choice::resolve(
            preset,
            provider.as_deref(),
            ssh.credential_sources.get(preset),
        )?;
    }
    Ok(())
}

pub(crate) struct Prepared {
    pub(crate) data: String,
    fingerprint: Option<String>,
    expires: u64,
}

impl Prepared {
    // Sync can take long enough for a grant to expire or the agent to change.
    pub(crate) fn check(&self) -> Result<()> {
        if let Some(identity) = &self.fingerprint {
            verify_agent(identity)?;
        }
        if self.expires <= now()?.as_secs() {
            return Err(invalid("session authorization expired"));
        }
        Ok(())
    }
}

fn authorize(
    plan: &ConnectPlan,
    provider: Option<&Path>,
    ask: &mut impl FnMut(&str) -> bool,
    cleanup: impl FnOnce() -> Result<()>,
) -> Result<Packet> {
    let mut identities = vec![];
    for preset in plan.credentials.names() {
        let choice = Choice::resolve(preset, provider, plan.credential_sources.get(preset))?;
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
            "Authorize {label} {} via {} for {}",
            public.identity,
            choice.name(),
            plan.target
        )) {
            return Err(Error::UserAborted);
        }
        let consent_time = now()?.as_secs();
        let approved = git.approve(ask)?;
        identities.push((choice, public.identity, approved, consent_time));
    }
    // Consent is complete. Remove disabled grants even if issuance later fails.
    cleanup()?;
    let mut packet = Packet {
        generation: format!("{}-{}", std::process::id(), now()?.as_nanos()),
        expires: u64::MAX,
        git: plan.credentials.git,
        fingerprint: None,
        values: BTreeMap::new(),
    };
    for (choice, identity, approved, consent_time) in identities {
        let preset = choice.preset;
        if preset == "git" {
            verify_agent(&identity).map_err(|e| choice.diagnostic(e))?;
            packet.fingerprint = Some(identity.clone());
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
        if preset == "git" && provider.is_none() {
            packet.expires = packet.expires.min(consent_time + 900);
        }
        packet.expires = packet.expires.min(grant.expires);
        packet.values.extend(grant.values);
    }
    if packet.expires <= now()?.as_secs() {
        return Err(invalid("session expired during authorization"));
    }
    Ok(packet)
}

pub(crate) struct Session<'a> {
    plan: &'a ConnectPlan,
    ssh: &'a Path,
    provider: Option<PathBuf>,
}

impl<'a> Session<'a> {
    pub(crate) fn new(plan: &'a ConnectPlan) -> Self {
        Self {
            plan,
            ssh: Path::new("ssh"),
            provider: std::env::var_os("KLEYA_SESSION_PROVIDER").map(PathBuf::from),
        }
    }

    fn remote(&self, action: &str, input: Option<&[u8]>) -> Result<Vec<u8>> {
        let err = || io("session setup failed, cleanup may be incomplete");
        let mut child = Command::new(self.ssh)
            .args([
                "-F",
                "/dev/null",
                "-T",
                "-o",
                "BatchMode=yes",
                "-o",
                "IdentitiesOnly=yes",
                "-o",
                "StrictHostKeyChecking=accept-new",
                "-o",
                "ConnectTimeout=10",
                "-o",
                "ForwardAgent=no",
                "-o",
                "SendEnv=KLEYA_SESSION",
                "-i",
            ])
            .arg(&self.plan.key_path)
            .arg("--")
            .arg(&self.plan.target)
            .arg(action)
            .env("KLEYA_SESSION", "probe")
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| err())?;
        let sent = if let Some(bytes) = input {
            child.stdin.take().ok_or_else(err)?.write_all(bytes).is_ok()
        } else {
            true
        };
        let out = child.wait_with_output().map_err(|_| err())?;
        if action == CAPABILITY && out.status.code() == Some(2) {
            return Ok(b"unsupported\n".to_vec());
        }
        if !sent || !out.status.success() {
            return Err(err());
        }
        Ok(out.stdout)
    }

    pub(crate) fn cleanup(&self) -> Result<()> {
        self.remote(CLEAN, None).map(|_| ())
    }

    pub(crate) fn prepare(&self, ask: &mut impl FnMut(&str) -> bool) -> Result<Option<Prepared>> {
        let plan = self.plan;
        let active = !plan.credentials.names().is_empty();
        let file = plan.credentials.delivery == Delivery::EnvFile;
        if active
            && (!ask(&format!(
                "Grant session access to {} ({})",
                plan.target, plan.instance_id
            )) || (file
                && !ask(&format!(
                    "Persist grants on {} ({}) until replaced or removed",
                    plan.target, plan.instance_id
                ))))
        {
            return Err(Error::UserAborted);
        }
        if !active {
            self.remote(REVOKE, None)?;
            return Ok(None);
        }
        if self.remote(CAPABILITY, None)? != b"kleya-session-v1 env-only env-file\n" {
            return Err(invalid(
                "missing kleya-session-v1 capability for session delivery",
            ));
        }
        let packet = authorize(plan, self.provider.as_deref(), ask, || self.cleanup())?;
        let bytes = serde_json::to_vec(&packet).map_err(|_| io("cannot encode session"))?;
        if bytes.len() > 48 * 1024 {
            return Err(invalid("session too large"));
        }
        let data = if file {
            if let Err(e) = self.remote(INSTALL, Some(&bytes)) {
                self.cleanup()?;
                return Err(e);
            }
            let generation =
                serde_json::to_vec(&packet.generation).map_err(|_| io("cannot encode session"))?;
            STANDARD.encode(generation)
        } else {
            STANDARD.encode(bytes)
        };
        Ok(Some(Prepared {
            data,
            fingerprint: packet.fingerprint,
            expires: packet.expires,
        }))
    }
}

pub(crate) fn consent(prompt: &str) -> bool {
    std::io::stdin().is_terminal()
        && std::io::stderr().is_terminal()
        && crate::dispatch::confirm(prompt).unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kleya_core::{
        commands::connect::SshCommand, credentials::SshCredentialsCfg, model::instance::InstanceId,
    };
    use std::{fs, os::unix::fs::PermissionsExt as _};

    pub(super) fn script(path: &Path, body: &str) {
        fs::write(
            path,
            format!("#!/bin/sh\ncd \"${{0%/*}}\" || exit 1\n{body}\n"),
        )
        .unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    pub(super) fn plan() -> ConnectPlan {
        ConnectPlan {
            command: SshCommand {
                program: "ssh".into(),
                args: vec![],
            },
            paths: vec![],
            credential_sources: std::collections::BTreeMap::new(),
            credentials: SshCredentialsCfg {
                github: true,
                ..Default::default()
            },
            target: "alice@box".into(),
            instance_id: InstanceId::new("i-deadbeef").unwrap(),
            endpoint: "box".into(),
            key_path: "test-key".into(),
        }
    }

    const SSH: &str = r#"
export HOME="$PWD"
echo "$@" >> argv
case "$*" in
 *capability*) python3 -I helper.py capability ;;
 *clean*) python3 -I helper.py clean ;;
 *install) python3 -I helper.py install || exit 74; test ! -e fail ;;
 *) exit 1 ;;
esac"#;

    const PROVIDER: &str = r#"
echo "$@" >> calls
echo 'synthetic-secret' >&2
if [ "$1" = describe ]; then
  echo '{"identity":"alice","verified":true}'
else
  echo '{"identity":"alice","verified":true,"expires":4102444800,"values":{"GH_TOKEN":"synthetic-secret"}}'
fi"#;

    #[test]
    fn refusal_and_unsupported_have_no_secret_access() {
        let root = tempfile::tempdir().unwrap();
        let ssh = root.path().join("ssh");
        let provider = root.path().join("provider");
        script(&provider, PROVIDER);
        let mut p = plan();
        p.credentials.delivery = Delivery::EnvFile;
        let session = Session {
            plan: &p,
            ssh: &ssh,
            provider: Some(provider),
        };
        let mut answers = [true, false].into_iter();
        assert!(matches!(
            session.prepare(&mut |_| answers.next().unwrap()),
            Err(Error::UserAborted)
        ));
        script(&ssh, "echo unsupported");
        assert!(matches!(
            session.prepare(&mut |_| true),
            Err(Error::ConfigInvalid { .. })
        ));
        assert!(!root.path().join("calls").exists());
    }

    #[test]
    fn transient_persistent_replacement_and_opt_out() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(
            dir.join("helper.py"),
            include_str!("../../kleya-bootstrap-assets/assets/session.py"),
        )
        .unwrap();
        let ssh = dir.join("ssh");
        let provider = dir.join("provider");
        let file = dir.join(".kleya-session/environment.json");
        script(&ssh, SSH);
        script(&provider, PROVIDER);
        let prepare = |p: &ConnectPlan| {
            Session {
                plan: p,
                ssh: &ssh,
                provider: Some(provider.clone()),
            }
            .prepare(&mut |prompt| {
                assert!(!prompt.contains("synthetic-secret"));
                true
            })
        };
        let mut p = plan();
        let transient = prepare(&p).unwrap().unwrap();
        assert!(!file.exists());
        p.credentials.delivery = Delivery::EnvFile;
        let saved = prepare(&p).unwrap().unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(fs::read_to_string(&file)
            .unwrap()
            .contains("synthetic-secret"));
        let open = |data: &str, mode: &str| {
            Command::new("python3")
                .current_dir(dir)
                .env("HOME", dir)
                .env("KLEYA_SESSION", data)
                .env("SHELL", dir.join("shell"))
                .args(["-I", "helper.py", "open", mode])
                .output()
                .unwrap()
        };
        script(&dir.join("shell"), "test \"$GH_TOKEN\" = synthetic-secret");
        assert!(open(&transient.data, "env-only").status.success());
        assert!(open(&saved.data, "env-file").status.success());
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!open(&saved.data, "env-file").status.success());
        assert!(matches!(prepare(&p), Err(Error::Io(_))));
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        prepare(&p).unwrap();
        assert!(!open(&saved.data, "env-file").status.success());
        fs::write(dir.join("fail"), "").unwrap();
        assert!(matches!(prepare(&p), Err(Error::Io(_))));
        assert!(!file.exists());
        fs::remove_file(dir.join("fail")).unwrap();
        prepare(&p).unwrap();
        script(&provider, &PROVIDER.replace("GH_TOKEN", "OTHER"));
        assert!(matches!(prepare(&p), Err(Error::ConfigInvalid { .. })));
        assert!(!file.exists());
        script(&provider, PROVIDER);
        prepare(&p).unwrap();
        script(
            &ssh,
            &SSH.replace("python3 -I helper.py capability", "exit 2"),
        );
        p.credentials.github = false;
        assert!(prepare(&p).unwrap().is_none());
        assert!(!file.exists());
        assert!(!fs::read_to_string(dir.join("argv"))
            .unwrap()
            .contains("synthetic-secret"));
    }

    #[tokio::test]
    async fn failed_sync_cleans_persisted_grants_before_returning() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path();
        fs::write(
            dir.join("helper.py"),
            include_str!("../../kleya-bootstrap-assets/assets/session.py"),
        )
        .unwrap();
        let ssh = dir.join("ssh");
        let provider = dir.join("provider");
        script(&ssh, SSH);
        script(&provider, PROVIDER);
        let mut p = plan();
        p.credentials.delivery = Delivery::EnvFile;
        p.command.program = dir.join("never-exec").display().to_string();
        p.paths.push(
            kleya_core::forward::PathForward::parse(&format!("{}/absent:~/work", dir.display()))
                .unwrap(),
        );
        let session = Session {
            plan: &p,
            ssh: &ssh,
            provider: Some(provider),
        };
        let err = crate::attachment::attach_with(&p, &session, &mut |_| true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("source directory unavailable"));
        assert!(!dir.join(".kleya-session/environment.json").exists());
        let argv = fs::read_to_string(dir.join("argv")).unwrap();
        assert!(argv.contains("install"));
        assert!(argv.trim_end().ends_with("clean"));
        assert!(!argv.contains("synthetic-secret"));
    }

    #[test]
    fn reject_changed_expired_and_excess_grants() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = tmp.path().join("provider");
        let p = plan();
        for bad in [
            PROVIDER.replace(
                "alice\",\"verified\":true,\"expires",
                "bob\",\"verified\":true,\"expires",
            ),
            PROVIDER.replace("4102444800", "1"),
            PROVIDER.replace("GH_TOKEN", "OTHER"),
            PROVIDER.replace("true", "false"),
        ] {
            script(&provider, &bad);
            let Err(err) = authorize(&p, Some(&provider), &mut |_| true, || Ok(())) else {
                unreachable!()
            };
            assert!(!err.to_string().contains("synthetic-secret"));
        }
    }
}

#[cfg(test)]
mod fixtures;
