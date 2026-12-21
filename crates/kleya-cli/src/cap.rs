//! `kleya daemon` and `kleya cap` command implementations.

use crate::{
    bindings::{read_bounded_file, BindingStore},
    bus::{
        find_trusted_kleyad, resolve_bin_dir, resolve_runtime_paths, stop_local_kleyad, DaemonHalt,
        KleyadBus,
    },
    clap_args::{CapCommand, DaemonCommand},
    envelope::{print_json_list, CapabilityStatus},
    update,
};
use kleya_core::{AlpnName, Blake3Digest, CapabilityName, Error, ParsedConfig, Result};
use kleya_ipc::{
    protocol::CAPABILITY_BINARY_BYTES_MAX, verify_trusted_bin_dir, verify_trusted_executable,
    CapabilityDescriptor, CoreErrorCode, CoreFrame, NodeKind, RemoteCoreOptions, RestartMode,
};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Stdio,
};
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
                println!(
                    "running endpoint={} revision={} capabilities={}",
                    info.endpoint_id,
                    info.revision,
                    caps.len()
                );
            } else {
                println!("stopped");
            }
            Ok(0)
        }
        DaemonCommand::Stop => {
            match stop_local_kleyad(&paths, false).await? {
                DaemonHalt::Stopped => println!("stopped local kleyad"),
                DaemonHalt::Absent => println!("local kleyad is not running"),
                DaemonHalt::Busy => {
                    return Err(Error::Io(std::io::Error::other(
                        "local kleyad did not exit within 5 seconds",
                    )));
                }
            }
            Ok(0)
        }
        DaemonCommand::Fingerprint => {
            if let Some(mut bus) = KleyadBus::connect_existing(&paths).await? {
                let info = bus.host_info().await?;
                println!("{}", info.fingerprint);
                return Ok(0);
            }
            let bin_dir = resolve_bin_dir(cfg)?;
            let kleyad = find_trusted_kleyad(&bin_dir)?;
            let out = Command::new(&kleyad)
                .arg("fingerprint")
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
            let text = String::from_utf8(out.stdout)
                .map_err(|_| Error::Io(std::io::Error::other("non-UTF-8 kleyad fingerprint")))?;
            print!("{text}");
            Ok(0)
        }
    }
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
                list_remote_capabilities(cfg, handle).await?
            } else {
                list_local_capabilities(cfg).await?
            };
            if json {
                print_json_list(&items)?;
            } else {
                for item in items {
                    println!(
                        "{}\tinstalled={}\tenabled={}\trunning={}\talpn={}\trevision={}",
                        item.capability,
                        item.installed,
                        item.enabled,
                        item.running,
                        item.alpn.as_ref().map_or("-", AlpnName::as_str),
                        item.revision.as_deref().unwrap_or("-"),
                    );
                }
            }
            Ok(0)
        }
        CapCommand::Enable { capability, node } => {
            let cap = CapabilityName::new(capability)?;
            if let Some(handle) = node.as_deref() {
                enable_remote_capability(cfg, handle, &cap, cancel).await?;
                println!("enabled capability '{cap}' on {handle}");
            } else {
                let path = install_local_capability(cfg, &cap, cancel).await?;
                println!("enabled capability '{cap}' ({})", path.display());
            }
            Ok(0)
        }
        CapCommand::Disable {
            capability,
            node,
            force,
        } => {
            let cap = CapabilityName::new(capability)?;
            if let Some(handle) = node.as_deref() {
                disable_remote_capability(cfg, handle, &cap).await?;
                println!("disabled capability '{cap}' on {handle}");
            } else {
                disable_local_capability(&cap, force).await?;
                println!("disabled capability '{cap}' locally");
            }
            Ok(0)
        }
        CapCommand::Update { capability, node } => {
            let targets: Vec<CapabilityName> = match capability {
                Some(raw) => vec![CapabilityName::new(raw)?],
                None => cfg.enabled_capabilities.clone(),
            };
            for cap in targets {
                if let Some(handle) = node.as_deref() {
                    enable_remote_capability(cfg, handle, &cap, cancel).await?;
                    println!("updated capability '{cap}' on {handle}");
                } else {
                    let path = install_local_capability(cfg, &cap, cancel).await?;
                    println!("updated capability '{cap}' ({})", path.display());
                }
            }
            Ok(0)
        }
    }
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
        let bin_name = capability_binary_name(&cap);
        let candidate = bin_dir.join(&bin_name);
        let verified = if bin_dir.exists() && candidate.exists() {
            verify_trusted_bin_dir(&bin_dir)
                .and_then(|()| verify_trusted_executable(&bin_dir, &bin_name))
                .ok()
        } else {
            None
        };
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
    let store = BindingStore::open_default()?;
    let binding = store
        .resolve(handle)?
        .ok_or_else(|| Error::InstanceNotFound {
            name: handle.to_owned(),
            region: "local-bindings".into(),
        })?;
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

async fn install_local_capability(
    cfg: &ParsedConfig,
    cap: &CapabilityName,
    cancel: &CancellationToken,
) -> Result<PathBuf> {
    let bin_dir = resolve_bin_dir(cfg)?;
    let bin_name = capability_binary_name(cap);
    let dest = bin_dir.join(&bin_name);
    if dest.exists() {
        verify_trusted_bin_dir(&bin_dir)?;
        return verify_trusted_executable(&bin_dir, &bin_name);
    }
    update::install_named_binary(&bin_name, &bin_dir, cancel).await
}

/// Check whether an executable payload matches the target Node OS (`ELF` for Linux,
/// `Mach-O` for macOS, or `#!` interpreter scripts in cross-platform tests).
#[must_use]
pub(crate) fn binary_matches_node_kind(bytes: &[u8], kind: NodeKind) -> bool {
    if bytes.starts_with(b"#!") {
        return true;
    }
    match kind {
        NodeKind::AwsEc2 | NodeKind::BareMetal | NodeKind::Container => {
            bytes.starts_with(b"\x7fELF")
        }
        NodeKind::Macos => {
            bytes.starts_with(&[0xCF, 0xFA, 0xED, 0xFE])
                || bytes.starts_with(&[0xFE, 0xED, 0xFA, 0xCF])
                || bytes.starts_with(&[0xCA, 0xFE, 0xBA, 0xBE])
        }
    }
}

async fn enable_remote_capability(
    cfg: &ParsedConfig,
    handle: &str,
    cap: &CapabilityName,
    cancel: &CancellationToken,
) -> Result<()> {
    let store = BindingStore::open_default()?;
    let mut binding = store
        .resolve(handle)?
        .ok_or_else(|| Error::InstanceNotFound {
            name: handle.to_owned(),
            region: "local-bindings".into(),
        })?;
    let paths = resolve_runtime_paths()?;
    let mut bus = KleyadBus::connect_or_start(cfg, &paths).await?;

    // Push the local capability binary only when it is verified and matches the target Node OS.
    let bin_dir = resolve_bin_dir(cfg)?;
    let bin_name = capability_binary_name(cap);
    let local_bin = bin_dir.join(&bin_name);
    let max_bin = usize::try_from(CAPABILITY_BINARY_BYTES_MAX).unwrap_or(usize::MAX);
    if local_bin.exists() {
        if let Ok(verified_path) = verify_trusted_executable(&bin_dir, &bin_name) {
            let bytes = read_bounded_file(&verified_path, max_bin)?;
            if !bytes.is_empty() && binary_matches_node_kind(&bytes, binding.node_kind) {
                let digest = Blake3Digest::from_bytes(blake3::hash(&bytes).as_bytes());
                let restart_mode = if cap.as_str() == "spaces" {
                    RestartMode::StageOnly
                } else {
                    RestartMode::RestartUnit
                };
                let install_frame = CoreFrame::InstallCapability {
                    capability: cap.clone(),
                    size: bytes.len() as u64,
                    blake3: digest,
                    revision: crate::bus::LOCAL_REVISION.to_owned(),
                    restart_mode,
                };
                let opts = RemoteCoreOptions {
                    install_binary_path: Some(verified_path.display().to_string()),
                    ..RemoteCoreOptions::default()
                };
                let fut = bus.remote_core_with_options(binding.clone(), install_frame, opts);
                let (updated, reply) = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(Error::UserAborted),
                    res = fut => res?,
                };
                if let Some(b) = updated {
                    if b != binding {
                        store.save(&b, None)?;
                        binding = b;
                    }
                }
                if let CoreFrame::Error { code, reason } = reply {
                    return Err(map_core_error(code, &reason));
                }
            }
        }
    }

    let enable_frame = CoreFrame::EnableCapability {
        capability: cap.clone(),
        instance: "default".into(),
    };
    let (updated, reply) = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::UserAborted),
        res = bus.remote_core_with_options(
            binding.clone(),
            enable_frame,
            RemoteCoreOptions::default(),
        ) => res?,
    };
    if let Some(b) = updated {
        if b != binding {
            store.save(&b, None)?;
        }
    }
    match reply {
        CoreFrame::Ok => Ok(()),
        CoreFrame::Error { code, reason } => Err(map_core_error(code, &reason)),
        _ => Err(Error::Io(std::io::Error::other(
            "unexpected CoreFrame reply to EnableCapability",
        ))),
    }
}

async fn disable_local_capability(cap: &CapabilityName, force: bool) -> Result<()> {
    let paths = resolve_runtime_paths()?;
    let Some(mut bus) = KleyadBus::connect_existing(&paths).await? else {
        return Ok(());
    };
    let active = bus.list_capabilities().await?;
    for desc in active.into_iter().filter(|d| d.capability == *cap) {
        if cap.as_str() == "spaces" {
            let req = space_core::model::SpaceIpcRequest::Unmount {
                ipc_version: space_core::limits::IPC_VERSION_V1,
                force,
                offline: false,
            };
            let _ = crate::bus::send_unix_ipc::<_, space_core::model::SpaceIpcResponse>(
                Path::new(&desc.control_socket),
                &req,
            )
            .await;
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
    let store = BindingStore::open_default()?;
    let binding = store
        .resolve(handle)?
        .ok_or_else(|| Error::InstanceNotFound {
            name: handle.to_owned(),
            region: "local-bindings".into(),
        })?;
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
            region: "remote-kleyad".into(),
        },
        CoreErrorCode::Io => Error::Io(std::io::Error::other(format!("remote kleyad: {reason}"))),
    }
}
