//! `kleya daemon` and `kleya cap` command implementations.

use crate::{
    bindings::BindingStore,
    bus::{
        find_trusted_kleyad, resolve_bin_dir, resolve_runtime_paths, stop_local_kleyad, DaemonHalt,
        KleyadBus,
    },
    clap_args::{CapCommand, DaemonCommand},
    envelope::{print_json_list, CapabilityStatus},
    interrupt::{told_apart, wait_or_cancel},
    node_update::Payload,
    output, update,
};
use kleya_core::{AlpnName, Blake3Digest, CapabilityName, Error, ParsedConfig, Result};
use kleya_ipc::{
    is_system_runtime_dir, verify_trusted_executable, CapabilityDescriptor, CoreErrorCode,
    CoreFrame, HostBinding, NodeKind, RemoteCoreOptions, RestartMode,
};
use std::{collections::BTreeMap, path::Path, process::Stdio};
use tokio::process::Command;
use tokio_util::sync::CancellationToken;

/// Known first-party Tier 1 capability names.
const KNOWN_CAPABILITIES: [&str; 2] = ["nodes", "spaces"];

/// Map a capability name to its first-party daemon binary name (`kleya-noded`, `kleya-spaced`).
#[must_use]
pub fn capability_binary_name(cap: &CapabilityName) -> String {
    match cap.as_str() {
        "nodes" => "kleya-noded".into(),
        "spaces" => "kleya-spaced".into(),
        other => format!("kleya-{other}d"),
    }
}

/// Dispatch `kleya daemon [status | stop | fingerprint]`.
pub async fn run_daemon(
    action: DaemonCommand,
    cfg: &ParsedConfig,
    _cancel: &CancellationToken,
) -> Result<i32> {
    let paths = resolve_runtime_paths()?;
    match action {
        DaemonCommand::Status => {
            if let Some(mut bus) = KleyadBus::connect_existing(&paths).await? {
                let info = bus.host_info().await?;
                let caps = bus.list_capabilities().await?;
                output::line(format_args!(
                    "running endpoint={} revision={} capabilities={}",
                    info.endpoint_id,
                    info.revision,
                    caps.len()
                ))?;
            } else {
                output::line("stopped")?;
            }
            Ok(0)
        }
        DaemonCommand::Stop => {
            match stop_local_kleyad(&paths, false).await? {
                DaemonHalt::Stopped => output::line("stopped local kleyad")?,
                DaemonHalt::Absent => output::line("local kleyad is not running")?,
                DaemonHalt::Busy => {
                    return Err(Error::Io(std::io::Error::other(
                        "local kleyad did not exit within 5 seconds",
                    )));
                }
                DaemonHalt::Service => {
                    return Err(Error::ConfigInvalid {
                        reason:
                            "kleyad is a service of this Node, and nobody could reach the Node \
                                 without it; to restart it, run: sudo systemctl restart kleyad"
                                .into(),
                    });
                }
            }
            Ok(0)
        }
        DaemonCommand::Fingerprint => {
            if let Some(mut bus) = KleyadBus::connect_existing(&paths).await? {
                let info = bus.host_info().await?;
                output::line(info.fingerprint)?;
                return Ok(0);
            }
            let bin_dir = resolve_bin_dir(cfg)?;
            let kleyad = find_trusted_kleyad(&bin_dir)?;
            let out = Command::new(&kleyad)
                .args(fingerprint_args(&paths.runtime_dir))
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .output()
                .await?;
            if !out.status.success() {
                return Err(Error::Io(std::io::Error::other(
                    "kleyad fingerprint exited unsuccessfully",
                )));
            }
            output::line(parse_fingerprint(&out.stdout)?)?;
            Ok(0)
        }
    }
}

/// Arguments with which `kleyad` prints the fingerprint of the daemon that uses `runtime_dir`.
fn fingerprint_args(runtime_dir: &Path) -> Vec<&'static str> {
    let mut args = vec!["fingerprint"];
    if is_system_runtime_dir(runtime_dir) {
        args.push("--system-node");
    }
    args
}

/// The digest that `kleyad fingerprint` prints. The operator compares it by eye, so nothing else
/// is shown in its place.
fn parse_fingerprint(stdout: &[u8]) -> Result<Blake3Digest> {
    std::str::from_utf8(stdout)
        .ok()
        .and_then(|text| Blake3Digest::new(text.strip_suffix('\n').unwrap_or(text)).ok())
        .ok_or_else(|| {
            Error::Io(std::io::Error::other(
                "kleyad fingerprint did not print a fingerprint",
            ))
        })
}

/// Dispatch `kleya cap [list | enable | disable | update] [--node HANDLE]`.
pub async fn run_cap(
    action: CapCommand,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    match action {
        CapCommand::List { node, json } => {
            let items = if let Some(handle) = node.as_deref() {
                let listed = list_remote_capabilities(cfg, handle);
                wait_or_cancel(handle, cancel, listed).await?
            } else {
                list_local_capabilities(cfg).await?
            };
            if json {
                print_json_list(&items)?;
            } else {
                for item in items {
                    let alpn = item.alpn.as_ref().map_or("-", AlpnName::as_str);
                    let revision = item.revision.as_deref().unwrap_or("-");
                    output::row(&[
                        &item.capability,
                        &format_args!("installed={}", item.installed),
                        &format_args!("enabled={}", item.enabled),
                        &format_args!("running={}", item.running),
                        &format_args!("alpn={alpn}"),
                        &format_args!("revision={revision}"),
                    ])?;
                }
            }
            Ok(0)
        }
        CapCommand::Enable { capability, node } => {
            enable_capability(cfg, capability, node.as_deref(), cancel).await?;
            Ok(0)
        }
        CapCommand::Disable {
            capability,
            node,
            force,
        } => {
            let cap = CapabilityName::new(capability)?;
            if let Some(handle) = node.as_deref() {
                let disabled = disable_remote_capability(cfg, handle, &cap);
                let disabled = wait_or_cancel(handle, cancel, disabled).await;
                if matches!(disabled, Err(Error::NodeWaitCancelled { .. })) {
                    output::hint(format_args!(
                        "interrupted; if {handle} has the request, it still disables '{cap}'"
                    ));
                }
                disabled?;
                output::line(format_args!("disabled capability '{cap}' on {handle}"))?;
            } else {
                let disabled = disable_local_capability(&cap, force, cancel).await;
                disabled.map_err(|err| told_apart(err, &format!("capability '{cap}'"), cancel))?;
                output::line(format_args!("disabled capability '{cap}' locally"))?;
            }
            Ok(0)
        }
        CapCommand::Update { capability, node } => {
            let targets = update_targets(cfg, capability)?;
            if let Some(handle) = node.as_deref() {
                update_remote_capabilities(cfg, handle, &targets, cancel).await?;
            } else {
                update_local_capabilities(cfg, &targets, cancel).await?;
            }
            Ok(0)
        }
    }
}

async fn update_local_capabilities(
    cfg: &ParsedConfig,
    caps: &[CapabilityName],
    cancel: &CancellationToken,
) -> Result<()> {
    let bin_dir = resolve_bin_dir(cfg)?;
    // Every one is updated, whether or not anybody reads this.
    let mut shown = Ok(());
    for cap in caps {
        let name = capability_binary_name(cap);
        let done = update::update_binary(&name, &bin_dir, cancel).await?;
        let path = bin_dir.join(name);
        shown = shown.and(output::line(format_args!(
            "capability '{cap}': {done} ({})",
            path.display()
        )));
    }
    shown
}

/// Enable a capability on the Node `node` names, or on this host.
async fn enable_capability(
    cfg: &ParsedConfig,
    capability: String,
    node: Option<&str>,
    cancel: &CancellationToken,
) -> Result<()> {
    let cap = CapabilityName::new(capability)?;
    let name = local_binary_name(&cap)?;
    if let Some(handle) = node {
        enable_remote_capability(cfg, handle, &cap, cancel).await?;
        output::line(format_args!("enabled capability '{cap}' on {handle}"))?;
    } else {
        let bin_dir = resolve_bin_dir(cfg)?;
        let done = update::enable_binary(&name, &bin_dir, cancel).await?;
        let path = bin_dir.join(name);
        output::line(format_args!(
            "enabled capability '{cap}': {done} ({})",
            path.display()
        ))?;
    }
    Ok(())
}

/// Whether Kleya releases contain the daemon of this capability.
fn is_first_party(cap: &CapabilityName) -> bool {
    KNOWN_CAPABILITIES.contains(&cap.as_str())
}

/// The name of the capability's daemon. A capability Kleya does not know may
/// not take the name of a release binary, as `node` would that of `nodes`.
fn local_binary_name(cap: &CapabilityName) -> Result<String> {
    let name = capability_binary_name(cap);
    if !is_first_party(cap) && update::release::published(&name).is_some() {
        return Err(Error::ConfigInvalid {
            reason: format!("there is no capability '{cap}': {name} belongs to another one"),
        });
    }
    Ok(name)
}

/// The capabilities to update: the one named, which must be one Kleya
/// publishes, or every enabled one. A third-party one among those is skipped.
fn update_targets(cfg: &ParsedConfig, named: Option<String>) -> Result<Vec<CapabilityName>> {
    if let Some(raw) = named {
        let cap = CapabilityName::new(raw)?;
        if !is_first_party(&cap) {
            return Err(Error::ConfigInvalid {
                reason: format!(
                    "Kleya does not publish capability '{cap}', so it cannot update it"
                ),
            });
        }
        return Ok(vec![cap]);
    }
    let (ours, others): (Vec<_>, Vec<_>) = cfg
        .enabled_capabilities
        .iter()
        .cloned()
        .partition(is_first_party);
    for cap in others {
        output::hint(format_args!(
            "skipped capability '{cap}': Kleya does not publish it"
        ));
    }
    if ours.is_empty() {
        output::hint("no enabled capability is one Kleya publishes");
    }
    Ok(ours)
}

/// Build local `CapabilityStatus` inventory by merging `kleyad` registrations and `bin_dir`.
pub async fn list_local_capabilities(cfg: &ParsedConfig) -> Result<Vec<CapabilityStatus>> {
    let bin_dir = resolve_bin_dir(cfg)?;
    let paths = resolve_runtime_paths()?;
    let active: Vec<CapabilityDescriptor> =
        if let Some(mut bus) = KleyadBus::connect_existing(&paths).await? {
            bus.list_capabilities().await?
        } else {
            Vec::new()
        };

    let mut by_cap: BTreeMap<CapabilityName, Option<CapabilityDescriptor>> = BTreeMap::new();
    for known in KNOWN_CAPABILITIES {
        by_cap.insert(CapabilityName::new(known)?, None);
    }
    for cap in &cfg.enabled_capabilities {
        by_cap.entry(cap.clone()).or_insert(None);
    }
    for desc in active {
        by_cap.insert(desc.capability.clone(), Some(desc));
    }

    let mut out = Vec::with_capacity(by_cap.len());
    for (cap, running_desc) in by_cap {
        // One that has the name of another capability's binary is not installed.
        let verified = local_binary_name(&cap)
            .and_then(|name| verify_trusted_executable(&bin_dir, &name))
            .ok();
        let enabled = cfg.enabled_capabilities.contains(&cap) || running_desc.is_some();
        out.push(CapabilityStatus {
            capability: cap,
            installed: verified.is_some(),
            enabled,
            running: running_desc.is_some(),
            binary_path: verified.map(|p| p.display().to_string()),
            revision: running_desc.as_ref().map(|d| d.revision.clone()),
            alpn: running_desc.as_ref().map(|d| d.alpn.clone()),
            control_socket: running_desc.map(|d| d.control_socket),
        });
    }
    Ok(out)
}

async fn list_remote_capabilities(
    cfg: &ParsedConfig,
    handle: &str,
) -> Result<Vec<CapabilityStatus>> {
    let binding = BindingStore::open_default()?.resolve_trusted(handle)?;
    let paths = resolve_runtime_paths()?;
    let mut bus = KleyadBus::connect_or_start(cfg, &paths).await?;
    let reply = bus
        .remote_core(binding, CoreFrame::ListCapabilities)
        .await?;
    match reply {
        CoreFrame::Capabilities { capabilities } => Ok(capabilities
            .into_iter()
            .map(|d| CapabilityStatus {
                capability: d.capability,
                installed: true,
                enabled: true,
                running: true,
                binary_path: None,
                revision: Some(d.revision),
                alpn: Some(d.alpn),
                control_socket: Some(d.control_socket),
            })
            .collect()),
        CoreFrame::Error { code, reason } => Err(map_core_error(code, &reason)),
        _ => Err(Error::Io(std::io::Error::other(
            "unexpected CoreFrame reply to ListCapabilities",
        ))),
    }
}

/// Check whether an executable payload matches the target Node OS (`ELF` for Linux,
/// `Mach-O` for macOS, or `#!` interpreter scripts in cross-platform tests).
#[must_use]
pub(crate) fn binary_matches_node_kind(bytes: &[u8], kind: NodeKind) -> bool {
    if bytes.starts_with(b"#!") {
        return true;
    }
    match kind {
        NodeKind::AwsEc2
        | NodeKind::AwsFargate
        | NodeKind::AwsMicrovm
        | NodeKind::BareMetal
        | NodeKind::Container => bytes.starts_with(b"\x7fELF"),
        NodeKind::Macos => {
            bytes.starts_with(&[0xCF, 0xFA, 0xED, 0xFE])
                || bytes.starts_with(&[0xFE, 0xED, 0xFA, 0xCF])
                || bytes.starts_with(&[0xCA, 0xFE, 0xBA, 0xBE])
        }
    }
}

/// The trusted binary of `cap` in `bin_dir`, checked for a Node of this kind,
/// or why it cannot be pushed.
fn local_push(
    bin_dir: &Path,
    cap: &CapabilityName,
    kind: NodeKind,
) -> std::result::Result<Payload, String> {
    let name = capability_binary_name(cap);
    Payload::installed(bin_dir, &name, kind)
        .map_err(|reason| format!("cannot push '{}': {reason}", bin_dir.join(&name).display()))
}

/// Enable a capability on a Node, after pushing the local binary if there is
/// one the Node can run. If there is none, say so on stderr.
async fn enable_remote_capability(
    cfg: &ParsedConfig,
    handle: &str,
    cap: &CapabilityName,
    cancel: &CancellationToken,
) -> Result<()> {
    let store = BindingStore::open_default()?;
    let mut binding = store.resolve_trusted(handle)?;
    let push = local_push(&resolve_bin_dir(cfg)?, cap, binding.node_kind);
    if let Err(reason) = &push {
        output::hint(format_args!("no binary was pushed to {handle}: {reason}"));
    }
    let mut bus = KleyadBus::connect_or_start(cfg, &resolve_runtime_paths()?).await?;
    push_and_enable(&mut bus, &store, &mut binding, cap, push.ok(), cancel).await
}

/// Push the local binary of every capability to a Node and enable it. Nothing
/// is sent unless there is a binary the Node can run for each of them.
async fn update_remote_capabilities(
    cfg: &ParsedConfig,
    handle: &str,
    caps: &[CapabilityName],
    cancel: &CancellationToken,
) -> Result<()> {
    let store = BindingStore::open_default()?;
    let mut binding = store.resolve_trusted(handle)?;
    let bin_dir = resolve_bin_dir(cfg)?;
    let mut ready = Vec::with_capacity(caps.len());
    for cap in caps {
        let push = local_push(&bin_dir, cap, binding.node_kind).map_err(|reason| {
            Error::ConfigInvalid {
                reason: format!("nothing was sent to {handle}: {reason}"),
            }
        })?;
        ready.push((cap, push));
    }
    if ready.is_empty() {
        return Ok(());
    }
    let mut bus = KleyadBus::connect_or_start(cfg, &resolve_runtime_paths()?).await?;
    // Every one is updated, whether or not anybody reads this.
    let mut shown = Ok(());
    for (cap, push) in ready {
        push_and_enable(&mut bus, &store, &mut binding, cap, Some(push), cancel).await?;
        let line = format!("updated capability '{cap}' on {handle}");
        shown = shown.and(output::line(line));
    }
    shown
}

async fn push_and_enable(
    bus: &mut KleyadBus,
    store: &BindingStore,
    binding: &mut HostBinding,
    cap: &CapabilityName,
    push: Option<Payload>,
    cancel: &CancellationToken,
) -> Result<()> {
    if let Some(push) = push {
        let install = CoreFrame::InstallCapability {
            capability: cap.clone(),
            size: push.size,
            blake3: push.blake3,
            revision: crate::bus::LOCAL_REVISION.to_owned(),
            restart_mode: if cap.as_str() == "spaces" {
                RestartMode::StageOnly
            } else {
                RestartMode::RestartUnit
            },
        };
        let options = RemoteCoreOptions {
            install_binary_path: Some(push.path.display().to_string()),
            ..RemoteCoreOptions::default()
        };
        remote_change(bus, store, binding, install, options, cancel).await?;
    }
    let enable = CoreFrame::EnableCapability {
        capability: cap.clone(),
        instance: "default".into(),
    };
    let options = RemoteCoreOptions::default();
    remote_change(bus, store, binding, enable, options, cancel).await
}

/// Send one frame that changes a Node, and keep the binding if it changed.
async fn remote_change(
    bus: &mut KleyadBus,
    store: &BindingStore,
    binding: &mut HostBinding,
    frame: CoreFrame,
    options: RemoteCoreOptions,
    cancel: &CancellationToken,
) -> Result<()> {
    let (updated, reply) = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::UserAborted),
        res = bus.remote_core_with_options(binding.clone(), frame, options) => res?,
    };
    if let Some(updated) = updated.filter(|updated| updated != binding) {
        store.save(&updated, None)?;
        *binding = updated;
    }
    match reply {
        CoreFrame::Ok => Ok(()),
        CoreFrame::Error { code, reason } => Err(map_core_error(code, &reason)),
        _ => Err(Error::Io(std::io::Error::other(
            "unexpected CoreFrame reply to a capability change",
        ))),
    }
}

async fn disable_local_capability(
    cap: &CapabilityName,
    force: bool,
    cancel: &CancellationToken,
) -> Result<()> {
    let paths = resolve_runtime_paths()?;
    let Some(mut bus) = KleyadBus::connect_existing(&paths).await? else {
        return Ok(());
    };
    let active = bus.list_capabilities().await?;
    for desc in active.into_iter().filter(|d| d.capability == *cap) {
        if cap.as_str() == "spaces" {
            // A Space that is still mounted has to stay registered.
            let socket = Path::new(&desc.control_socket);
            crate::space::unmount_at(socket, &desc.instance, force, cancel).await?;
        }
        let _ = bus
            .request(&kleya_ipc::BusRequest::UnregisterCapability {
                capability: cap.clone(),
                instance: desc.instance,
            })
            .await;
    }
    Ok(())
}

async fn disable_remote_capability(
    cfg: &ParsedConfig,
    handle: &str,
    cap: &CapabilityName,
) -> Result<()> {
    let binding = BindingStore::open_default()?.resolve_trusted(handle)?;
    let paths = resolve_runtime_paths()?;
    let mut bus = KleyadBus::connect_or_start(cfg, &paths).await?;
    let reply = bus
        .remote_core(
            binding,
            CoreFrame::DisableCapability {
                capability: cap.clone(),
                instance: "default".into(),
            },
        )
        .await?;
    match reply {
        CoreFrame::Ok => Ok(()),
        CoreFrame::Error { code, reason } => Err(map_core_error(code, &reason)),
        _ => Err(Error::Io(std::io::Error::other(
            "unexpected CoreFrame reply to DisableCapability",
        ))),
    }
}

/// Where something is missing that the `kleyad` of a Node does not know.
pub(crate) const REMOTE_KLEYAD: &str = "remote-kleyad";
/// How the error begins with which the `kleyad` of a Node says that it could not do something.
pub(crate) const REMOTE_FAILURE: &str = "remote kleyad: ";

pub(crate) fn map_core_error(code: CoreErrorCode, reason: &str) -> Error {
    match code {
        CoreErrorCode::Invalid => Error::ConfigInvalid {
            reason: reason.to_owned(),
        },
        CoreErrorCode::Unauthorized => Error::ConfigInvalid {
            reason: format!("remote kleyad unauthorized: {reason}"),
        },
        CoreErrorCode::NotFound => Error::InstanceNotFound {
            name: reason.to_owned(),
            region: REMOTE_KLEYAD.into(),
        },
        CoreErrorCode::Io => Error::Io(std::io::Error::other(format!("{REMOTE_FAILURE}{reason}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fingerprint_is_that_of_the_daemon_which_uses_the_directory() {
        let node = fingerprint_args(Path::new("/run/kleya"));
        assert_eq!(node, ["fingerprint", "--system-node"]);
        assert_eq!(fingerprint_args(Path::new("/tmp/run")), ["fingerprint"]);
    }
}
