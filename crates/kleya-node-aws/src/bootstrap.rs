//! AL2023 Node bootstrap rendering for `kleya-node-aws`.
//!
//! Installs `/opt/kleya/bin/{kleyad,kleya-noded,kleya}`, optional
//! `kleya-enroll-aws` (for `--enrollment secret`), optional `kleya-spaced` +
//! `nfs-utils` (when `"spaces"` is enabled), masks OpenSSH units, installs the
//! sudo rule with which `kleyad` restarts capability units, and enables
//! independent systemd units (`kleyad.service`, `kleya-noded.service`, and
//! optional `kleya-spaced@.service`).

use crate::{
    architecture::Architecture,
    config::{ArchArtifacts, ArtifactPin, AwsProviderConfig, ReleaseArtifacts},
    AwsPluginError, Result,
};
use kleya_core::{
    bootstrap::{
        encode::encode_user_data,
        render::{render as render_devbox, BootstrapVars},
    },
    limits::{
        MALLOC_ARENAS_VARIABLE, NODE_PROGRAMS_MEMORY_PERCENT, SPACE_MALLOC_ARENAS_MAX,
        SPACE_STOP_TIMEOUT_SECONDS, TASK_UNIT_STOP_SECONDS,
    },
    remote::Enrollment,
};
use node_core::{
    ArtifactTarget, NodeDaemonConfig, NodeKind, NodeLaunchSpec, NodeReadinessProbe, ReleaseArtifact,
};
use serde::Serialize;
use std::fmt::Write as _;

/// Public Node configuration written to `/etc/kleya/kleyad.json` on first boot.
#[derive(Debug, Serialize)]
struct KleyadPublicConfig<'a> {
    node_kind: NodeKind,
    provider: &'a str,
    controller: &'a str,
    nonce: &'a str,
    enrollment: Enrollment,
    delivery_key: Option<&'a str>,
    enabled_capabilities: &'a [String],
}

/// The binaries that the launch request names for one target, or nothing if it names none.
fn release_pins(all: &[ReleaseArtifact], target: ArtifactTarget) -> Result<Option<ArchArtifacts>> {
    if all.iter().all(|a| a.target != target) {
        return Ok(None);
    }
    let pin = |binary: &str| {
        let found = all
            .iter()
            .find(|a| a.target == target && a.binary == binary)?;
        Some(ArtifactPin {
            url: found.url.clone(),
            sha256: found.sha256.clone(),
        })
    };
    let required = |binary: &str| {
        pin(binary).ok_or_else(|| {
            let target = target.triple();
            AwsPluginError::ConfigInvalid(format!("release_artifacts has no {binary} for {target}"))
        })
    };
    Ok(Some(ArchArtifacts {
        kleyad: required("kleyad")?,
        kleya_noded: required("kleya-noded")?,
        kleya: required("kleya")?,
        kleya_enroll_aws: pin("kleya-enroll-aws"),
        kleya_spaced: pin("kleya-spaced"),
    }))
}

/// The binaries of this launch: for each architecture those of the configuration if it names
/// any, and otherwise those of the release. The two are never mixed for one architecture,
/// because all binaries of a Node must have one revision.
fn artifacts_of(spec: &NodeLaunchSpec, cfg: &AwsProviderConfig) -> Result<ReleaseArtifacts> {
    let of = |configured: &Option<ArchArtifacts>, target| match configured {
        Some(pins) => Ok(Some(pins.clone())),
        None => release_pins(&spec.release_artifacts, target),
    };
    let artifacts = ReleaseArtifacts {
        arm64: of(&cfg.artifacts.arm64, ArtifactTarget::Aarch64)?,
        x86_64: of(&cfg.artifacts.x86_64, ArtifactTarget::X86_64)?,
    };
    if artifacts.arm64.is_none() && artifacts.x86_64.is_none() {
        return Err(AwsPluginError::ConfigInvalid(
            "the launch names no release binaries, and [providers.aws.artifacts] has none".into(),
        ));
    }
    let secret_mode = spec.enrollment == Enrollment::Secret;
    let spaces_enabled = spec.enabled_capabilities.iter().any(|c| c == "spaces");
    for pins in [&artifacts.arm64, &artifacts.x86_64].into_iter().flatten() {
        validate_arch_pins(pins, secret_mode, spaces_enabled)?;
    }
    Ok(artifacts)
}

/// Check that this launch has binaries for the architecture of `instance_type`. The Node would
/// start without them all the same, and never connect.
///
/// # Errors
///
/// Returns [`AwsPluginError::ConfigInvalid`] if it has none, or if a pin is not valid.
pub fn check_binaries(
    spec: &NodeLaunchSpec,
    cfg: &AwsProviderConfig,
    instance_type: &str,
) -> Result<()> {
    let artifacts = artifacts_of(spec, cfg)?;
    let Some(architecture) = Architecture::of_instance_type(instance_type) else {
        return Ok(());
    };
    let found = match architecture {
        Architecture::Arm64 => &artifacts.arm64,
        Architecture::X86_64 => &artifacts.x86_64,
    };
    if found.is_some() {
        return Ok(());
    }
    let name = architecture.name();
    Err(AwsPluginError::ConfigInvalid(format!(
        "the instance type {instance_type} is {name}, but the launch has no binaries for {name}: \
         add them as [providers.aws.artifacts.{name}], or choose another --instance-type"
    )))
}

fn validate_arch_pins(arch: &ArchArtifacts, secret_mode: bool, spaces_enabled: bool) -> Result<()> {
    arch.kleyad.validate("kleyad", secret_mode)?;
    arch.kleya_noded.validate("kleya-noded", secret_mode)?;
    arch.kleya.validate("kleya", secret_mode)?;
    if secret_mode {
        let pin = arch.kleya_enroll_aws.as_ref().ok_or_else(|| {
            AwsPluginError::ConfigInvalid(
                "secret enrollment requires pinned kleya-enroll-aws artifact".into(),
            )
        })?;
        pin.validate("kleya-enroll-aws", true)?;
    }
    if spaces_enabled {
        let pin = arch.kleya_spaced.as_ref().ok_or_else(|| {
            AwsPluginError::ConfigInvalid(
                "spaces capability requires pinned kleya-spaced artifact".into(),
            )
        })?;
        pin.validate("kleya-spaced", secret_mode)?;
    }
    Ok(())
}

fn append_download_case(
    out: &mut String,
    arch_label: &str,
    pins: &ArchArtifacts,
    secret_mode: bool,
    spaces_enabled: bool,
) {
    let write_entry = |buf: &mut String, bin: &str, pin: &ArtifactPin| {
        let _ = writeln!(
            buf,
            "        kleya_fetch '{bin}' '{}' '{}'",
            pin.url, pin.sha256
        );
    };
    let _ = writeln!(out, "    {arch_label})");
    write_entry(out, "kleyad", &pins.kleyad);
    write_entry(out, "kleya-noded", &pins.kleya_noded);
    write_entry(out, "kleya", &pins.kleya);
    if secret_mode {
        if let Some(pin) = &pins.kleya_enroll_aws {
            write_entry(out, "kleya-enroll-aws", pin);
        }
    }
    if spaces_enabled {
        if let Some(pin) = &pins.kleya_spaced {
            write_entry(out, "kleya-spaced", pin);
        }
    }
    out.push_str("        ;;\n");
}

fn append_restore_hooks(out: &mut String) {
    out.push_str(
        r#"cat >/usr/local/libexec/kleyad-restore <<'RESTORE'
#!/usr/bin/env bash
bin=/opt/kleya/bin/kleyad
if [ -e "$bin.pending" ]; then
    if [ -x "$bin.previous" ]; then
        mv -f -- "$bin.previous" "$bin" && echo 'kleyad: restored the previous daemon'
    fi
    rm -f -- "$bin.pending"
fi
exit 0
RESTORE
chmod 0755 /usr/local/libexec/kleyad-restore

cat >/usr/local/libexec/kleyad-unconfirmed <<'UNCONFIRMED'
#!/usr/bin/env bash
if [ -e /opt/kleya/bin/kleyad.pending ]; then
    echo 'kleyad: the pushed daemon stopped before a controller confirmed it'
    exit 1
fi
exit 0
UNCONFIRMED
chmod 0755 /usr/local/libexec/kleyad-unconfirmed
"#,
    );
}

/// The service that runs all programs of the Node, and the slice that limits their memory.
///
/// With `Delegate=memory`, `kleya-noded` gives each session a control group of its own. A process
/// that the kernel ends there does not stop the service (`OOMPolicy=continue`).
///
/// `kleya-taskd@.service` is the supervisor of a program that goes on without the caller. Its unit
/// is separate, because all programs in the group of `kleya-noded` end when that restarts. Nothing
/// starts it again, and `kleya-noded` starts it when somebody asks for a task.
fn append_noded_units(out: &mut String) {
    let _ = write!(
        out,
        r"
cat >/etc/systemd/system/kleya.slice <<'SLICE_UNIT'
[Unit]
Description=Programs of the Kleya Node

[Slice]
MemoryMax={NODE_PROGRAMS_MEMORY_PERCENT}%
SLICE_UNIT

cat >/etc/systemd/system/kleya-noded.service <<'NODED_UNIT'
[Unit]
Description=Kleya remote compute execution capability daemon
After=network-online.target kleyad.service
Wants=kleyad.service

[Service]
User=ec2-user
WorkingDirectory=/home/ec2-user
ExecStart=/opt/kleya/bin/kleya-noded serve --system-node --config /etc/kleya/noded.json
Restart=on-failure
RestartSec=5s
TimeoutStopSec=10s
Slice=kleya.slice
Delegate=memory
OOMPolicy=continue

[Install]
WantedBy=multi-user.target
NODED_UNIT

cat >/etc/systemd/system/kleya-taskd@.service <<'TASKD_UNIT'
[Unit]
Description=Program on the Kleya Node that goes on without the caller (%i)
CollectMode=inactive-or-failed

[Service]
User=ec2-user
WorkingDirectory=/home/ec2-user
ExecStart=/opt/kleya/bin/kleya-noded task --system-node %i
KillMode=mixed
TimeoutStopSec={TASK_UNIT_STOP_SECONDS}s
Slice=kleya.slice
Delegate=memory
OOMPolicy=continue
TASKD_UNIT
",
    );
}

fn append_systemd_units(out: &mut String, spaces_enabled: bool) {
    out.push_str(
        r"cat >/etc/systemd/system/kleyad.service <<'KLEYAD_UNIT'
[Unit]
Description=Kleya core networking and capability bus daemon
After=network-online.target cloud-final.service
Wants=network-online.target

[Service]
User=ec2-user
WorkingDirectory=/home/ec2-user
RuntimeDirectory=kleya
RuntimeDirectoryMode=0700
RuntimeDirectoryPreserve=restart
ExecStartPre=+/usr/local/libexec/kleya-check-ssh
ExecStartPre=/usr/local/libexec/kleyad-restore
ExecStart=/opt/kleya/bin/kleyad serve --system-node
ExecStopPost=/usr/local/libexec/kleyad-unconfirmed
Restart=on-failure
RestartSec=5s
TimeoutStopSec=10s
MemoryMax=50%

[Install]
WantedBy=multi-user.target
KLEYAD_UNIT
",
    );
    append_noded_units(out);
    if spaces_enabled {
        let _ = write!(
            out,
            r"
cat >/etc/systemd/system/kleya-spaced@.service <<'SPACED_UNIT'
[Unit]
Description=Kleya Spaces sparse NFSv3 capability daemon (%i)
After=network-online.target kleyad.service
Wants=network-online.target

[Service]
User=ec2-user
WorkingDirectory=/home/ec2-user
Environment={MALLOC_ARENAS_VARIABLE}={SPACE_MALLOC_ARENAS_MAX}
ExecStart=/opt/kleya/bin/kleya-spaced serve --system-node --space %i
Restart=on-failure
RestartSec=5s
TimeoutStopSec={SPACE_STOP_TIMEOUT_SECONDS}s

[Install]
WantedBy=multi-user.target
SPACED_UNIT
",
        );
    }
    out.push_str(
        r"systemctl daemon-reload
systemctl enable kleyad.service kleya-noded.service
systemctl start --no-block kleyad.service kleya-noded.service
",
    );
}

fn append_initial_binding_seed(out: &mut String) {
    out.push_str(
        r#"if [ ! -e /var/lib/kleya/binding.json ]; then
    imds_token=$(curl -fsSL --max-time 10 -X PUT http://169.254.169.254/latest/api/token \
        -H 'X-aws-ec2-metadata-token-ttl-seconds: 60')
    curl -fsSL --max-time 10 -H "X-aws-ec2-metadata-token: $imds_token" \
        http://169.254.169.254/latest/dynamic/instance-identity/document >"$work/imds.json"
    python3 - "$work/imds.json" /etc/kleya/kleyad.json "$work/binding.json" <<'SEED_BINDING'
import json, pathlib, sys
imds = json.loads(pathlib.Path(sys.argv[1]).read_text())
cfg = json.loads(pathlib.Path(sys.argv[2]).read_text())
doc = {
    "node_kind": cfg["node_kind"],
    "provider": cfg["provider"],
    "scope": f"{imds['accountId']}/{imds['region']}",
    "host_id": imds["instanceId"],
    "nonce": cfg["nonce"],
    "controller": cfg["controller"],
    "node_endpoint": None,
    "enrollment": cfg["enrollment"],
    "state": "pending",
}
if cfg.get("delivery_key") is not None:
    doc["delivery_key"] = cfg["delivery_key"]
pathlib.Path(sys.argv[3]).write_text(json.dumps(doc))
SEED_BINDING
    install -m 0600 -o ec2-user -g ec2-user "$work/binding.json" /var/lib/kleya/binding.json
fi
"#,
    );
}

fn render_install_section(
    spec: &NodeLaunchSpec,
    artifacts: &ReleaseArtifacts,
    secret_mode: bool,
    spaces_enabled: bool,
) -> Result<String> {
    let kleyad_cfg = KleyadPublicConfig {
        node_kind: NodeKind::AwsEc2,
        provider: "aws",
        controller: &spec.controller,
        nonce: &spec.launch_nonce,
        enrollment: spec.enrollment,
        delivery_key: spec.delivery_key.as_deref(),
        enabled_capabilities: &spec.enabled_capabilities,
    };
    let kleyad_json = serde_json::to_string(&kleyad_cfg).map_err(|e| {
        AwsPluginError::ConfigInvalid(format!("failed to encode kleyad config: {e}"))
    })?;

    let noded_cfg = NodeDaemonConfig {
        readiness: NodeReadinessProbe::CloudInit,
        state_dir: "/var/lib/kleya/nodes".into(),
        kleyad_socket: Some("/run/kleya/kleyad.sock".into()),
    };
    noded_cfg.validate()?;
    let noded_json = serde_json::to_string(&noded_cfg).map_err(|e| {
        AwsPluginError::ConfigInvalid(format!("failed to encode noded config: {e}"))
    })?;

    let mut out = String::from(
        r#"set +x
set -euo pipefail
/usr/local/libexec/kleya-check-ssh
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
install -d -m 0755 -o ec2-user -g ec2-user /opt/kleya /opt/kleya/bin
install -d -m 0700 -o ec2-user -g ec2-user /var/lib/kleya /var/lib/kleya/nodes
install -d -m 0755 /etc/kleya

kleya_fetch() {
    local name="$1" url="$2" sha="$3"
    case "$url" in
        s3://*) timeout 180 aws s3 cp --only-show-errors "$url" "$work/$name" ;;
        https://*) curl --proto '=https' --proto-redir '=https' -fsSL --max-time 180 "$url" -o "$work/$name" ;;
        *) echo "unsupported artifact URL scheme for $name" >&2; exit 1 ;;
    esac
    printf '%s  %s\n' "$sha" "$work/$name" | sha256sum -c -
    install -m 0755 -o ec2-user -g ec2-user "$work/$name" "/opt/kleya/bin/$name"
}

case "$(uname -m)" in
"#,
    );
    if let Some(arm) = &artifacts.arm64 {
        append_download_case(&mut out, "aarch64", arm, secret_mode, spaces_enabled);
    }
    if let Some(x86) = &artifacts.x86_64 {
        append_download_case(&mut out, "x86_64", x86, secret_mode, spaces_enabled);
    }
    out.push_str(
        "    *) echo 'unsupported Kleya Node architecture' >&2; exit 1 ;;\nesac\n\n\
         ln -sfn /opt/kleya/bin/kleya /usr/local/bin/kleya\n",
    );
    if spaces_enabled {
        out.push_str("dnf install -y nfs-utils\n");
    }
    append_restore_hooks(&mut out);
    out.push('\n');
    out.push_str(kleya_bootstrap_assets::RESTART_RULE_INSTALL);
    let _ = writeln!(
        out,
        "\ncat >/etc/kleya/kleyad.json <<'KLEYAD_CONFIG'\n{kleyad_json}\nKLEYAD_CONFIG\nchmod 0644 /etc/kleya/kleyad.json"
    );
    let _ = writeln!(
        out,
        "\ncat >/etc/kleya/noded.json <<'NODED_CONFIG'\n{noded_json}\nNODED_CONFIG\nchmod 0644 /etc/kleya/noded.json\n"
    );
    append_initial_binding_seed(&mut out);
    out.push('\n');
    append_systemd_units(&mut out, spaces_enabled);
    Ok(out)
}

/// Render the full AL2023 Node bootstrap script for a launch specification.
///
/// # Errors
///
/// Returns [`AwsPluginError::ConfigInvalid`] if launch parameters or artifact pins
/// are missing or invalid.
pub fn render_node_bootstrap(spec: &NodeLaunchSpec, cfg: &AwsProviderConfig) -> Result<String> {
    spec.validate()?;
    cfg.validate()?;
    let artifacts = artifacts_of(spec, cfg)?;
    let secret_mode = spec.enrollment == Enrollment::Secret;
    let spaces_enabled = spec.enabled_capabilities.iter().any(|c| c == "spaces");

    let vars = BootstrapVars {
        install_ghostty_terminfo: cfg.install_ghostty_terminfo,
        enable_credential_forwarding: false,
        ghostty_terminfo_source: kleya_bootstrap_assets::GHOSTTY_TERMINFO,
        install_dev_tools: cfg.install_dev_tools,
        node_major: cfg.node_major,
        python_version: &cfg.python_version,
        extra_pre_lines: &[],
        extra_post_lines: &[],
    };
    let devbox = render_devbox(&vars)?;
    let install = render_install_section(spec, &artifacts, secret_mode, spaces_enabled)?;
    let full = format!(
        "{}\n{devbox}\n{install}",
        kleya_bootstrap_assets::SERVICE_GUARD
    );
    debug_assert!(!full.contains("AcceptEnv"));
    debug_assert!(full.contains("kleyad.service"));
    debug_assert!(full.contains("kleya-noded.service"));
    Ok(full)
}

/// Render and gzip+base64 encode the AL2023 Node bootstrap user data, enforcing
/// AWS EC2's 16 KiB gzipped wire cap.
///
/// # Errors
///
/// Returns [`AwsPluginError::ConfigInvalid`] if rendering or size checks fail.
pub fn render_encoded_user_data(spec: &NodeLaunchSpec, cfg: &AwsProviderConfig) -> Result<String> {
    let script = render_node_bootstrap(spec, cfg)?;
    let encoded = encode_user_data(&script)?;
    debug_assert_ne!(encoded, "");
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kleya_core::{limits::USER_DATA_BASE64_BYTES_MAX, model::market::MarketKind};
    use serde_json::json;
    use std::io::Write as _;

    #[cfg(target_os = "linux")]
    mod nodejs;

    fn sample_pin(name: &str, scheme: &str) -> ArtifactPin {
        ArtifactPin {
            url: format!("{scheme}://releases.kleya.dev/v0.1/{name}"),
            sha256: "a".repeat(64),
        }
    }

    fn sample_cfg(scheme: &str, with_enroll: bool, with_spaces: bool) -> AwsProviderConfig {
        AwsProviderConfig {
            install_ghostty_terminfo: false,
            artifacts: ReleaseArtifacts {
                arm64: Some(ArchArtifacts {
                    kleyad: sample_pin("kleyad-arm64", scheme),
                    kleya_noded: sample_pin("kleya-noded-arm64", scheme),
                    kleya: sample_pin("kleya-arm64", scheme),
                    kleya_enroll_aws: with_enroll
                        .then(|| sample_pin("kleya-enroll-aws-arm64", scheme)),
                    kleya_spaced: with_spaces.then(|| sample_pin("kleya-spaced-arm64", scheme)),
                }),
                x86_64: None,
            },
            ..AwsProviderConfig::default()
        }
    }

    fn sample_spec(enrollment: Enrollment, caps: &[&str]) -> NodeLaunchSpec {
        NodeLaunchSpec {
            name: "devbox-1".into(),
            launch_nonce: "b".repeat(64),
            controller: "c".repeat(64),
            backend: None,
            enrollment,
            delivery_key: (enrollment == Enrollment::Secret)
                .then(|| "arn:aws:kms:eu-west-1:123456789012:key/1234".into()),
            instance_type: None,
            market: Some(MarketKind::Spot),
            disk_gib: None,
            enabled_capabilities: caps.iter().map(|s| (*s).to_owned()).collect(),
            release_artifacts: Vec::new(),
            dry_run: false,
            provider_config: json!({}),
        }
    }

    #[test]
    fn fingerprint_nodes_only_bootstrap_snapshot_and_size_check() {
        let cfg = sample_cfg("https", false, false);
        let spec = sample_spec(Enrollment::Fingerprint, &["nodes"]);
        let script = render_node_bootstrap(&spec, &cfg).unwrap();

        assert!(script.contains("systemctl mask \"$unit\""));
        assert!(script.contains("/opt/kleya/bin/$name"));
        assert!(script.contains("kleya_fetch 'kleyad'"));
        assert!(script.contains("kleya_fetch 'kleya-noded'"));
        assert!(script.contains("kleya_fetch 'kleya'"));
        assert!(!script.contains("kleya-enroll-aws"));
        assert!(!script.contains("kleya-spaced"));
        assert!(!script.contains("nfs-utils"));
        assert!(!script.contains("AcceptEnv"));
        assert!(script.contains("ExecStart=/opt/kleya/bin/kleyad serve"));
        assert!(script.contains("ExecStart=/opt/kleya/bin/kleya-noded serve"));
        assert_eq!(script.matches("\nMemoryMax=50%\n").count(), 1);
        let noded = script.split("NODED_UNIT").nth(1).unwrap();
        assert!(noded.contains("\nSlice=kleya.slice\nDelegate=memory\nOOMPolicy=continue\n"));
        let task = script.split("TASKD_UNIT").nth(1).unwrap();
        assert!(task.contains("\nExecStart=/opt/kleya/bin/kleya-noded task --system-node %i\n"));
        assert!(task.contains("\nSlice=kleya.slice\nDelegate=memory\nOOMPolicy=continue\n"));
        // systemd leaves the supervisor the time to end its program, and never starts it again.
        let stop = format!("\nKillMode=mixed\nTimeoutStopSec={TASK_UNIT_STOP_SECONDS}s\n");
        assert!(task.contains(&stop), "{task}");
        assert!(!task.contains("Restart=") && !task.contains("[Install]"));
        let slice = script.split("SLICE_UNIT").nth(1).unwrap();
        assert!(slice.ends_with("\n[Slice]\nMemoryMax=85%\n"), "{slice}");
        // `kleyad` and the daemons of Spaces stay outside.
        assert_eq!(script.matches("\nSlice=").count(), 2);
        assert!(script.contains("\nRuntimeDirectoryPreserve=restart\n"));
        assert!(script.contains("systemctl start --no-block kleyad.service kleya-noded.service"));

        // The rule is checked and in place before kleyad starts, for the account it runs as.
        let rule = script.find("\nec2-user ALL=(root) NOPASSWD: /usr/bin/systemctl ^restart ");
        let checked = script.find("\nvisudo -cqf \"$work/restart-rule\"\n");
        let installed = script.find("/etc/sudoers.d/90-kleya-restart\n");
        let started = script.find("\nsystemctl start --no-block kleyad.service");
        assert!(rule.is_some() && rule < checked && checked < installed && installed < started);
        assert!(script.contains("\nUser=ec2-user\n") && !script.contains("\nNoNewPrivileges="));

        // Verify it fits within AWS 16 KiB gzipped user-data limit even with ghostty enabled.
        let mut with_ghostty = cfg;
        with_ghostty.install_ghostty_terminfo = true;
        assert!(render_encoded_user_data(&spec, &with_ghostty).is_ok());

        let install_only = render_install_section(
            &spec,
            &sample_cfg("https", false, false).artifacts,
            false,
            false,
        )
        .unwrap();
        insta::assert_snapshot!("install_fingerprint_nodes_only", install_only);
        assert!(!script.contains("nvm"));
        insta::assert_snapshot!("user_setup", user_setup(&script));
    }

    /// What the bootstrap runs as the development user.
    fn user_setup(script: &str) -> &str {
        script.split("KLEYA_USER_SETUP").nth(1).unwrap()
    }

    /// Run the steps for the coding harnesses in `home`, as the bootstrap does: from stdin, with
    /// `-e` and `pipefail`. `claude` and `codex` are what `curl` gives for their installers.
    fn install_harnesses(home: &std::path::Path, claude: &str, codex: &str) -> (bool, String) {
        let curl = format!(
            "#!/bin/sh\ncase \"$*\" in\n*//claude.ai/*) {claude} ;;\n*//chatgpt.com/*)\n\
             while [ $# -gt 0 ] && [ \"$1\" != -o ]; do shift; done\n\
             {{ {codex}; }} >\"${{2:-/dev/stdout}}\" ;;\n*) exit 9 ;;\nesac\n"
        );
        // macOS has no `timeout`. On Linux the real one runs, with one second for each limit.
        let timeout = if cfg!(target_os = "linux") {
            "#!/bin/sh\n[ \"$1 $2 $3\" = '-k 10 300' ] || { shift; exec /usr/bin/timeout 1 \"$@\"; }\n\
             shift 3\nexec /usr/bin/timeout -k 1 1 \"$@\"\n"
        } else {
            "#!/bin/sh\nshift 3\nexec \"$@\"\n"
        };
        let cfg = sample_cfg("https", false, false);
        let spec = sample_spec(Enrollment::Fingerprint, &["nodes"]);
        let script = render_node_bootstrap(&spec, &cfg).unwrap();
        let steps = user_setup(&script)
            .split("# Coding harnesses.")
            .nth(1)
            .unwrap();
        let stubs = [("curl", curl.as_str()), ("timeout", timeout)];
        run_steps(home, &stubs, &format!("#{steps}"))
    }

    /// Run `steps` in `home` from stdin, with `-e` and `pipefail`, and `stubs` first in `PATH`.
    /// Returns whether they came to their end, and what they wrote to stderr.
    fn run_steps(home: &std::path::Path, stubs: &[(&str, &str)], steps: &str) -> (bool, String) {
        use std::{os::unix::fs::PermissionsExt as _, process::Stdio};
        let bin = home.join("stubs");
        std::fs::create_dir_all(&bin).unwrap();
        for (name, text) in stubs {
            std::fs::write(bin.join(name), text).unwrap();
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(bin.join(name), mode).unwrap();
        }
        let path = std::env::var("PATH").unwrap();
        // A file and no pipe: the `timeout` of some systems leaves the children of what it kills
        // behind, and the end of a pipe would wait for them.
        let log = bin.join("log");
        let mut bash = std::process::Command::new("/bin/bash")
            .env("HOME", home)
            .env("PATH", format!("{}:{path}", bin.display()))
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        let input = format!("set -exo pipefail\n{steps}\ntouch \"$HOME/finished\"\n");
        bash.stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let status = bash.wait().unwrap();
        let log = std::fs::read_to_string(&log).unwrap();
        let finished = status.success() && home.join("finished").exists();
        (finished, log)
    }

    /// The settings, which must be whole and readable by their owner only.
    fn claude_settings(home: &std::path::Path) -> serde_json::Value {
        use std::os::unix::fs::PermissionsExt as _;
        assert!(!home.join(".claude.json.kleya").exists());
        let mode = home.join(".claude.json").metadata().unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
        serde_json::from_slice(&std::fs::read(home.join(".claude.json")).unwrap()).unwrap()
    }

    const CODEX_WARNING: &str = "\nkleya: warning: Codex was not installed\n";
    const CLAUDE_WARNING: &str = "\nkleya: warning: Claude Code will show its first start\n";

    #[test]
    fn the_harnesses_are_installed_and_claude_code_keeps_its_settings() {
        let home = tempfile::tempdir().unwrap();
        let claude = r#"echo 'echo "{\"installMethod\":\"native\"}" >~/.claude.json'"#;
        let codex =
            r#"echo 'mkdir -p ~/.local/bin; echo "$CODEX_NON_INTERACTIVE" >~/.local/bin/codex'"#;
        let (finished, log) = install_harnesses(home.path(), claude, codex);
        assert!(finished, "{log}");
        assert!(
            !log.contains(CODEX_WARNING) && !log.contains(CLAUDE_WARNING),
            "{log}"
        );
        let expected = json!({"installMethod": "native", "hasCompletedOnboarding": true});
        assert_eq!(claude_settings(home.path()), expected);
        let installed = std::fs::read_to_string(home.path().join(".local/bin/codex")).unwrap();
        assert_eq!(installed, "1\n");
    }

    #[test]
    fn a_codex_installer_that_fails_leaves_a_ready_node() {
        for codex in ["exit 22", "echo 'exit 1'"] {
            let home = tempfile::tempdir().unwrap();
            let (finished, log) = install_harnesses(home.path(), "echo true", codex);
            assert!(finished && log.contains(CODEX_WARNING), "{codex}: {log}");
            assert!(!log.contains(CLAUDE_WARNING), "{log}");
            let expected = json!({"hasCompletedOnboarding": true});
            assert_eq!(claude_settings(home.path()), expected);
        }
    }

    /// The start of the script must not run alone, and it may have been cut anywhere.
    #[test]
    fn a_codex_installer_that_arrives_in_part_does_not_run() {
        let home = tempfile::tempdir().unwrap();
        let codex = "echo 'touch ~/ran'; exit 28";
        let (finished, log) = install_harnesses(home.path(), "echo true", codex);
        assert!(finished && log.contains(CODEX_WARNING), "{log}");
        assert!(!home.path().join("ran").exists(), "{log}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_codex_installer_that_hangs_is_killed_and_leaves_nothing_large() {
        const HANG_SECONDS: u64 = 12;
        let home = tempfile::tempdir().unwrap();
        let codex = format!(
            "echo 'trap \"\" TERM; d=~/.codex/packages/standalone/releases; \
             mkdir -p $d/.staging.1 $d/1; mktemp -d >~/work; sleep {HANG_SECONDS}'"
        );
        let begun = std::time::Instant::now();
        let (finished, log) = install_harnesses(home.path(), "echo true", &codex);
        assert!(begun.elapsed().as_secs() < HANG_SECONDS / 2, "{log}");
        assert!(finished && log.contains(CODEX_WARNING), "{log}");
        let releases = home.path().join(".codex/packages/standalone/releases");
        assert!(releases.join("1").exists() && !releases.join(".staging.1").exists());
        let work = std::fs::read_to_string(home.path().join("work")).unwrap();
        assert!(!std::path::Path::new(work.trim()).exists(), "{work}");
    }

    #[test]
    fn claude_settings_that_cannot_be_read_stay_and_the_bootstrap_goes_on() {
        let home = tempfile::tempdir().unwrap();
        let claude = "echo 'echo damaged >~/.claude.json'";
        let (finished, log) = install_harnesses(home.path(), claude, "echo true");
        assert!(finished && log.contains(CLAUDE_WARNING), "{log}");
        assert!(!log.contains(CODEX_WARNING), "{log}");
        let kept = std::fs::read_to_string(home.path().join(".claude.json")).unwrap();
        assert_eq!(kept, "damaged\n");
    }

    #[test]
    fn a_claude_code_installer_that_fails_ends_the_bootstrap() {
        let home = tempfile::tempdir().unwrap();
        let (finished, log) = install_harnesses(home.path(), "exit 22", "echo true");
        assert!(
            !finished && !home.path().join(".claude.json").exists(),
            "{log}"
        );
    }

    /// The `cloud-init` probe of `kleya-noded` needs this order: during a later boot, the record
    /// that it reads looks finished between two stages of `cloud-init`.
    #[test]
    fn the_daemons_start_after_the_last_stage_of_cloud_init() {
        let cfg = sample_cfg("https", false, false);
        let spec = sample_spec(Enrollment::Fingerprint, &["nodes"]);
        let script = render_node_bootstrap(&spec, &cfg).unwrap();

        for (unit, predecessor) in [
            ("KLEYAD_UNIT", "cloud-final.service"),
            ("NODED_UNIT", "kleyad.service"),
        ] {
            let text = script.split(unit).nth(1).unwrap();
            let mut after = text.lines().filter_map(|line| line.strip_prefix("After="));
            assert!(
                after.any(|names| names.split(' ').any(|name| name == predecessor)),
                "{text}"
            );
        }
    }

    #[test]
    fn secret_nodes_and_spaces_bootstrap_includes_enroll_and_spaced() {
        let cfg = sample_cfg("s3", true, true);
        let spec = sample_spec(Enrollment::Secret, &["nodes", "spaces"]);
        let script = render_node_bootstrap(&spec, &cfg).unwrap();

        assert!(script.contains("kleya_fetch 'kleya-enroll-aws'"));
        assert!(script.contains("kleya_fetch 'kleya-spaced'"));
        assert!(script.contains("dnf install -y nfs-utils"));
        assert!(script.contains("kleya-spaced@.service"));
        let unit = script.split("SPACED_UNIT").nth(1).unwrap();
        let stop = format!("\nTimeoutStopSec={SPACE_STOP_TIMEOUT_SECONDS}s\n");
        assert!(unit.contains(&stop), "{unit}");
        assert!(
            unit.contains("\nEnvironment=MALLOC_ARENA_MAX=4\n"),
            "{unit}"
        );
        assert_eq!(script.matches("\nMemoryMax=50%\n").count(), 1);
        assert!(script.contains("\nRuntimeDirectoryPreserve=restart\n"));
        assert!(render_encoded_user_data(&spec, &cfg).is_ok());

        // The largest script, for both architectures, leaves 4 KiB of the limit.
        let mut largest = cfg.clone();
        largest.install_ghostty_terminfo = true;
        largest.install_dev_tools = true;
        largest.artifacts.x86_64.clone_from(&cfg.artifacts.arm64);
        let encoded = render_encoded_user_data(&spec, &largest).unwrap();
        let spare = USER_DATA_BASE64_BYTES_MAX - encoded.len();
        assert!(spare >= 4 * 1024 * 4 / 3, "{spare} base64 bytes to spare");

        let install_only = render_install_section(&spec, &cfg.artifacts, true, true).unwrap();
        insta::assert_snapshot!("install_secret_nodes_and_spaces", install_only);
    }

    #[test]
    fn refuses_missing_optional_artifacts_and_s3_with_fingerprint() {
        let no_enroll = sample_cfg("https", false, false);
        let secret_spec = sample_spec(Enrollment::Secret, &["nodes"]);
        assert!(render_node_bootstrap(&secret_spec, &no_enroll).is_err());

        let no_spaces = sample_cfg("https", false, false);
        let spaces_spec = sample_spec(Enrollment::Fingerprint, &["nodes", "spaces"]);
        assert!(render_node_bootstrap(&spaces_spec, &no_spaces).is_err());

        let s3_cfg = sample_cfg("s3", false, false);
        let fp_spec = sample_spec(Enrollment::Fingerprint, &["nodes"]);
        assert!(render_node_bootstrap(&fp_spec, &s3_cfg).is_err());
    }

    /// A digest that compresses as badly as a real one, and differs for each name.
    fn digest_of(name: &str) -> String {
        let mix = |state: u64, byte: u8| {
            let mixed = (state ^ u64::from(byte)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            mixed ^ (mixed >> 29)
        };
        let part = |start: u64| format!("{:016x}", name.bytes().fold(start, mix));
        (1..=4).map(part).collect()
    }

    /// The binaries of a release for both targets, each with a digest of its own.
    fn release_artifacts() -> Vec<ReleaseArtifact> {
        let mut all = Vec::new();
        for target in ArtifactTarget::ALL {
            for binary in [
                "kleyad",
                "kleya-noded",
                "kleya",
                "kleya-spaced",
                "kleya-enroll-aws",
            ] {
                let name = format!("{binary}-{}", target.triple());
                all.push(ReleaseArtifact {
                    binary: binary.into(),
                    target,
                    url: format!("https://dl.kleya.dev/releases/v0.1.0/{name}"),
                    sha256: digest_of(&name),
                });
            }
        }
        all
    }

    #[test]
    fn the_binaries_of_the_release_are_used_for_both_architectures() {
        let mut spec = sample_spec(Enrollment::Secret, &["nodes", "spaces"]);
        spec.release_artifacts = release_artifacts();
        let mut cfg = AwsProviderConfig {
            install_dev_tools: true,
            ..AwsProviderConfig::default()
        };
        assert!(cfg.install_ghostty_terminfo);
        // The largest script, with real digests, leaves 4 KiB of the limit.
        let encoded = render_encoded_user_data(&spec, &cfg).unwrap();
        let spare = USER_DATA_BASE64_BYTES_MAX - encoded.len();
        assert!(spare >= 4 * 1024 * 4 / 3, "{spare} base64 bytes to spare");

        let artifacts = artifacts_of(&spec, &cfg).unwrap();
        let install = render_install_section(&spec, &artifacts, true, true).unwrap();
        insta::assert_snapshot!("install_release_artifacts", install);

        // The configuration replaces the release for one architecture and not for the other.
        cfg.artifacts = sample_cfg("s3", true, true).artifacts;
        let script = render_node_bootstrap(&spec, &cfg).unwrap();
        assert!(script.contains("s3://releases.kleya.dev/v0.1/kleyad-arm64"));
        assert!(!script.contains("/kleyad-aarch64-unknown-linux-gnu"));
        assert!(script.contains("/v0.1.0/kleyad-x86_64-unknown-linux-gnu"));
    }

    #[test]
    fn the_binaries_of_a_release_are_complete_and_not_mixed_with_configured_ones() {
        let refused = |caps: &[&str], release: Vec<ReleaseArtifact>, cfg: &AwsProviderConfig| {
            let mut spec = sample_spec(Enrollment::Secret, caps);
            spec.release_artifacts = release;
            render_node_bootstrap(&spec, cfg).unwrap_err().to_string()
        };
        let cfg = AwsProviderConfig::default();
        let caps = &["nodes", "spaces"];
        assert!(refused(caps, Vec::new(), &cfg).contains("no release binaries"));
        for missing in [
            "kleyad",
            "kleya-noded",
            "kleya",
            "kleya-spaced",
            "kleya-enroll-aws",
        ] {
            let mut release = release_artifacts();
            release.retain(|a| a.binary != missing || a.target != ArtifactTarget::X86_64);
            assert!(refused(caps, release, &cfg).contains(missing), "{missing}");
        }
        // A configured architecture does not take a missing binary from the release.
        let no_spaces = sample_cfg("https", true, false);
        assert!(refused(caps, release_artifacts(), &no_spaces).contains("kleya-spaced"));
        // A URL is still checked before it is written into the script.
        let mut release = release_artifacts();
        release[0].url.push('\'');
        assert!(refused(caps, release, &cfg).contains("disallowed characters"));
    }

    #[test]
    fn first_boot_seeded_binding_json_parses_as_valid_host_binding() {
        for (enrollment, delivery_key) in [
            (Enrollment::Fingerprint, None),
            (
                Enrollment::Secret,
                Some("arn:aws:kms:eu-west-1:123456789012:key/1234"),
            ),
        ] {
            let mut doc = serde_json::json!({
                "node_kind": "aws-ec2",
                "provider": "aws",
                "scope": "123456789012/eu-west-1",
                "host_id": "i-0123456789abcdef0",
                "nonce": "b".repeat(64),
                "controller": "c".repeat(64),
                "node_endpoint": null,
                "enrollment": enrollment,
                "state": "pending",
            });
            if let Some(key) = delivery_key {
                doc.as_object_mut()
                    .unwrap()
                    .insert("delivery_key".into(), serde_json::Value::String(key.into()));
            }
            let raw = serde_json::to_vec(&doc).unwrap();
            let parsed: kleya_ipc::HostBinding = serde_json::from_slice(&raw).unwrap();
            parsed.validate().unwrap();
            assert_eq!(parsed.state, kleya_ipc::HostBindingState::Pending);
            assert_eq!(parsed.delivery_key.as_deref(), delivery_key);
        }
    }
}
