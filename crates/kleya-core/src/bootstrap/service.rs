//! Per-instance service bootstrap. No credential or job payload is accepted.
use super::render::{render, BootstrapVars};
use crate::{remote::Enrollment, Error, Result};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceConfig {
    pub controller: String,
    pub nonce: String,
    pub enrollment: Enrollment,
    pub delivery_key: Option<String>,
}

pub struct Release<'a> {
    pub url: &'a str,
    pub sha256: &'a str,
}

fn invalid() -> Error {
    Error::ConfigInvalid {
        reason: "expected a pinned HTTPS or S3 service artifact and public launch parameters"
            .into(),
    }
}

fn pin(input: &str, arch: &str, release: Option<&Release<'_>>) -> Result<String> {
    let (url, sha) = if let Some(r) = release {
        if !(r.url.starts_with("https://") || r.url.starts_with("s3://"))
            || r.url.len() > 2048
            || r.url
                .bytes()
                .any(|b| !b.is_ascii_graphic() || matches!(b, b'\'' | b'@' | b'?' | b'#'))
            || r.sha256.len() != 64
            || !r.sha256.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(invalid());
        }
        (r.url, r.sha256)
    } else {
        ("", "")
    };
    Ok(input
        .replace(&format!("KLEYA_{arch}_URL"), url)
        .replace(&format!("KLEYA_{arch}_SHA"), sha))
}

pub fn render_service(
    mut vars: BootstrapVars<'_>,
    config: &ServiceConfig,
    arm: Option<&Release<'_>>,
    x86: Option<&Release<'_>>,
) -> Result<String> {
    if arm.is_none() && x86.is_none()
        || [&config.nonce, &config.controller]
            .iter()
            .any(|v| v.len() != 64 || !v.bytes().all(|b| b.is_ascii_hexdigit()))
        || (config.enrollment == Enrollment::Secret) != config.delivery_key.is_some()
    {
        return Err(invalid());
    }
    vars.enable_credential_forwarding = false;
    let setup = render(&vars)?;
    let install = pin(
        &pin(kleya_bootstrap_assets::SERVICE_INSTALL, "ARM", arm)?,
        "X86",
        x86,
    )?;
    let json = serde_json::to_string(config).map_err(|_| invalid())?;
    let install = install.replace("KLEYA_PUBLIC_CONFIG", &json);
    Ok(format!(
        "{}\n{setup}\n{install}",
        kleya_bootstrap_assets::SERVICE_GUARD
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn verified_setup() -> Result<()> {
        for enabled in [true, false] {
            let mut vars = BootstrapVars::default_with(kleya_bootstrap_assets::GHOSTTY_TERMINFO);
            vars.install_ghostty_terminfo = enabled;
            vars.enable_credential_forwarding = true;
            let config = ServiceConfig {
                controller: "a".repeat(64),
                nonce: "b".repeat(64),
                enrollment: Enrollment::Fingerprint,
                delivery_key: None,
            };
            let arm = Release {
                url: "https://example.org/v1/arm",
                sha256: &"a".repeat(64),
            };
            let script = render_service(vars, &config, Some(&arm), None)?;
            assert!(!script.contains("AcceptEnv"));
            assert_eq!(script.contains("tic -x"), enabled);
            assert!(script.contains("systemctl start --no-block"));
            assert!(script.contains("sha256sum -c"));
            // The service runs from a directory it can write, and a pushed
            // one that fails is replaced before the next start.
            assert!(script.contains("ExecStart=/opt/kleya/bin/kleya service"));
            assert!(script.contains("-o ec2-user -g ec2-user \"$work/kleya\" /opt/kleya/bin/kleya"));
            assert!(script.contains("ExecStartPre=/usr/local/libexec/kleya-restore"));
            // After the service itself, so that it sees how that one ended.
            assert!(script.contains(
                "ExecStart=/opt/kleya/bin/kleya service\nExecStopPost=/usr/local/libexec/kleya-unconfirmed\n"
            ));
            assert!(!script.contains("KLEYA_ARM_URL"));
            super::super::encode::encode_user_data(&script)?;
        }
        Ok(())
    }
}
