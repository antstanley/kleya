//! Scripts that make a Node of an Amazon Linux 2023 container without systemd, for Fargate and
//! Lambda `MicroVMs`.
//!
//! The first installs, as root and once. The second starts, and has no value of a single launch,
//! because a `MicroVM` is a copy of a snapshot in which both have already been written.

use crate::{
    bootstrap::release_pins,
    config::{ArchArtifacts, ArtifactPin, AwsProviderConfig},
    AwsPluginError, Result,
};
use kleya_core::{
    bootstrap::render::{render as render_devbox, BootstrapVars},
    limits::{MALLOC_ARENAS_VARIABLE, SPACE_MALLOC_ARENAS_MAX, SPACE_STOP_TIMEOUT_SECONDS},
};
use node_core::{ArtifactTarget, NodeDaemonConfig, NodeReadinessProbe, ReleaseArtifact};
use serde_json::json;
use std::fmt::Write as _;

/// Time that `kleyad` and `kleya-noded` have to stop, in seconds, as on EC2.
const DAEMON_STOP_SECONDS: u64 = 10;
const SUPERVISE_CONFIG: &str = "/etc/kleya/supervise.json";
const ROOT_BIN: &str = "/usr/local/libexec/kleya";

/// What runs the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContainerBackend {
    /// An ECS task on Fargate.
    Fargate,
    /// An AWS Lambda `MicroVM`.
    Microvm,
}

impl ContainerBackend {
    /// The name in `--backend`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Fargate => "fargate",
            Self::Microvm => "microvm",
        }
    }
}

/// What the installation script depends on. None of it differs between two launches.
#[derive(Debug, Clone, Copy)]
pub struct ContainerSetup<'a> {
    /// What runs the container.
    pub backend: ContainerBackend,
    /// Its processor architecture.
    pub target: ArtifactTarget,
    /// The binaries of the release, used unless the configuration names some.
    pub release: &'a [ReleaseArtifact],
    /// Install the development environment. An image that the operator has chosen has its own.
    pub has_dev_environment: bool,
    /// Install `kleya-spaced` and what it needs.
    pub has_spaces: bool,
}

/// The binaries for one architecture. A container has no credentials, so all come over HTTPS.
fn pins_of(setup: &ContainerSetup<'_>, cfg: &AwsProviderConfig) -> Result<ArchArtifacts> {
    let configured = match setup.target {
        ArtifactTarget::Aarch64 => &cfg.artifacts.arm64,
        ArtifactTarget::X86_64 => &cfg.artifacts.x86_64,
    };
    let pins = match configured {
        Some(pins) => Some(pins.clone()),
        None => release_pins(setup.release, setup.target)?,
    };
    pins.ok_or_else(|| {
        let target = setup.target.triple();
        AwsPluginError::ConfigInvalid(format!(
            "there are no release binaries for {target}, and [providers.aws.artifacts] has none"
        ))
    })
}

fn append_binaries(out: &mut String, pins: &ArchArtifacts, has_spaces: bool) -> Result<()> {
    let missing = |name: &str| AwsPluginError::ConfigInvalid(format!("no pinned {name} artifact"));
    let mut wanted: Vec<(&str, &ArtifactPin, &[&str])> = vec![
        (
            "kleyad",
            &pins.kleyad,
            &["kleya_for_user", "kleya_for_root"],
        ),
        ("kleya-noded", &pins.kleya_noded, &["kleya_for_user"]),
        ("kleya", &pins.kleya, &["kleya_for_user"]),
    ];
    let helper = pins.kleya_enroll_aws.as_ref();
    let helper = helper.ok_or_else(|| missing("kleya-enroll-aws"))?;
    wanted.push(("kleya-enroll-aws", helper, &["kleya_for_root"]));
    if has_spaces {
        let spaced = pins.kleya_spaced.as_ref();
        let spaced = spaced.ok_or_else(|| missing("kleya-spaced"))?;
        wanted.push(("kleya-spaced", spaced, &["kleya_for_user"]));
    }
    for (name, pin, installs) in wanted {
        pin.validate(name, false)?;
        let _ = writeln!(out, "kleya_fetch '{name}' '{}' '{}'", pin.url, pin.sha256);
        for install in installs {
            let _ = writeln!(out, "{install} '{name}'");
        }
    }
    out.push_str("ln -sfn /opt/kleya/bin/kleya /usr/local/bin/kleya\n");
    Ok(())
}

/// The units in the order of their start. They stop in the opposite order: first what may still
/// write, then every Space, which stores its last edits, and `kleyad` with its connections last.
fn supervise_config(backend: ContainerBackend) -> serde_json::Value {
    let on_node = |name: &str, rest: &[&str]| {
        let program = format!("/opt/kleya/bin/{name}");
        let mut argv = vec![program.as_str(), "serve", "--system-node"];
        argv.extend(rest);
        json!(argv)
    };
    json!({
        "version": 1,
        "user": "ec2-user",
        "units": [
            {
                "name": "kleyad",
                "argv": on_node("kleyad", &["--supervisor"]),
                "restart": "on-failure",
                "stop_seconds": DAEMON_STOP_SECONDS,
                "output": "log",
                "pre_start": "/usr/local/libexec/kleyad-restore",
                "post_stop": "/usr/local/libexec/kleyad-unconfirmed",
            },
            {
                "name": "kleya-spaced",
                "argv": on_node("kleya-spaced", &["--space", "%i"]),
                "environment": { MALLOC_ARENAS_VARIABLE: SPACE_MALLOC_ARENAS_MAX.to_string() },
                "restart": "on-failure",
                "stop_seconds": SPACE_STOP_TIMEOUT_SECONDS,
                "output": "log",
            },
            {
                "name": "kleya-noded",
                "argv": on_node("kleya-noded", &["--config", "/etc/kleya/noded.json"]),
                "restart": "on-failure",
                "stop_seconds": DAEMON_STOP_SECONDS,
                "output": "log",
            },
            // It has nothing to store, so it gets no time to stop.
            {
                "name": "kleya-attest",
                "argv": [
                    format!("{ROOT_BIN}/kleya-enroll-aws"), "attest", "--backend", backend.as_str(),
                ],
                "restart": "on-failure",
                "stop_seconds": 0,
                // On Fargate the log of the container is the channel for the attestation.
                "output": if backend == ContainerBackend::Fargate { "inherit" } else { "log" },
            },
        ],
    })
}

fn append_configs(out: &mut String, backend: ContainerBackend) -> Result<()> {
    let noded = NodeDaemonConfig {
        readiness: NodeReadinessProbe::Immediate,
        state_dir: "/var/lib/kleya/nodes".into(),
        kleyad_socket: Some("/run/kleya/kleyad.sock".into()),
    };
    noded.validate()?;
    let encoded = |text: serde_json::Result<String>| {
        text.map_err(|e| AwsPluginError::ConfigInvalid(format!("cannot encode a config: {e}")))
    };
    let noded = encoded(serde_json::to_string(&noded))?;
    let units = encoded(serde_json::to_string_pretty(&supervise_config(backend)))?;
    let _ = write!(
        out,
        "\ncat >/etc/kleya/noded.json <<'NODED_CONFIG'\n{noded}\nNODED_CONFIG\n\
         cat >{SUPERVISE_CONFIG} <<'SUPERVISE_CONFIG'\n{units}\nSUPERVISE_CONFIG\n\
         chmod 0644 /etc/kleya/noded.json {SUPERVISE_CONFIG}\n"
    );
    Ok(())
}

/// Render the script that installs a Node in a container, as root and once.
///
/// It ends without `exec`, so another script can follow it.
///
/// # Errors
///
/// Returns [`AwsPluginError::ConfigInvalid`] if a binary is missing or its URL is no HTTPS URL.
///
/// # Panics
///
/// If an asset for containers uses systemd or changes the settings of the SSH server.
pub fn render_container_install(
    setup: &ContainerSetup<'_>,
    cfg: &AwsProviderConfig,
) -> Result<String> {
    cfg.validate()?;
    let pins = pins_of(setup, cfg)?;
    let mut out = String::from(kleya_bootstrap_assets::CONTAINER_ACCOUNT);
    let machine = match setup.target {
        ArtifactTarget::Aarch64 => "aarch64",
        ArtifactTarget::X86_64 => "x86_64",
    };
    let _ = writeln!(
        out,
        "if [ \"$(uname -m)\" != {machine} ]; then\n    \
         echo 'kleya: this script is for {machine}' >&2\n    exit 1\nfi\n"
    );
    if setup.has_dev_environment {
        out.push_str(&render_devbox(&BootstrapVars {
            install_ghostty_terminfo: cfg.install_ghostty_terminfo,
            enable_credential_forwarding: false,
            ghostty_terminfo_source: kleya_bootstrap_assets::GHOSTTY_TERMINFO,
            install_dev_tools: cfg.install_dev_tools,
            node_major: cfg.node_major,
            python_version: &cfg.python_version,
            extra_pre_lines: &[],
            extra_post_lines: &[],
        })?);
        out.push('\n');
    }
    out.push_str(kleya_bootstrap_assets::CONTAINER_INSTALL);
    append_binaries(&mut out, &pins, setup.has_spaces)?;
    if setup.has_spaces {
        out.push_str("dnf install -y git-core\n");
    }
    out.push('\n');
    out.push_str(kleya_bootstrap_assets::RESTORE_HOOKS_INSTALL);
    append_configs(&mut out, setup.backend)?;
    // Two containers of one image must not have the same machine ID.
    out.push_str("\ndnf clean all\n: >/etc/machine-id\nrm -rf -- \"$work\"\ntrap - EXIT\n");
    assert!(!out.contains("systemctl") && !out.contains("AcceptEnv"));
    Ok(out)
}

/// Render the script that starts the Node after each start of its container.
#[must_use]
pub fn render_container_start(backend: ContainerBackend) -> String {
    let backend = backend.as_str();
    format!(
        "#!/usr/bin/env bash\nset -euo pipefail\n\
         {ROOT_BIN}/kleya-enroll-aws identify --backend {backend}\n\
         exec {ROOT_BIN}/kleyad supervise --config {SUPERVISE_CONFIG}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ReleaseArtifacts;
    use kleya_ipc::supervise::SuperviseConfig;

    fn release(target: ArtifactTarget) -> Vec<ReleaseArtifact> {
        let names = [
            "kleyad",
            "kleya-noded",
            "kleya",
            "kleya-enroll-aws",
            "kleya-spaced",
        ];
        let artifact = |name: &str| ReleaseArtifact {
            binary: name.into(),
            target,
            url: format!(
                "https://dl.kleya.dev/releases/v0.1.0/{name}-{}",
                target.triple()
            ),
            sha256: "a".repeat(64),
        };
        names.into_iter().map(artifact).collect()
    }

    fn setup(release: &[ReleaseArtifact]) -> ContainerSetup<'_> {
        ContainerSetup {
            backend: ContainerBackend::Fargate,
            target: ArtifactTarget::Aarch64,
            release,
            has_dev_environment: false,
            has_spaces: true,
        }
    }

    #[test]
    fn scripts_for_a_container() {
        let release = release(ArtifactTarget::Aarch64);
        let mut setup = setup(&release);
        let cfg = AwsProviderConfig::default();
        let fargate = render_container_install(&setup, &cfg).unwrap();
        insta::assert_snapshot!("container_install_fargate", fargate);
        setup.backend = ContainerBackend::Microvm;
        setup.has_spaces = false;
        let microvm = render_container_install(&setup, &cfg).unwrap();
        insta::assert_snapshot!("container_install_microvm", microvm);
        let start = render_container_start(ContainerBackend::Fargate);
        insta::assert_snapshot!("container_start", start);
        assert!(!microvm.contains("kleya_fetch 'kleya-spaced'"));
    }

    #[test]
    fn the_development_environment_is_that_of_ec2_and_comes_before_the_binaries() {
        let release = release(ArtifactTarget::Aarch64);
        let mut setup = setup(&release);
        setup.has_dev_environment = true;
        let script = render_container_install(&setup, &AwsProviderConfig::default()).unwrap();
        let place = |text: &str| script.find(text).unwrap_or_else(|| panic!("no {text}"));
        assert!(place("useradd ") < place("KLEYA_USER_SETUP"));
        assert!(place("rustup.rs") < place("kleya_fetch 'kleyad'"));
        assert!(place("xterm-ghostty") < place("kleya_fetch 'kleyad'"));
    }

    #[test]
    fn root_runs_nothing_that_the_account_can_change() {
        for backend in [ContainerBackend::Fargate, ContainerBackend::Microvm] {
            let start = render_container_start(backend);
            for line in start.lines().filter(|line| line.contains("kleya")) {
                let program = line.trim_start_matches("exec ");
                assert!(program.starts_with("/usr/local/libexec/kleya/"), "{line}");
            }
            assert!(start.contains(&format!("identify --backend {}\n", backend.as_str())));
        }
    }

    #[test]
    fn the_supervisor_accepts_its_configuration() {
        for (backend, output) in [
            (ContainerBackend::Fargate, "inherit"),
            (ContainerBackend::Microvm, "log"),
        ] {
            let value = supervise_config(backend);
            assert_eq!(value["units"][3]["output"], output);
            let config = SuperviseConfig::parse(value.to_string().as_bytes()).unwrap();
            let units: Vec<_> = config.units.iter().map(|u| u.name.as_str()).collect();
            assert_eq!(
                units,
                ["kleyad", "kleya-spaced", "kleya-noded", "kleya-attest"]
            );
            let templates = config.units.iter().filter(|u| u.is_template());
            assert_eq!(templates.count(), 1);
            // Exactly what the supervisor allows for all.
            let stop: u64 = config.units.iter().map(|u| u.stop_seconds).sum();
            assert_eq!(stop, 110);
        }
    }

    #[test]
    fn a_missing_binary_or_one_from_s3_is_refused() {
        let cfg = AwsProviderConfig::default();
        let refused = |release: &[ReleaseArtifact], cfg: &AwsProviderConfig| {
            let refused = render_container_install(&setup(release), cfg);
            refused.unwrap_err().to_string()
        };
        let all = release(ArtifactTarget::Aarch64);
        for at in 0..all.len() {
            let mut some = all.clone();
            let missing = some.remove(at).binary;
            assert!(refused(&some, &cfg).contains(&missing), "{missing}");
        }
        let other = release(ArtifactTarget::X86_64);
        assert!(refused(&other, &cfg).contains("aarch64-unknown-linux-gnu"));
        let mut pins = release_pins(&all, ArtifactTarget::Aarch64).unwrap();
        if let Some(pins) = &mut pins {
            pins.kleya.url = "s3://bucket/kleya".into();
        }
        let from_s3 = AwsProviderConfig {
            artifacts: ReleaseArtifacts {
                arm64: pins,
                x86_64: None,
            },
            ..AwsProviderConfig::default()
        };
        assert!(refused(&all, &from_s3).contains("must use https://"));
    }
}
