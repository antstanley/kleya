//! Nodes capability commands (`kleya launch|list|connect|terminate` and `kleya node ...`)
//! over `node-provider/v1` stdio plugins and `kleyad.sock` bridged streams (zero `iroh`).

use crate::{
    bindings::{can_be_of, read_bounded_file, refuse_revoked, BindingStore},
    bus::{
        direct_addrs_from_env, invalid_reply, is_invalid_reply, read_next_frame_from,
        resolve_bin_dir, resolve_runtime_paths, KleyadBus, LOCAL_REVISION,
    },
    cap::map_core_error,
    clap_args::{
        Cli, ConnectArgs, EnrollmentArg, LaunchArgs, LeaseModeArg, ListArgs, Market, NodeCommand,
        NodeKindArg, ProviderCommand,
    },
    envelope::{print_json_list, ProviderPluginStatus},
    node_revoke,
    node_update::{self, UpdateFiles},
    output,
    plugin::{
        build_provider_config, discover_node_providers, resolve_active_provider,
        resolve_node_provider_binary, NodeProviderClient,
    },
    space::{self, AttachOptions, Scope},
    update,
};
use async_compression::{
    tokio::{bufread::ZstdDecoder, write::ZstdEncoder},
    zstd::DParameter,
    Level,
};
use aws_lc_rs::rand::{SecureRandom as _, SystemRandom};
use kleya_core::{
    model::{instance::InstanceId, market::MarketKind},
    remote::{Enrollment, FILE_MAX, FRAME_MAX},
    AlpnName, Blake3Digest, Error, IrohEndpointId, ParsedConfig, PluginName, Result,
};
use kleya_ipc::{
    write_frame, CoreFrame, FrameReader, HostBinding, HostBindingState, NodeKind,
    RemoteCoreOptions, StreamDirection,
};
use nix::sys::termios::{self, SetArg, Termios};
use node_core::{
    AdapterResult, NodeFrame, NodeLaunchSpec, NodeRequest, Payload, ProviderNode, ProviderNodeId,
    RemoteArgv, RemoteJob, RemoteMachine, StreamRole, Sum, TerminalAdapter, TerminalSize,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, IsTerminal as _, Read as _, Seek as _, SeekFrom, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader},
    net::UnixStream,
    process::Command,
};
use tokio_util::sync::CancellationToken;

/// Most Nodes that are named if a name fits several.
const CHOICES_SHOWN_MAX: usize = 8;
const WAIT_RUNNING_TIMEOUT_SECS: u32 = 600;
const BOOTSTRAP_READY_BUDGET: Duration = Duration::from_mins(15);
const BOOTSTRAP_POLL_MIN: Duration = Duration::from_millis(200);
const BOOTSTRAP_POLL_MAX: Duration = Duration::from_secs(2);
const NODE_REVISION_TIMEOUT: Duration = Duration::from_secs(15);
const STREAM_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const COPY_BUF_BYTES: usize = 256 * 1024;
const PIPE_CHUNK_BYTES: usize = 16 * 1024;
const ZSTD_READ_BUF_BYTES: usize = 64 * 1024;
const ZSTD_WINDOW_LOG_MAX: u32 = 23;
const ADAPTER_TIMEOUT: Duration = Duration::from_secs(30);
const MANUAL_NONCE_CONTEXT: &str = "kleya 2026-12-21 manual-enroll nonce v1";

/// Derive the deterministic launch correlation nonce for a manual out-of-band Node enrollment
/// when no prior pending launch record exists in [`BindingStore`].
#[must_use]
pub fn manual_enroll_nonce(controller: &IrohEndpointId, host_id: &str) -> Blake3Digest {
    let mut hasher = blake3::Hasher::new_derive_key(MANUAL_NONCE_CONTEXT);
    for part in [controller.as_str().as_bytes(), host_id.as_bytes()] {
        let len = u32::try_from(part.len()).unwrap_or(u32::MAX);
        hasher.update(&len.to_be_bytes());
        hasher.update(part);
    }
    Blake3Digest::from_bytes(hasher.finalize().as_bytes())
}

/// Dispatch `kleya node provider [list | enable | disable | update]`.
pub async fn run_provider(
    action: ProviderCommand,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let bin_dir = resolve_bin_dir(cfg)?;
    match action {
        ProviderCommand::List { json } => run_provider_list(&bin_dir, json, cancel).await,
        ProviderCommand::Enable { provider } => {
            let slug = PluginName::new(provider)?;
            let bin_name = format!("kleya-node-{slug}");
            let done = update::enable_binary(&bin_name, &bin_dir, cancel).await?;
            let path = kleya_ipc::verify_trusted_executable(&bin_dir, &bin_name)?;
            let mut client = NodeProviderClient::spawn(slug.clone(), &path)?;
            let info = client.describe_provider(cancel).await?;
            let _ = client.shutdown().await;
            output::line(format_args!(
                "enabled compute provider '{slug}': {done} ({} {})",
                info.protocol, info.version
            ))?;
            Ok(0)
        }
        ProviderCommand::Disable { provider } => {
            let slug = PluginName::new(provider)?;
            output::line(format_args!(
                "disabled compute provider '{slug}' (cloud resources are unchanged; \
                 remove {}/kleya-node-{slug} to uninstall)",
                bin_dir.display()
            ))?;
            Ok(0)
        }
        ProviderCommand::Update { provider } => {
            // Every one is updated, whether or not anybody reads this.
            let mut shown = Ok(());
            for bin_name in provider_update_targets(&bin_dir, provider)? {
                let done = update::update_binary(&bin_name, &bin_dir, cancel).await?;
                let path = bin_dir.join(&bin_name);
                shown = shown.and(output::line(format_args!(
                    "compute provider {bin_name}: {done} ({})",
                    path.display()
                )));
            }
            shown.map(|()| 0)
        }
    }
}

/// The provider binaries to update: the one named, or every one in `bin_dir`
/// that Kleya publishes. The third-party ones there are named and skipped.
fn provider_update_targets(bin_dir: &Path, named: Option<String>) -> Result<Vec<String>> {
    const PREFIX: &str = "kleya-node-";
    if let Some(raw) = named {
        return Ok(vec![format!("{PREFIX}{}", PluginName::new(raw)?)]);
    }
    for name in update::plan::third_party_binaries(bin_dir) {
        if name.starts_with(PREFIX) {
            output::hint(format_args!("skipped {name}: Kleya does not publish it"));
        }
    }
    let mut targets = Vec::new();
    for binary in update::release::RELEASE_BINARIES {
        let name = binary.binary;
        if name.starts_with(PREFIX) && update::plan::present(&bin_dir.join(name))? {
            targets.push(name.to_owned());
        }
    }
    if targets.is_empty() {
        output::hint("no compute provider that Kleya publishes is installed");
    }
    Ok(targets)
}

async fn run_provider_list(bin_dir: &Path, json: bool, cancel: &CancellationToken) -> Result<i32> {
    let discovered = discover_node_providers(bin_dir)?;
    let mut statuses = Vec::with_capacity(discovered.len());
    for (plugin, path) in discovered {
        let mut client = NodeProviderClient::spawn(plugin.clone(), &path)?;
        let info = client.describe_provider(cancel).await?;
        let _ = client.shutdown().await;
        statuses.push(ProviderPluginStatus {
            provider: plugin,
            binary_path: path.display().to_string(),
            protocol: info.protocol,
            version: Some(info.version),
            enrollment_modes: info.enrollment_modes,
        });
    }
    if json {
        print_json_list(&statuses)?;
    } else {
        for s in statuses {
            let modes: Vec<&str> = s
                .enrollment_modes
                .iter()
                .map(|m| match m {
                    Enrollment::Secret => "secret",
                    Enrollment::Fingerprint => "fingerprint",
                })
                .collect();
            output::row(&[
                &s.provider,
                &s.version.as_deref().unwrap_or("-"),
                &modes.join(","),
                &s.binary_path,
            ])?;
        }
    }
    Ok(0)
}

/// Dispatch `kleya list [--json]`.
pub async fn run_list(
    args: &ListArgs,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let provider = resolve_active_provider(cli.provider.as_deref(), cfg)?;
    let binary = resolve_node_provider_binary(cfg, &provider)?;
    let pcfg = build_provider_config(
        cfg,
        &provider,
        cli.region.as_deref(),
        cli.profile.as_deref(),
    );
    let mut client = NodeProviderClient::spawn(provider, &binary)?;
    let nodes = client.list(None, pcfg, cancel).await?;
    let _ = client.shutdown().await;
    if args.json {
        print_json_list(&nodes)?;
    } else {
        for n in nodes {
            output::row(&[
                &n.node_id,
                &n.name.as_deref().unwrap_or("-"),
                &format_args!("{:?}", n.state),
                &n.scope,
                &n.summary.as_deref().unwrap_or("-"),
            ])?;
        }
    }
    Ok(0)
}

fn validate_launch_flags(args: &LaunchArgs) -> Result<()> {
    if args.no_wait_bootstrap
        && (args.wait_bootstrap
            || args.connect
            || args.space.is_some()
            || args.machine.is_some()
            || args.remote_job.is_some())
    {
        return Err(Error::ConfigInvalid {
            reason: "--no-wait-bootstrap cannot be combined with --wait-bootstrap, --connect, \
                     --space, --machine, or --remote-job"
                .into(),
        });
    }
    if args.connect
        && !args.dry_run
        && (!io::stdin().is_terminal() || !output::stdout_is_terminal())
    {
        return Err(Error::ConfigInvalid {
            reason: "a local terminal is required for --connect".into(),
        });
    }
    Ok(())
}

/// Dispatch `kleya launch ...` including optional single-pass `--space` attachment.
#[allow(clippy::too_many_lines)]
pub async fn run_launch(
    args: &LaunchArgs,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    validate_launch_flags(args)?;
    let provider = resolve_active_provider(cli.provider.as_deref(), cfg)?;
    let binary = resolve_node_provider_binary(cfg, &provider)?;
    let pcfg = build_provider_config(
        cfg,
        &provider,
        cli.region.as_deref(),
        cli.profile.as_deref(),
    );

    let machine_bytes = match &args.machine {
        Some(path) => {
            let data = read_bounded_file(path, FILE_MAX)?;
            let _ = RemoteMachine::parse(&data)?;
            Some(data)
        }
        None => None,
    };
    let job_bundle = match &args.remote_job {
        Some(path) => Some(load_job_bundle(path)?),
        None => None,
    };
    if let Some(space_name) = args.space.as_deref() {
        space::check_can_run_on_node(space_name)?;
        let _ = space::load_space_config(space_name)?;
        // A wrong name is not to be found only when the Node runs.
        let _ = Scope::to_enter(args.ws.as_deref(), args.shared_write)?;
    }

    let enrollment = match args.enrollment.unwrap_or(EnrollmentArg::Secret) {
        EnrollmentArg::Secret => Enrollment::Secret,
        EnrollmentArg::Fingerprint => Enrollment::Fingerprint,
    };
    let name = args.name.clone().unwrap_or_else(generate_node_name);
    let nonce = random_digest()?;

    let paths = resolve_runtime_paths()?;
    let controller = if args.dry_run {
        if let Some(mut bus) = KleyadBus::connect_existing(&paths).await? {
            bus.host_info().await?.endpoint_id
        } else {
            IrohEndpointId::new("0".repeat(64))?
        }
    } else {
        let mut bus = KleyadBus::connect_or_start(cfg, &paths).await?;
        bus.host_info().await?.endpoint_id
    };

    let mut enabled_capabilities: Vec<String> = cfg
        .enabled_capabilities
        .iter()
        .map(|c| c.as_str().to_owned())
        .collect();
    if args.space.is_some() && !enabled_capabilities.iter().any(|c| c == "spaces") {
        enabled_capabilities.push("spaces".into());
    }

    let mut client = NodeProviderClient::spawn(provider.clone(), &binary)?;
    let delivery_key = if enrollment == Enrollment::Secret {
        let (_scope, key) = client.enrollment_preflight(pcfg.clone(), cancel).await?;
        Some(key)
    } else {
        None
    };

    let spec = NodeLaunchSpec {
        name: name.clone(),
        launch_nonce: nonce.as_str().to_owned(),
        controller: controller.as_str().to_owned(),
        enrollment,
        delivery_key: delivery_key.clone(),
        instance_type: args.instance_type.clone(),
        market: args.market.map(|m| match m {
            Market::Spot => MarketKind::Spot,
            Market::OnDemand => MarketKind::OnDemand,
        }),
        disk_gib: args.disk,
        enabled_capabilities,
        dry_run: args.dry_run,
        provider_config: pcfg.clone(),
    };

    let (dry_run_summary, node_opt) = client.launch(spec, cancel).await?;
    if let Some(summary) = dry_run_summary {
        let _ = client.shutdown().await;
        output::line(&summary)?;
        return Ok(0);
    }
    let launched = node_opt.ok_or_else(|| {
        Error::Io(io::Error::other(
            "compute provider returned neither dry_run_summary nor node",
        ))
    })?;
    output::hint(format_args!(
        "launched: id={} name={} provider={} scope={}",
        launched.node_id,
        launched.name.as_deref().unwrap_or(&name),
        launched.provider,
        launched.scope
    ));

    let pending = HostBinding {
        node_kind: infer_node_kind(&provider),
        provider: provider.clone(),
        scope: launched.scope.clone(),
        host_id: launched.node_id.as_str().to_owned(),
        nonce,
        delivery_key,
        controller,
        node_endpoint: None,
        node_pqc: None,
        pairing_key: None,
        enrollment,
        state: HostBindingState::Pending,
        revoke_acknowledged: false,
    };
    let store = BindingStore::open_default()?;
    store.save(&pending, launched.name.as_deref().or(Some(&name)))?;

    let running = client
        .wait_running(
            launched.node_id.clone(),
            WAIT_RUNNING_TIMEOUT_SECS,
            pcfg.clone(),
            cancel,
        )
        .await?;
    let _ = client.shutdown().await;

    let handle = running
        .name
        .as_deref()
        .unwrap_or_else(|| running.node_id.as_str());
    // The Node is set up whether or not anybody reads this.
    let shown = output::line(format_args!("ready: id={} name={handle}", running.node_id));

    if enrollment == Enrollment::Fingerprint {
        output::hint(
            "fingerprint enrollment pending: obtain the Node's fingerprint out-of-band and run:",
        );
        output::hint(format_args!(
            "  kleya node enroll {handle} --fingerprint <64-HEX>"
        ));
        shown?;
        return Ok(0);
    }
    if args.no_wait_bootstrap {
        shown?;
        output::line(format_args!("connect with: kleya connect {handle}"))?;
        return Ok(0);
    }

    let status = finish_launch_bootstrap(
        args,
        cfg,
        &store,
        pending,
        pcfg,
        handle,
        machine_bytes.as_deref(),
        job_bundle.as_ref(),
        cancel,
    )
    .await?;
    if status == 0 {
        shown?;
    }
    Ok(status)
}

#[allow(clippy::too_many_arguments)]
async fn finish_launch_bootstrap(
    args: &LaunchArgs,
    cfg: &ParsedConfig,
    store: &BindingStore,
    pending: HostBinding,
    pcfg: serde_json::Value,
    handle: &str,
    machine_bytes: Option<&[u8]>,
    job_bundle: Option<&(Vec<u8>, Option<Vec<u8>>)>,
    cancel: &CancellationToken,
) -> Result<i32> {
    let deadline = Instant::now() + BOOTSTRAP_READY_BUDGET;
    let host_id = pending.host_id.clone();
    let binding =
        enroll_and_wait_node_ready(cfg, store, pending, pcfg, Some(handle), deadline, cancel)
            .await
            .map_err(|e| map_launch_wait_cancel(e, &host_id))?;

    if let Some(space_name) = args.space.as_deref() {
        let mode = to_space_lease_mode(args.lease_mode.unwrap_or(LeaseModeArg::Strict));
        let scope = Scope::to_enter(args.ws.as_deref(), args.shared_write)?;
        let mut options = AttachOptions::to_enter(scope, args.site.clone());
        options.lease_mode = Some(mode);
        space::attach_new_node(cfg, space_name, &binding, &options, cancel).await?;
    }
    if let Some(bytes) = machine_bytes {
        run_node_configure(cfg, &binding, bytes, cancel).await?;
    }
    if let Some((job_bytes, script_bytes)) = job_bundle {
        let status =
            run_node_apply(cfg, &binding, job_bytes, script_bytes.as_deref(), cancel).await?;
        if status != 0 {
            return Ok(status);
        }
    }
    if args.connect {
        let Some(space) = args.space.as_deref() else {
            return run_node_shell(cfg, &binding, cancel).await;
        };
        let shell = space::enter::remote_argv(space, args.ws.as_deref(), &[])?;
        return run_node_exec(cfg, &binding, shell, true, cancel).await;
    }
    output::line(format_args!("connect with: kleya connect {handle}"))?;
    Ok(0)
}

fn map_launch_wait_cancel(err: Error, host_id: &str) -> Error {
    match err {
        Error::UserAborted => InstanceId::new(host_id).map_or_else(
            |_| Error::NodeWaitCancelled {
                node: host_id.to_owned(),
            },
            |instance| Error::Cancelled { instance },
        ),
        other => other,
    }
}

async fn enroll_and_wait_node_ready(
    cfg: &ParsedConfig,
    store: &BindingStore,
    mut binding: HostBinding,
    pcfg: serde_json::Value,
    alias: Option<&str>,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<HostBinding> {
    let mut backoff = BOOTSTRAP_POLL_MIN;
    let paths = resolve_runtime_paths()?;
    while binding.state == HostBindingState::Pending {
        if cancel.is_cancelled() {
            return Err(Error::UserAborted);
        }
        if Instant::now() >= deadline {
            return Err(Error::CloudInitFailed {
                status: "timed out waiting for Node kleya/core/1 enrollment".into(),
            });
        }
        let mut bus = KleyadBus::connect_or_start(cfg, &paths).await?;
        let opts = RemoteCoreOptions {
            provider_config: Some(pcfg.clone()),
            ..RemoteCoreOptions::default()
        };
        let fut = bus.remote_core_with_options(binding.clone(), CoreFrame::ListCapabilities, opts);
        let attempt = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(Error::UserAborted),
            res = fut => res,
        };
        match attempt {
            Ok((Some(updated), _)) if updated.state == HostBindingState::Paired => {
                store.save(&updated, alias)?;
                binding = updated;
                break;
            }
            Err(e @ Error::PluginFailed { .. }) => return Err(e),
            _ => {
                sleep_cancellable(backoff, cancel).await?;
                backoff = (backoff * 2).min(BOOTSTRAP_POLL_MAX);
            }
        }
    }

    backoff = BOOTSTRAP_POLL_MIN;
    loop {
        if cancel.is_cancelled() {
            return Err(Error::UserAborted);
        }
        if Instant::now() >= deadline {
            return Err(Error::CloudInitFailed {
                status: "timed out waiting for Node bootstrap readiness".into(),
            });
        }
        match open_verified_node_session(cfg, &binding, cancel).await {
            Ok((mut bus, session_id, _ctrl)) => {
                let _ = bus.close_session(&session_id).await;
                return Ok(binding);
            }
            Err(Error::UserAborted) => return Err(Error::UserAborted),
            Err(_) => {
                sleep_cancellable(backoff, cancel).await?;
                backoff = (backoff * 2).min(BOOTSTRAP_POLL_MAX);
            }
        }
    }
}

async fn sleep_cancellable(duration: Duration, cancel: &CancellationToken) -> Result<()> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Error::UserAborted),
        () = tokio::time::sleep(duration) => Ok(()),
    }
}

/// Dispatch `kleya connect HANDLE`.
pub async fn run_connect(
    args: &ConnectArgs,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let binding = resolve_binding_for_handle(&args.handle, cli, cfg, cancel).await?;
    run_node_shell(cfg, &binding, cancel).await
}

/// Dispatch `kleya node <subcommand>`.
#[allow(clippy::too_many_lines)]
pub async fn run_node(
    action: NodeCommand,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    match action {
        NodeCommand::Provider { action } => run_provider(action, cfg, cancel).await,
        NodeCommand::Enroll {
            handle,
            fingerprint,
            endpoint,
            node_kind,
        } => {
            run_node_enroll(
                cfg,
                &handle,
                &fingerprint,
                endpoint.as_deref(),
                node_kind,
                cancel,
            )
            .await
        }
        NodeCommand::Configure { handle, file } => {
            let bytes = read_bounded_file(&file, FILE_MAX)?;
            let _ = RemoteMachine::parse(&bytes)?;
            let binding = resolve_binding_for_handle(&handle, cli, cfg, cancel).await?;
            run_node_configure(cfg, &binding, &bytes, cancel).await?;
            output::line(format_args!("configured {handle}"))?;
            Ok(0)
        }
        NodeCommand::Apply { handle, file } => {
            let (job_bytes, script_bytes) = load_job_bundle(&file)?;
            let binding = resolve_binding_for_handle(&handle, cli, cfg, cancel).await?;
            run_node_apply(cfg, &binding, &job_bytes, script_bytes.as_deref(), cancel).await
        }
        NodeCommand::Exec { handle, argv } => {
            let argv = RemoteArgv::new(argv)?;
            let binding = resolve_binding_for_handle(&handle, cli, cfg, cancel).await?;
            run_node_exec(cfg, &binding, argv, false, cancel).await
        }
        NodeCommand::Harness {
            handle,
            pty,
            space: space_opt,
            ws,
            shared_write,
            site,
            argv,
        } => {
            let argv = match space_opt.as_deref() {
                Some(space) => space::enter::remote_argv(space, ws.as_deref(), &argv)?,
                None => RemoteArgv::new(argv)?,
            };
            let binding = resolve_binding_for_handle(&handle, cli, cfg, cancel).await?;
            if let Some(space_name) = space_opt.as_deref() {
                let scope = Scope::to_enter(ws.as_deref(), shared_write)?;
                let options = AttachOptions::to_enter(scope, site);
                let node = (handle.as_str(), &binding);
                space::enter_on_node(cfg, space_name, node, &options, cancel).await?;
            }
            run_node_exec(cfg, &binding, argv, pty, cancel).await
        }
        NodeCommand::Terminal {
            handle,
            local_adapter,
            argv,
        } => {
            let argv = RemoteArgv::new(argv)?;
            let binding = resolve_binding_for_handle(&handle, cli, cfg, cancel).await?;
            if let Some(adapter_path) = local_adapter {
                run_local_terminal_adapter(&adapter_path, &binding, &argv).await
            } else {
                run_remote_terminal(cfg, &binding, argv, cancel).await
            }
        }
        NodeCommand::Copy {
            handle,
            source,
            dest,
            force,
            resume,
        } => {
            let binding = resolve_binding_for_handle(&handle, cli, cfg, cancel).await?;
            run_node_copy(cfg, &binding, &source, &dest, force, resume, cancel).await
        }
        NodeCommand::Update {
            handle,
            core_binary,
            binary,
        } => {
            let binding = resolve_binding_for_handle(&handle, cli, cfg, cancel).await?;
            let files = UpdateFiles {
                kleyad: core_binary.as_deref(),
                noded: binary.as_deref(),
            };
            node_update::run(cfg, &binding, files, cancel).await
        }
        NodeCommand::Revoke {
            handle,
            spaces,
            json,
        } => {
            let binding = resolve_known_binding(&handle, cli, cfg, cancel).await?;
            node_revoke::run(cfg, &binding, node_revoke::Options { spaces, json }, cancel).await
        }
    }
}

async fn run_node_enroll(
    cfg: &ParsedConfig,
    handle: &str,
    fingerprint_hex: &str,
    endpoint_hex: Option<&str>,
    node_kind: NodeKindArg,
    cancel: &CancellationToken,
) -> Result<i32> {
    let fp = Blake3Digest::new(fingerprint_hex.trim().to_ascii_lowercase())?;
    let target_endpoint = endpoint_hex
        .map(|s| IrohEndpointId::new(s.trim().to_ascii_lowercase()))
        .transpose()?;
    let store = BindingStore::open_default()?;
    let known = store.resolve(handle)?;
    if let Some(existing) = &known {
        refuse_revoked(existing)?;
    }
    let paths = resolve_runtime_paths()?;
    let mut bus = KleyadBus::connect_or_start(cfg, &paths).await?;
    let host_info = bus.host_info().await?;

    let pending = if let Some(mut existing) = known {
        if existing.state == HostBindingState::Pending {
            existing.enrollment = Enrollment::Fingerprint;
            existing.delivery_key = None;
        }
        existing
    } else {
        if target_endpoint.is_none() {
            return Err(Error::ConfigInvalid {
                reason: format!(
                    "no pending launch for '{handle}'; pass --endpoint <64-HEX> to enroll a manual Node"
                ),
            });
        }
        let nonce = manual_enroll_nonce(&host_info.endpoint_id, handle);
        HostBinding {
            node_kind: match node_kind {
                NodeKindArg::AwsEc2 => NodeKind::AwsEc2,
                NodeKindArg::BareMetal => NodeKind::BareMetal,
                NodeKindArg::Macos => NodeKind::Macos,
                NodeKindArg::Container => NodeKind::Container,
            },
            provider: PluginName::new("manual")?,
            scope: "manual".into(),
            host_id: handle.to_owned(),
            nonce,
            delivery_key: None,
            controller: host_info.endpoint_id,
            node_endpoint: None,
            node_pqc: None,
            pairing_key: None,
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Pending,
            revoke_acknowledged: false,
        }
    };

    let opts = RemoteCoreOptions {
        fingerprint: Some(fp),
        target_endpoint,
        ..RemoteCoreOptions::default()
    };

    let fut = bus.remote_core_with_options(pending.clone(), CoreFrame::ListCapabilities, opts);
    let (updated_opt, reply) = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::UserAborted),
        res = fut => res?,
    };
    if let CoreFrame::Error { code, reason } = reply {
        return Err(map_core_error(code, &reason));
    }
    let paired = updated_opt.ok_or_else(|| {
        Error::Io(io::Error::other(
            "kleyad did not return an updated Paired HostBinding",
        ))
    })?;
    if paired.state != HostBindingState::Paired {
        return Err(Error::ConfigInvalid {
            reason: "kleya/core/1 enrollment did not complete into Paired state".into(),
        });
    }
    store.save(&paired, Some(handle))?;
    output::line(format_args!(
        "enrolled node '{}' (host_id={})",
        handle, paired.host_id
    ))?;
    Ok(0)
}

async fn ensure_paired_for_node_session(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    bus: &mut KleyadBus,
    cancel: &CancellationToken,
) -> Result<HostBinding> {
    refuse_revoked(binding)?;
    let provider_config = if binding.state == HostBindingState::Pending {
        if binding.enrollment != Enrollment::Secret {
            return Err(Error::ConfigInvalid {
                reason: format!(
                    "node '{}' is pending fingerprint enrollment; run: \
                     kleya node enroll {} --fingerprint <64-HEX>",
                    binding.host_id, binding.host_id
                ),
            });
        }
        Some(build_provider_config(cfg, &binding.provider, None, None))
    } else {
        None
    };
    let opts = RemoteCoreOptions {
        provider_config,
        ..RemoteCoreOptions::default()
    };

    let (updated, reply) = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::UserAborted),
        res = bus.remote_core_with_options(binding.clone(), CoreFrame::Park, opts) => res?,
    };
    if let CoreFrame::Error { code, reason } = reply {
        return Err(map_core_error(code, &reason));
    }
    let current = if let Some(b) = updated {
        if &b != binding {
            if let Ok(store) = BindingStore::open_default() {
                let _ = store.save(&b, None);
            }
        }
        b
    } else {
        binding.clone()
    };
    if current.state != HostBindingState::Paired {
        return Err(Error::ConfigInvalid {
            reason: format!("node '{}' is not paired yet", current.host_id),
        });
    }
    Ok(current)
}

async fn exchange_node_revision(ctrl: &mut UnixStream) -> Result<()> {
    tokio::time::timeout(NODE_REVISION_TIMEOUT, async {
        let len = u8::try_from(LOCAL_REVISION.len())
            .map_err(|_| Error::Io(io::Error::other("invalid local revision length")))?;
        let mut header = Vec::with_capacity(1 + LOCAL_REVISION.len());
        header.push(len);
        header.extend_from_slice(LOCAL_REVISION.as_bytes());
        ctrl.write_all(&header).await?;
        ctrl.flush().await?;

        let peer_len = usize::from(ctrl.read_u8().await?);
        if peer_len == 0 || peer_len > 64 {
            return Err(Error::Io(io::Error::other(
                "invalid remote kleya-noded revision header",
            )));
        }
        let mut buf = vec![0u8; peer_len];
        ctrl.read_exact(&mut buf).await?;
        if !buf.iter().all(u8::is_ascii_graphic) {
            return Err(Error::Io(io::Error::other(
                "non-ASCII remote kleya-noded revision header",
            )));
        }
        let peer_rev = String::from_utf8(buf)
            .map_err(|_| Error::Io(io::Error::other("invalid UTF-8 revision")))?;
        let allow_mismatch =
            std::env::var_os("KLEYA_ALLOW_REVISION_MISMATCH").is_some_and(|v| v == "1");
        if peer_rev != LOCAL_REVISION && !allow_mismatch {
            return Err(Error::Io(io::Error::other(format!(
                "kleya-noded revision mismatch (local={LOCAL_REVISION}, remote={peer_rev}); \
                 run: kleya node update <HANDLE>"
            ))));
        }
        Ok(())
    })
    .await
    .map_err(|_| Error::Io(io::Error::other("kleya-noded revision handshake timed out")))?
}

async fn open_verified_node_session(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    cancel: &CancellationToken,
) -> Result<(KleyadBus, String, UnixStream)> {
    let paths = resolve_runtime_paths()?;
    let mut bus = KleyadBus::connect_or_start(cfg, &paths).await?;
    let active_binding = ensure_paired_for_node_session(cfg, binding, &mut bus, cancel).await?;
    let peer = active_binding
        .node_endpoint
        .clone()
        .ok_or_else(|| Error::ConfigInvalid {
            reason: format!("node '{}' is not paired yet", active_binding.host_id),
        })?;
    let session = bus
        .dial_peer(
            peer,
            AlpnName::node_v1(),
            None,
            None,
            direct_addrs_from_env(),
        )
        .await?;
    if let (Some(actual_pqc), Some(expected_pqc)) =
        (&session.verified_peer_pqc, &active_binding.node_pqc)
    {
        if actual_pqc != expected_pqc {
            let _ = bus.close_session(&session.session_id).await;
            return Err(Error::ConfigInvalid {
                reason: "remote Node ML-DSA-65 identity does not match pinned HostBinding".into(),
            });
        }
    }
    let (_stream_id, _token, mut ctrl) = bus
        .open_and_claim_stream(&session.session_id, StreamDirection::Bi, None)
        .await?;
    if let Err(e) = exchange_node_revision(&mut ctrl).await {
        let _ = bus.close_session(&session.session_id).await;
        return Err(e);
    }
    write_frame(&mut ctrl, &NodeFrame::Check).await?;
    match read_frame_cancellable(&mut ctrl, cancel).await {
        Ok(NodeFrame::Ready { ready: true }) => Ok((bus, session.session_id, ctrl)),
        Ok(NodeFrame::Ready { ready: false }) => {
            let _ = bus.close_session(&session.session_id).await;
            Err(Error::CloudInitFailed {
                status: "node readiness probe reported not ready".into(),
            })
        }
        Ok(other) => {
            let _ = bus.close_session(&session.session_id).await;
            Err(Error::Io(io::Error::other(format!(
                "unexpected readiness frame from kleya-noded: {}",
                other.kind()
            ))))
        }
        Err(e) => {
            let _ = bus.close_session(&session.session_id).await;
            Err(e)
        }
    }
}

fn zstd_reader<'a, R: AsyncRead + Unpin + Send + 'a>(
    stream: R,
    zstd: bool,
) -> Box<dyn AsyncRead + Unpin + Send + 'a> {
    if zstd {
        let params = [DParameter::window_log_max(ZSTD_WINDOW_LOG_MAX)];
        let buffered = BufReader::with_capacity(ZSTD_READ_BUF_BYTES, stream);
        Box::new(ZstdDecoder::with_params(buffered, &params))
    } else {
        Box::new(stream)
    }
}

fn zstd_writer<'a, W: AsyncWrite + Unpin + Send + 'a>(
    stream: W,
    zstd: bool,
) -> Box<dyn AsyncWrite + Unpin + Send + 'a> {
    if zstd {
        Box::new(ZstdEncoder::with_quality(stream, Level::Fastest))
    } else {
        Box::new(stream)
    }
}

/// Pass the output of a process on, unchanged, until it ends.
///
/// Once `ended` says that the process is over, the rest is on its way and has to arrive without a
/// pause of [`STREAM_DRAIN_TIMEOUT`]. However slowly `sink` takes it, nothing is left out.
async fn copy_stream_to_std<W>(
    stream: UnixStream,
    mut sink: W,
    zstd: bool,
    ended: &CancellationToken,
) -> Result<()>
where
    W: AsyncWrite + Unpin,
{
    let mut reader = zstd_reader(stream, zstd);
    let mut buf = vec![0u8; PIPE_CHUNK_BYTES];
    loop {
        let stalled = async {
            ended.cancelled().await;
            tokio::time::sleep(STREAM_DRAIN_TIMEOUT).await;
        };
        let n = tokio::select! {
            biased;
            read = reader.read(&mut buf) => read?,
            () = stalled => return Err(Error::Io(io::Error::other(
                "the end of the output did not arrive from the node",
            ))),
        };
        if n == 0 {
            return Ok(());
        }
        let written = sink.write_all(&buf[..n]).await;
        written.map_err(|e| output::unwritable(&e))?;
        sink.flush().await.map_err(|e| output::unwritable(&e))?;
    }
}

/// Pass on both streams of a process. A failure of one does not end the other.
async fn copy_output(
    stdout: UnixStream,
    stderr: Option<UnixStream>,
    zstd: bool,
    ended: CancellationToken,
) -> Result<()> {
    let errors = async {
        match stderr {
            Some(stream) => {
                copy_stream_to_std(stream, output::process_stderr(), zstd, &ended).await
            }
            None => Ok(()),
        }
    };
    let (stdout, stderr) = tokio::join!(
        copy_stream_to_std(stdout, output::process_stdout(), zstd, &ended),
        errors
    );
    stdout.and(stderr)
}

/// Wait for the rest of the output of a process that ended with `status`. If the session failed
/// instead, only stop copying.
///
/// Success is not reported if some of the output was lost.
async fn finish_output(
    mut copying: tokio::task::JoinHandle<Result<()>>,
    ended: &CancellationToken,
    status: Result<i32>,
    cancel: &CancellationToken,
) -> Result<i32> {
    let status = status.inspect_err(|_| copying.abort())?;
    ended.cancel();
    let copied = tokio::select! {
        biased;
        () = cancel.cancelled() => {
            copying.abort();
            return Err(Error::UserAborted);
        }
        copied = &mut copying => copied.map_err(|e| Error::Io(io::Error::other(e)))?,
    };
    if status == 0 {
        copied?;
    }
    Ok(status)
}

async fn run_node_configure(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    machine_bytes: &[u8],
    cancel: &CancellationToken,
) -> Result<()> {
    let (mut bus, session_id, mut ctrl) = open_verified_node_session(cfg, binding, cancel).await?;
    let op_id = random_digest()?;
    let start = NodeFrame::Start {
        id: op_id.as_str().to_owned(),
        request: NodeRequest::Configure {
            document: Payload::from_bytes(machine_bytes)?,
        },
    };
    write_frame(&mut ctrl, &start).await?;
    let (_, _, mut stream) = bus
        .open_and_claim_stream(
            &session_id,
            StreamDirection::Uni,
            Some(StreamRole::Machine.as_u8()),
        )
        .await?;
    stream.write_all(machine_bytes).await?;
    stream.shutdown().await?;

    let reply: NodeFrame = read_frame_cancellable(&mut ctrl, cancel).await?;
    let _ = bus.close_session(&session_id).await;
    match reply {
        NodeFrame::Finished { status: 0 } => Ok(()),
        NodeFrame::Invalid { reason } => Err(Error::ConfigInvalid { reason }),
        NodeFrame::Failed { reason } => Err(Error::Io(io::Error::other(reason))),
        other => Err(Error::Io(io::Error::other(format!(
            "unexpected node configure reply: {}",
            other.kind()
        )))),
    }
}

async fn run_node_apply(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    job_bytes: &[u8],
    script_bytes: Option<&[u8]>,
    cancel: &CancellationToken,
) -> Result<i32> {
    let (mut bus, session_id, mut ctrl) = open_verified_node_session(cfg, binding, cancel).await?;
    let op_id = random_digest()?;
    let script_payload = script_bytes.map(Payload::from_bytes).transpose()?;
    let start = NodeFrame::Start {
        id: op_id.as_str().to_owned(),
        request: NodeRequest::Apply {
            document: Payload::from_bytes(job_bytes)?,
            script: script_payload,
        },
    };
    write_frame(&mut ctrl, &start).await?;

    let (_, _, mut job_stream) = bus
        .open_and_claim_stream(
            &session_id,
            StreamDirection::Uni,
            Some(StreamRole::Job.as_u8()),
        )
        .await?;
    job_stream.write_all(job_bytes).await?;
    job_stream.shutdown().await?;

    if let Some(script) = script_bytes {
        let (_, _, mut script_stream) = bus
            .open_and_claim_stream(
                &session_id,
                StreamDirection::Uni,
                Some(StreamRole::Script.as_u8()),
            )
            .await?;
        script_stream.write_all(script).await?;
        script_stream.shutdown().await?;
    }

    loop {
        let frame: NodeFrame = read_frame_cancellable(&mut ctrl, cancel).await?;
        match frame {
            NodeFrame::Step { step } => {
                output::hint(format_args!("step {step}"));
                let out_stream = bus
                    .accept_uni_stream(&session_id, StreamRole::Output.as_u8())
                    .await?;
                let err_stream = bus
                    .accept_uni_stream(&session_id, StreamRole::Stderr.as_u8())
                    .await?;
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => {
                        let _ = write_frame(&mut ctrl, &NodeFrame::Cancel).await;
                        let _ = bus.close_session(&session_id).await;
                        return Err(Error::UserAborted);
                    }
                    // The Node ends both streams before it says that the step is done.
                    res = copy_output(
                        out_stream, Some(err_stream), false, CancellationToken::new(),
                    ) => {
                        res?;
                    }
                }
            }
            NodeFrame::StepDone => write_frame(&mut ctrl, &NodeFrame::Drained).await?,
            NodeFrame::Finished { status } => {
                let _ = bus.close_session(&session_id).await;
                return Ok(status);
            }
            NodeFrame::Invalid { reason } => {
                let _ = bus.close_session(&session_id).await;
                return Err(Error::ConfigInvalid { reason });
            }
            NodeFrame::Failed { reason } => {
                let _ = bus.close_session(&session_id).await;
                return Err(Error::Io(io::Error::other(reason)));
            }
            _ => {}
        }
    }
}

async fn run_node_shell(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    cancel: &CancellationToken,
) -> Result<i32> {
    let size = terminal_dimensions()?;
    let term = std::env::var("TERM").ok();
    let _raw = RawTerminal::enter()?;
    let (mut bus, session_id, mut ctrl) = open_verified_node_session(cfg, binding, cancel).await?;
    let op_id = random_digest()?;
    write_frame(
        &mut ctrl,
        &NodeFrame::Start {
            id: op_id.as_str().to_owned(),
            request: NodeRequest::Shell { size, term },
        },
    )
    .await?;
    pump_interactive_session(&mut bus, &session_id, &mut ctrl, true, false, cancel).await
}

async fn run_node_exec(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    argv: RemoteArgv,
    pty: bool,
    cancel: &CancellationToken,
) -> Result<i32> {
    let (size, term, _raw) = if pty {
        let s = terminal_dimensions()?;
        let t = std::env::var("TERM").ok();
        (Some(s), t, Some(RawTerminal::enter()?))
    } else {
        (None, None, None)
    };
    let zstd = !pty && std::env::var_os("KLEYA_NO_COMPRESSION").as_deref() != Some("1".as_ref());
    let (mut bus, session_id, mut ctrl) = open_verified_node_session(cfg, binding, cancel).await?;
    let op_id = random_digest()?;
    write_frame(
        &mut ctrl,
        &NodeFrame::Start {
            id: op_id.as_str().to_owned(),
            request: NodeRequest::Run {
                argv,
                pty: size,
                term,
                zstd,
            },
        },
    )
    .await?;
    pump_interactive_session(&mut bus, &session_id, &mut ctrl, pty, zstd, cancel).await
}

fn spawn_stdin_pump(input_raw: UnixStream, zstd: bool) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        let mut writer = zstd_writer(input_raw, zstd);
        let mut buf = vec![0u8; PIPE_CHUNK_BYTES];
        while let Ok(n) = stdin.read(&mut buf).await {
            if n == 0 {
                break;
            }
            if writer.write_all(&buf[..n]).await.is_err() || writer.flush().await.is_err() {
                break;
            }
        }
        let _ = writer.shutdown().await;
    })
}

async fn pump_interactive_session(
    bus: &mut KleyadBus,
    session_id: &str,
    ctrl: &mut UnixStream,
    pty: bool,
    zstd: bool,
    cancel: &CancellationToken,
) -> Result<i32> {
    let (_, _, input_raw) = bus
        .open_and_claim_stream(
            session_id,
            StreamDirection::Uni,
            Some(StreamRole::Input.as_u8()),
        )
        .await?;
    let out_raw = bus
        .accept_uni_stream(session_id, StreamRole::Output.as_u8())
        .await?;
    let err_raw = if pty {
        None
    } else {
        Some(
            bus.accept_uni_stream(session_id, StreamRole::Stderr.as_u8())
                .await?,
        )
    };

    let stdin_task = spawn_stdin_pump(input_raw, zstd);
    let ended = CancellationToken::new();
    let copying = tokio::spawn(copy_output(out_raw, err_raw, zstd, ended.clone()));

    let resized = if pty {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change()).ok()
    } else {
        None
    };
    let status = follow_process(ctrl, resized, cancel).await;

    stdin_task.abort();
    let status = finish_output(copying, &ended, status, cancel).await;
    let _ = bus.close_session(session_id).await;
    status
}

/// Wait for the end of a remote process, and pass on each new size of the terminal until then.
async fn follow_process(
    ctrl: &mut UnixStream,
    mut resized: Option<tokio::signal::unix::Signal>,
    cancel: &CancellationToken,
) -> Result<i32> {
    // A new size drops the read below, which may have taken a part of a frame.
    let mut frames = FrameReader::default();
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let _ = write_frame(ctrl, &NodeFrame::Cancel).await;
                return Err(Error::UserAborted);
            }
            Some(()) = async {
                match resized.as_mut() {
                    Some(signal) => signal.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Ok(size) = terminal_dimensions() {
                    let _ = write_frame(ctrl, &NodeFrame::Resize { size }).await;
                }
            }
            frame = read_next_node_frame(&mut frames, ctrl) => match frame? {
                NodeFrame::Finished { status } => return Ok(status),
                NodeFrame::Invalid { reason } => return Err(Error::ConfigInvalid { reason }),
                NodeFrame::Failed { reason } => return Err(Error::Io(io::Error::other(reason))),
                _ => {}
            }
        }
    }
}

async fn run_remote_terminal(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    argv: RemoteArgv,
    cancel: &CancellationToken,
) -> Result<i32> {
    let (mut bus, session_id, mut ctrl) = open_verified_node_session(cfg, binding, cancel).await?;
    let op_id = random_digest()?;
    write_frame(
        &mut ctrl,
        &NodeFrame::Start {
            id: op_id.as_str().to_owned(),
            request: NodeRequest::Terminal { argv },
        },
    )
    .await?;
    let reply = read_frame_cancellable(&mut ctrl, cancel).await?;
    let _ = bus.close_session(&session_id).await;
    match reply {
        NodeFrame::Created { reference } => {
            output::line(&reference)?;
            Ok(0)
        }
        NodeFrame::Invalid { reason } => Err(Error::ConfigInvalid { reason }),
        NodeFrame::Failed { reason } => Err(Error::Io(io::Error::other(reason))),
        other => Err(Error::Io(io::Error::other(format!(
            "unexpected terminal response: {}",
            other.kind()
        )))),
    }
}

async fn run_local_terminal_adapter(
    adapter_path: &Path,
    binding: &HostBinding,
    argv: &RemoteArgv,
) -> Result<i32> {
    let bytes = read_bounded_file(adapter_path, FRAME_MAX)?;
    let adapter = TerminalAdapter::parse(&bytes)?;
    let mut cmd = Command::new(adapter.launch.program());
    cmd.args(adapter.launch.args())
        .env("KLEYA_EXPECTED_ACCOUNT", &binding.scope)
        .arg(std::env::current_exe()?);
    if binding.provider.as_str() != "manual" {
        cmd.args(["--provider", binding.provider.as_str()]);
    }
    cmd.args(["--expected-account", &binding.scope])
        .args(["node", "harness", "--pty", &binding.host_id, "--"])
        .args(argv.as_slice());
    let reference = launch_adapter_command(cmd, adapter.result).await?;
    output::line(&reference)?;
    Ok(0)
}

async fn launch_adapter_command(mut command: Command, format: AdapterResult) -> Result<String> {
    let out = tokio::time::timeout(ADAPTER_TIMEOUT, async {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::Io(io::Error::other("adapter stdout unavailable")))?
            .take(FRAME_MAX as u64 + 1);
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf).await?;
        let status = child.wait().await?;
        if buf.len() > FRAME_MAX || !status.success() {
            return Err(Error::Io(io::Error::other(
                "terminal adapter returned an invalid session reference",
            )));
        }
        parse_adapter_reference(buf, format)
    })
    .await
    .map_err(|_| Error::Io(io::Error::other("terminal adapter creation timed out")))??;
    Ok(out)
}

fn parse_adapter_reference(data: Vec<u8>, format: AdapterResult) -> Result<String> {
    let bad = || {
        Error::Io(io::Error::other(
            "terminal adapter returned an invalid reference",
        ))
    };
    let reference = match format {
        AdapterResult::Line => {
            let mut line = String::from_utf8(data).map_err(|_| bad())?;
            if line.ends_with('\n') {
                line.pop();
                if line.ends_with('\r') {
                    line.pop();
                }
            }
            line
        }
        AdapterResult::RexJson => {
            #[derive(serde::Deserialize)]
            struct Created {
                session_id: String,
            }
            serde_json::from_slice::<Created>(&data)
                .map_err(|_| bad())?
                .session_id
        }
    };
    if reference.trim().is_empty() || reference.chars().any(char::is_control) {
        return Err(bad());
    }
    Ok(reference)
}

async fn run_node_copy(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    source: &str,
    dest: &str,
    force: bool,
    resume: bool,
    cancel: &CancellationToken,
) -> Result<i32> {
    let zstd = std::env::var_os("KLEYA_NO_COMPRESSION").as_deref() != Some("1".as_ref());
    match (source.strip_prefix(':'), dest.strip_prefix(':')) {
        (Some(remote), None) => {
            download_file(
                cfg,
                binding,
                remote,
                Path::new(dest),
                force,
                resume,
                zstd,
                cancel,
            )
            .await
        }
        (None, Some(_)) if resume => Err(Error::ConfigInvalid {
            reason: "--resume applies only to downloads from a Node".into(),
        }),
        (None, Some(remote)) => {
            let remote = if remote.is_empty() { "." } else { remote };
            upload_file(cfg, binding, Path::new(source), remote, force, zstd, cancel).await
        }
        _ => Err(Error::ConfigInvalid {
            reason: "expected exactly one remote path prefixed with ':'".into(),
        }),
    }
}

fn resolve_download_destination(remote: &str, dest: &Path, force: bool) -> Result<PathBuf> {
    let final_path = if dest.is_dir() {
        let name = Path::new(remote)
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| Error::ConfigInvalid {
                reason: "remote path must name a file".into(),
            })?;
        dest.join(name)
    } else {
        dest.to_path_buf()
    };
    if final_path.exists() && !force {
        return Err(Error::ConfigInvalid {
            reason: "destination exists, pass --force to replace it".into(),
        });
    }
    Ok(final_path)
}

fn open_locked_part_file(part_path: &Path) -> Result<(File, Option<(blake3::Hasher, Sum)>)> {
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(part_path)?;
    let meta = file.metadata()?;
    let euid = rustix::process::geteuid().as_raw();
    if !meta.is_file() || meta.uid() != euid || (meta.mode() & 0o077 != 0) {
        return Err(Error::ConfigInvalid {
            reason: format!(
                "partial file '{}' must be an owner-only (0600) regular file",
                part_path.display()
            ),
        });
    }
    file.try_lock().map_err(|_| {
        Error::Io(io::Error::other(format!(
            "partial file '{}' is locked by another copy process",
            part_path.display()
        )))
    })?;
    if meta.len() == 0 {
        return Ok((file, None));
    }
    let mut hasher = blake3::Hasher::new();
    let mut size = 0u64;
    let mut buf = vec![0u8; COPY_BUF_BYTES];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        size += n as u64;
    }
    let digest = hasher.finalize().to_hex().to_string();
    Ok((
        file,
        Some((
            hasher,
            Sum {
                size,
                blake3: digest,
            },
        )),
    ))
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn download_file(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    remote: &str,
    dest: &Path,
    force: bool,
    resume: bool,
    zstd: bool,
    cancel: &CancellationToken,
) -> Result<i32> {
    let final_path = resolve_download_destination(remote, dest, force)?;
    let parent = match final_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let mut part_state = if resume {
        let mut n = final_path
            .file_name()
            .ok_or_else(|| Error::ConfigInvalid {
                reason: "destination has no file name".into(),
            })?
            .to_owned();
        n.push(".kleya-part");
        let part_path = final_path.with_file_name(n);
        let (file, prefix) = open_locked_part_file(&part_path)?;
        Some((part_path, file, prefix))
    } else {
        None
    };

    let resume_sum = part_state
        .as_ref()
        .and_then(|(_, _, p)| p.as_ref().map(|(_, s)| s.clone()));
    let (mut bus, session_id, mut ctrl) = open_verified_node_session(cfg, binding, cancel).await?;
    let op_id = random_digest()?;
    write_frame(
        &mut ctrl,
        &NodeFrame::Start {
            id: op_id.as_str().to_owned(),
            request: NodeRequest::Fetch {
                path: remote.to_owned(),
                resume: resume_sum,
                zstd,
            },
        },
    )
    .await?;

    let (mode, offset) = match read_frame_cancellable(&mut ctrl, cancel).await? {
        NodeFrame::File { mode, offset, .. } => (mode, offset),
        NodeFrame::Invalid { reason } => {
            let _ = bus.close_session(&session_id).await;
            return Err(Error::ConfigInvalid { reason });
        }
        NodeFrame::Failed { reason } => {
            let _ = bus.close_session(&session_id).await;
            return Err(Error::Io(io::Error::other(reason)));
        }
        other => {
            let _ = bus.close_session(&session_id).await;
            return Err(Error::Io(io::Error::other(format!(
                "unexpected node copy header: {}",
                other.kind()
            ))));
        }
    };

    let raw_stream = bus
        .accept_uni_stream(&session_id, StreamRole::Fetch.as_u8())
        .await?;
    let mut reader = zstd_reader(raw_stream, zstd);

    let (mut staged_tmp, mut sink_file, mut hasher, mut total) =
        if let Some((part_path, mut file, prefix)) = part_state.take() {
            if let Some((h, _)) = prefix.filter(|(_, s)| s.size == offset && offset > 0) {
                file.seek(SeekFrom::End(0))?;
                part_state = Some((part_path, file.try_clone()?, None));
                (None, file, h, offset)
            } else {
                file.set_len(0)?;
                file.seek(SeekFrom::Start(0))?;
                part_state = Some((part_path, file.try_clone()?, None));
                (None, file, blake3::Hasher::new(), 0u64)
            }
        } else {
            let t = tempfile::Builder::new()
                .prefix(".kleya-copy-")
                .tempfile_in(parent)?;
            let f = t.as_file().try_clone()?;
            (Some(t), f, blake3::Hasher::new(), 0u64)
        };

    let mut buf = vec![0u8; COPY_BUF_BYTES];
    loop {
        let n = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let _ = sink_file.sync_all();
                let _ = bus.close_session(&session_id).await;
                return Err(Error::UserAborted);
            }
            res = reader.read(&mut buf) => res?,
        };
        if n == 0 {
            break;
        }
        sink_file.write_all(&buf[..n])?;
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    sink_file.sync_all()?;
    let actual = Sum {
        size: total,
        blake3: hasher.finalize().to_hex().to_string(),
    };

    let NodeFrame::Sent { sum: expected } = read_frame_cancellable(&mut ctrl, cancel).await? else {
        let _ = bus.close_session(&session_id).await;
        return Err(Error::Io(io::Error::other("missing Sent frame from node")));
    };
    let last = read_frame_cancellable(&mut ctrl, cancel).await;
    let _ = bus.close_session(&session_id).await;
    if let Some(e) = last.err().filter(is_invalid_reply) {
        return Err(e);
    }

    if actual != expected {
        return Err(Error::Io(io::Error::other(
            "copy failed BLAKE3 verification; destination left unchanged",
        )));
    }
    if let Some(t) = staged_tmp.take() {
        fs::set_permissions(t.path(), fs::Permissions::from_mode(mode & 0o777))?;
        if force {
            t.persist(&final_path).map_err(|e| Error::Io(e.error))?;
        } else {
            t.persist_noclobber(&final_path)
                .map_err(|e| Error::Io(e.error))?;
        }
    } else if let Some((part_path, lock_handle, _)) = part_state.take() {
        fs::set_permissions(&part_path, fs::Permissions::from_mode(mode & 0o777))?;
        fs::rename(&part_path, &final_path)?;
        drop(lock_handle);
    }
    File::open(parent)?.sync_all()?;
    output::line(format_args!(
        "copied {} bytes blake3={}",
        actual.size, actual.blake3
    ))?;
    Ok(0)
}

fn open_upload_source(source: &Path) -> Result<(File, String, u32)> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOCTTY)
        .open(source)
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => Error::Io(io::Error::other("source file not found")),
            _ => Error::Io(e),
        })?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(Error::ConfigInvalid {
            reason: "source is not a regular file".into(),
        });
    }
    let name = source
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| Error::ConfigInvalid {
            reason: "source file must have a valid UTF-8 name".into(),
        })?
        .to_owned();
    Ok((file, name, meta.mode() & 0o777))
}

async fn upload_file(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    source: &Path,
    remote: &str,
    force: bool,
    zstd: bool,
    cancel: &CancellationToken,
) -> Result<i32> {
    let (mut file, name, mode) = open_upload_source(source)?;

    let (mut bus, session_id, mut ctrl) = open_verified_node_session(cfg, binding, cancel).await?;
    let op_id = random_digest()?;
    write_frame(
        &mut ctrl,
        &NodeFrame::Start {
            id: op_id.as_str().to_owned(),
            request: NodeRequest::Store {
                path: remote.to_owned(),
                name,
                mode,
                force,
                zstd,
            },
        },
    )
    .await?;

    match read_frame_cancellable(&mut ctrl, cancel).await? {
        NodeFrame::File { offset: 0, .. } => {}
        NodeFrame::Invalid { reason } => {
            let _ = bus.close_session(&session_id).await;
            return Err(Error::ConfigInvalid { reason });
        }
        NodeFrame::Failed { reason } => {
            let _ = bus.close_session(&session_id).await;
            return Err(Error::Io(io::Error::other(reason)));
        }
        other => {
            let _ = bus.close_session(&session_id).await;
            return Err(Error::Io(io::Error::other(format!(
                "remote refused upload: {}",
                other.kind()
            ))));
        }
    }

    let (_, _, raw_stream) = bus
        .open_and_claim_stream(
            &session_id,
            StreamDirection::Uni,
            Some(StreamRole::Store.as_u8()),
        )
        .await?;
    let mut writer = zstd_writer(raw_stream, zstd);
    let mut hasher = blake3::Hasher::new();
    let mut total = 0u64;
    let mut buf = vec![0u8; COPY_BUF_BYTES];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n]).await?;
        hasher.update(&buf[..n]);
        total += n as u64;
    }
    writer.shutdown().await?;
    let sum = Sum {
        size: total,
        blake3: hasher.finalize().to_hex().to_string(),
    };
    write_frame(&mut ctrl, &NodeFrame::Sent { sum: sum.clone() }).await?;
    let reply = read_frame_cancellable(&mut ctrl, cancel).await?;
    let _ = bus.close_session(&session_id).await;
    match reply {
        NodeFrame::Finished { status: 0 } => {
            output::line(format_args!(
                "copied {} bytes blake3={}",
                sum.size, sum.blake3
            ))?;
            Ok(0)
        }
        NodeFrame::Invalid { reason } => Err(Error::ConfigInvalid { reason }),
        NodeFrame::Failed { reason } => Err(Error::Io(io::Error::other(reason))),
        other => Err(Error::Io(io::Error::other(format!(
            "unexpected upload completion frame: {}",
            other.kind()
        )))),
    }
}

/// Read and validate one frame of `kleya-noded`.
async fn read_node_frame(ctrl: &mut UnixStream) -> Result<NodeFrame> {
    read_next_node_frame(&mut FrameReader::default(), ctrl).await
}

/// The same for a read that may be dropped before its end and is then repeated with `frames`.
async fn read_next_node_frame(
    frames: &mut FrameReader,
    ctrl: &mut UnixStream,
) -> Result<NodeFrame> {
    let (sender, what) = ("kleya-noded", "NodeFrame");
    let frame: NodeFrame = read_next_frame_from(frames, ctrl, sender, what).await?;
    if frame.validate().is_err() {
        return Err(invalid_reply(sender, &format!("'{}' frame", frame.kind())));
    }
    Ok(frame)
}

async fn read_frame_cancellable(
    ctrl: &mut UnixStream,
    cancel: &CancellationToken,
) -> Result<NodeFrame> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Error::UserAborted),
        frame = read_node_frame(ctrl) => frame,
    }
}

fn verify_expected_account(binding: &HostBinding, cli: &Cli) -> Result<()> {
    if let Some(expected) = cli.expected_account.as_deref() {
        if binding.scope != expected {
            return Err(Error::ConfigInvalid {
                reason: format!(
                    "node scope '{}' does not match expected scope '{expected}'",
                    binding.scope
                ),
            });
        }
    }
    Ok(())
}

/// Resolve a handle to a `HostBinding`, checking local paired bindings first
/// (so bare-metal/macOS Nodes need ZERO cloud provider plugins!) before consulting a provider.
/// A revoked handle is refused.
pub async fn resolve_binding_for_handle(
    handle: &str,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<HostBinding> {
    let binding = resolve_known_binding(handle, cli, cfg, cancel).await?;
    refuse_revoked(&binding)?;
    Ok(binding)
}

/// Like [`resolve_binding_for_handle`], but accept a revoked handle.
async fn resolve_known_binding(
    handle: &str,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<HostBinding> {
    let store = BindingStore::open_default()?;
    if let Some(binding) = store.resolve(handle)? {
        verify_expected_account(&binding, cli)?;
        return Ok(binding);
    }
    let provider = resolve_active_provider(cli.provider.as_deref(), cfg)?;
    let binary = resolve_node_provider_binary(cfg, &provider)?;
    let pcfg = build_provider_config(
        cfg,
        &provider,
        cli.region.as_deref(),
        cli.profile.as_deref(),
    );
    let mut client = NodeProviderClient::spawn(provider.clone(), &binary)?;
    let node_id = resolve_provider_node_id(&mut client, handle, &pcfg, cancel).await?;
    let _ = client.shutdown().await;
    let binding = store
        .of_machine(node_id.as_str())?
        .filter(|binding| can_be_of(binding, &provider))
        .ok_or_else(|| Error::InstanceNotFound {
            name: handle.to_owned(),
            region: "local-bindings".into(),
        })?;
    verify_expected_account(&binding, cli)?;
    Ok(binding)
}

pub(crate) async fn resolve_provider_node_id(
    client: &mut NodeProviderClient,
    handle: &str,
    pcfg: &serde_json::Value,
    cancel: &CancellationToken,
) -> Result<ProviderNodeId> {
    if let Ok(id) = ProviderNodeId::new(handle) {
        match client.describe(id.clone(), pcfg.clone(), cancel).await {
            Ok(node) if node.node_id == id => return refuse_unmanaged(&node).map(|()| id),
            // It is not the ID of a Node, so it can be a name.
            Ok(_) | Err(Error::InstanceNotFound { .. } | Error::ConfigInvalid { .. }) => {}
            // It can be one. A Node with that text as its name would be the wrong one.
            Err(err) => return Err(err),
        }
    }
    let listed = client.list(Some(handle.to_owned()), pcfg.clone(), cancel);
    only_named(listed.await?, handle)
}

/// Refuse a machine that `kleya` did not start. A plugin can show one, and need not refuse to end
/// it.
pub(crate) fn refuse_unmanaged(node: &ProviderNode) -> Result<()> {
    if node.managed {
        return Ok(());
    }
    let id = node.node_id.as_str();
    Err(InstanceId::new(id).map_or_else(
        |_| Error::UnmanagedNode { node: id.into() },
        |instance| Error::UnmanagedInstance { instance },
    ))
}

/// The only Node called `handle`, by what the provider answered to a request for that name.
///
/// A plugin can ignore the name or take it for a pattern, so each Node is compared.
fn only_named(mut nodes: Vec<ProviderNode>, handle: &str) -> Result<ProviderNodeId> {
    nodes.retain(|node| node.name.as_deref() == Some(handle));
    match nodes.as_slice() {
        [one] => refuse_unmanaged(one).map(|()| one.node_id.clone()),
        [] => Err(Error::InstanceNotFound {
            name: handle.to_owned(),
            region: "provider".into(),
        }),
        many => {
            output::hint(choices(many));
            Err(ambiguous(handle, many))
        }
    }
}

/// The IDs to choose from if several Nodes have the name that was given. The states tell a Node
/// that has just been ended from one that took its name.
fn choices(nodes: &[ProviderNode]) -> String {
    assert!(nodes.len() > 1, "there is something to choose");
    let shown = nodes.iter().take(CHOICES_SHOWN_MAX);
    let shown: Vec<_> = shown
        .map(|node| format!("{} ({:?})", node.node_id, node.state))
        .collect();
    let more = nodes.len() - shown.len();
    let rest = if more == 0 {
        String::new()
    } else {
        format!(" and {more} more in `kleya list`")
    };
    format!("name one by its ID: {}{rest}", shown.join(", "))
}

fn ambiguous(handle: &str, nodes: &[ProviderNode]) -> Error {
    let ids = nodes.iter().map(|node| node.node_id.as_str());
    let name = handle.to_owned();
    match ids.clone().map(InstanceId::new).collect() {
        Ok(candidates) => Error::AmbiguousHandle { name, candidates },
        Err(_) => Error::AmbiguousNodeHandle {
            name,
            candidates: ids.map(str::to_owned).collect(),
        },
    }
}

fn load_job_bundle(path: &Path) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
    let job_bytes = read_bounded_file(path, FRAME_MAX)?;
    let job = RemoteJob::parse(&job_bytes)?;
    let script_bytes = if let Some(rel) = &job.script {
        let base = path.parent().unwrap_or_else(|| Path::new("."));
        Some(read_bounded_file(&base.join(rel), FILE_MAX)?)
    } else {
        None
    };
    Ok((job_bytes, script_bytes))
}

fn infer_node_kind(provider: &PluginName) -> NodeKind {
    match provider.as_str() {
        "aws" => NodeKind::AwsEc2,
        "docker" | "podman" => NodeKind::Container,
        _ => NodeKind::BareMetal,
    }
}

fn to_space_lease_mode(mode: LeaseModeArg) -> space_core::model::LeaseMode {
    match mode {
        LeaseModeArg::Strict => space_core::model::LeaseMode::Strict,
        LeaseModeArg::Optimistic => space_core::model::LeaseMode::Optimistic,
    }
}

fn random_digest() -> Result<Blake3Digest> {
    let mut bytes = [0u8; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| Error::Io(io::Error::other("OS CSPRNG failed")))?;
    Ok(Blake3Digest::from_bytes(&bytes))
}

fn generate_node_name() -> String {
    let mut raw = [0u8; 4];
    let _ = SystemRandom::new().fill(&mut raw);
    format!("kleya-{}", hex::encode(raw))
}

struct RawTerminal(Termios);

impl RawTerminal {
    fn enter() -> Result<Self> {
        let original = termios::tcgetattr(io::stdin()).map_err(io::Error::from)?;
        let mut raw = original.clone();
        termios::cfmakeraw(&mut raw);
        termios::tcsetattr(io::stdin(), SetArg::TCSANOW, &raw).map_err(io::Error::from)?;
        Ok(Self(original))
    }
}

impl Drop for RawTerminal {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(io::stdin(), SetArg::TCSANOW, &self.0);
    }
}

fn terminal_dimensions() -> Result<TerminalSize> {
    if !io::stdin().is_terminal() || !output::stdout_is_terminal() {
        return Err(Error::ConfigInvalid {
            reason: "a local terminal is required for interactive sessions".into(),
        });
    }
    let size = rustix::termios::tcgetwinsize(io::stdin()).map_err(io::Error::from)?;
    let dims = TerminalSize {
        rows: size.ws_row.max(1),
        cols: size.ws_col.max(1),
    };
    dims.validate()?;
    Ok(dims)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::exit_code::code_for;
    use rustix::process::{getpid, kill_process, Signal};

    /// What `kleya` reads when a Node answers with `json`.
    async fn answered(json: &str) -> Result<NodeFrame> {
        let (mut ctrl, mut node) = UnixStream::pair().unwrap();
        let length = u32::try_from(json.len()).unwrap().to_be_bytes();
        node.write_all(&length).await.unwrap();
        node.write_all(json.as_bytes()).await.unwrap();
        read_frame_cancellable(&mut ctrl, &CancellationToken::new()).await
    }

    #[tokio::test]
    async fn an_invalid_frame_of_a_node_is_refused_and_not_quoted() {
        let long = format!(r#"{{"kind":"failed","reason":"{}"}}"#, "forged".repeat(34));
        for (json, named) in [
            (
                r#"{"kind":"failed","reason":"forged\u001b[2J"}"#,
                "'failed' frame",
            ),
            (
                r#"{"kind":"invalid","reason":"forged\nline"}"#,
                "'invalid' frame",
            ),
            (
                r#"{"kind":"created","reference":"forged\u009b"}"#,
                "'created' frame",
            ),
            (r#"{"kind":"created","reference":" "}"#, "'created' frame"),
            (r#"{"kind":"failed","reason":""}"#, "'failed' frame"),
            (long.as_str(), "'failed' frame"),
            (r#"{"kind":"forged"}"#, "NodeFrame"),
            (r#"{"kind":"step","step":"forged"}"#, "NodeFrame"),
            ("forged", "NodeFrame"),
        ] {
            let refusal = answered(json).await.unwrap_err();
            assert_eq!(code_for(&refusal), 74, "{json}");
            let expected = format!("io: kleya-noded sent an invalid {named}");
            assert_eq!(refusal.to_string(), expected);
        }
    }

    #[tokio::test]
    async fn a_valid_frame_of_a_node_is_read_as_sent() {
        let reason = "d\u{e9}j\u{e0} vu \u{202e}".to_owned();
        for frame in [
            NodeFrame::Invalid {
                reason: reason.clone(),
            },
            NodeFrame::Failed { reason },
            NodeFrame::Finished { status: 3 },
        ] {
            let json = serde_json::to_string(&frame).unwrap();
            assert_eq!(answered(&json).await.unwrap(), frame);
        }
    }

    #[tokio::test]
    async fn a_resize_while_a_frame_arrives_does_not_break_the_session() {
        let kind = tokio::signal::unix::SignalKind::window_change();
        let json = serde_json::to_vec(&NodeFrame::Finished { status: 3 }).unwrap();
        let length = u32::try_from(json.len()).unwrap().to_be_bytes();
        let sent = [&length[..], &json].concat();
        for cut in 1..sent.len() {
            let (mut ctrl, mut node) = UnixStream::pair().unwrap();
            let resized = tokio::signal::unix::signal(kind).unwrap();
            let mut seen = tokio::signal::unix::signal(kind).unwrap();
            let cancel = CancellationToken::new();
            let follow = follow_process(&mut ctrl, Some(resized), &cancel);
            let resize = async {
                node.write_all(&sent[..cut]).await.unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
                kill_process(getpid(), Signal::WINCH).unwrap();
                seen.recv().await.unwrap();
                tokio::time::sleep(Duration::from_millis(5)).await;
                node.write_all(&sent[cut..]).await.unwrap();
            };
            let both = async { tokio::join!(follow, resize).0 };
            let status = tokio::time::timeout(Duration::from_secs(10), both).await;
            assert_eq!(status.unwrap().unwrap(), 3, "{cut}");
        }
    }

    /// Bytes that a Node still sends after it has said that the process ended.
    const LATE_BYTES: usize = 300_000;

    #[tokio::test(start_paused = true)]
    async fn a_slow_reader_gets_the_whole_output() {
        let (mut node, stream) = UnixStream::pair().unwrap();
        let (sink, mut reader) = tokio::io::duplex(LATE_BYTES / 10);
        let ended = CancellationToken::new();
        let task_ended = ended.clone();
        let copy = async move { copy_stream_to_std(stream, sink, false, &task_ended).await };
        let copying = tokio::spawn(copy);
        let sending = tokio::spawn(async move {
            node.write_all(&vec![b'x'; LATE_BYTES]).await.unwrap();
        });
        let reading = tokio::spawn(async move {
            let (mut count, mut chunk) = (0, vec![0; LATE_BYTES]);
            loop {
                tokio::time::sleep(3 * STREAM_DRAIN_TIMEOUT).await;
                match reader.read(&mut chunk).await.unwrap() {
                    0 => return count,
                    read => count += read,
                }
            }
        });
        let started = tokio::time::Instant::now();
        let status = finish_output(copying, &ended, Ok(0), &CancellationToken::new()).await;
        assert_eq!(status.unwrap(), 0);
        // Not before the reader has taken all but the last piece.
        assert!(started.elapsed() > 20 * STREAM_DRAIN_TIMEOUT);
        sending.await.unwrap();
        assert_eq!(reading.await.unwrap(), LATE_BYTES);
    }

    #[tokio::test(start_paused = true)]
    async fn output_whose_end_is_missing_is_not_success() {
        for (status, code) in [(0, 74), (3, 3)] {
            // The other end stays open and sends nothing.
            let (_node, stream) = UnixStream::pair().unwrap();
            let ended = CancellationToken::new();
            let copying = copy_output(stream, None, false, ended.clone());
            let copying = tokio::spawn(copying);
            // While the process runs, silence is no failure.
            tokio::time::sleep(3 * STREAM_DRAIN_TIMEOUT).await;
            assert!(!copying.is_finished());
            let started = tokio::time::Instant::now();
            let outcome =
                finish_output(copying, &ended, Ok(status), &CancellationToken::new()).await;
            assert_eq!(started.elapsed(), STREAM_DRAIN_TIMEOUT);
            assert_eq!(outcome.unwrap_or_else(|e| code_for(&e)), code);
        }
    }

    #[tokio::test]
    async fn an_interrupt_ends_the_wait_for_output() {
        let (_node, stream) = UnixStream::pair().unwrap();
        let ended = CancellationToken::new();
        let copying = tokio::spawn(copy_output(stream, None, false, ended.clone()));
        let cancel = CancellationToken::new();
        cancel.cancel();
        let outcome = finish_output(copying, &ended, Ok(0), &cancel).await;
        assert!(matches!(outcome, Err(Error::UserAborted)));
    }

    #[test]
    fn adapter_reference_parses_line_and_rex_json() {
        assert_eq!(
            parse_adapter_reference(b"sess-42\n".to_vec(), AdapterResult::Line).unwrap(),
            "sess-42"
        );
        assert_eq!(
            parse_adapter_reference(
                br#"{"session_id":"rex:99","extra":true}"#.to_vec(),
                AdapterResult::RexJson
            )
            .unwrap(),
            "rex:99"
        );
        assert!(parse_adapter_reference(b"\x1b[31m".to_vec(), AdapterResult::Line).is_err());
        assert!(parse_adapter_reference(b"  \n".to_vec(), AdapterResult::Line).is_err());
    }

    #[test]
    fn launch_rejects_no_wait_bootstrap_with_conflicting_flags() {
        let mut base = LaunchArgs {
            name: None,
            instance_type: None,
            market: None,
            disk: None,
            connect: false,
            wait_bootstrap: false,
            no_wait_bootstrap: true,
            dry_run: true,
            enrollment: None,
            machine: None,
            remote_job: None,
            space: None,
            ws: None,
            shared_write: false,
            lease_mode: None,
            site: None,
        };
        assert!(validate_launch_flags(&base).is_ok());

        base.wait_bootstrap = true;
        assert!(validate_launch_flags(&base).is_err());
        base.wait_bootstrap = false;

        base.connect = true;
        assert!(validate_launch_flags(&base).is_err());
        base.connect = false;

        base.space = Some("demo".into());
        assert!(validate_launch_flags(&base).is_err());
    }

    #[test]
    fn at_most_eight_nodes_are_named_to_choose_from() {
        let node = |n: usize| -> ProviderNode {
            serde_json::from_value(serde_json::json!({
                "provider": "mock", "scope": "lab", "node_id": format!("n-{n}"),
                "state": "running", "managed": true,
            }))
            .unwrap()
        };
        for (count, end) in [
            (2, "n-0 (Running), n-1 (Running)"),
            (CHOICES_SHOWN_MAX - 1, "n-6 (Running)"),
            (CHOICES_SHOWN_MAX, "n-7 (Running)"),
            (
                CHOICES_SHOWN_MAX + 1,
                "n-7 (Running) and 1 more in `kleya list`",
            ),
        ] {
            let nodes: Vec<_> = (0..count).map(node).collect();
            let text = choices(&nodes);
            assert!(text.ends_with(end), "{text}");
        }
    }

    #[test]
    fn protocol_constant_matches_spec() {
        assert_eq!(node_core::NODE_PROVIDER_PROTOCOL, "node-provider/v1");
    }
}
