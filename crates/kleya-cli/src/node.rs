//! Nodes capability commands (`kleya launch|list|connect|terminate` and `kleya node ...`)
//! over `node-provider/v1` stdio plugins and `kleyad.sock` bridged streams (zero `iroh`).

use crate::{
    bindings::BindingStore,
    bus::{resolve_bin_dir, resolve_runtime_paths, KleyadBus, LOCAL_REVISION},
    cap::map_core_error,
    clap_args::{
        Cli, ConnectArgs, EnrollmentArg, LaunchArgs, LeaseModeArg, ListArgs, Market, NodeCommand,
        NodeKindArg, ProviderCommand, TerminateArgs,
    },
    envelope::{print_json_list, ProviderPluginStatus},
    plugin::{
        build_provider_config, discover_node_providers, resolve_active_provider,
        resolve_node_provider_binary, NodeProviderClient,
    },
    space, update,
};
use aws_lc_rs::rand::{SecureRandom as _, SystemRandom};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use kleya_core::{
    model::market::MarketKind,
    remote::{Enrollment, FILE_MAX, FRAME_MAX},
    AlpnName, Blake3Digest, CapabilityName, Error, IrohEndpointId, ParsedConfig, PluginName,
    Result,
};
use kleya_ipc::{
    read_frame, write_frame, CoreFrame, HostBinding, HostBindingState, NodeKind, RestartMode,
    StreamDirection,
};
use nix::sys::termios::{self, SetArg, Termios};
use node_core::{
    AdapterResult, NodeFrame, NodeLaunchSpec, NodeRequest, Payload, ProviderNode, ProviderNodeId,
    RemoteArgv, RemoteJob, RemoteMachine, StreamRole, Sum, TerminalAdapter, TerminalSize,
    NODE_PROVIDER_PROTOCOL,
};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, IsTerminal as _, Read as _, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    net::UnixStream,
    process::Command,
};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

const WAIT_RUNNING_TIMEOUT_SECS: u32 = 600;
const COPY_BUF_BYTES: usize = 256 * 1024;
const ADAPTER_TIMEOUT: Duration = Duration::from_secs(30);

/// Dispatch `kleya node provider [list | enable | disable | update]`.
pub async fn run_provider(
    action: ProviderCommand,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let bin_dir = resolve_bin_dir(cfg)?;
    match action {
        ProviderCommand::List { json } => {
            let discovered = discover_node_providers(&bin_dir)?;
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
                    println!(
                        "{}\t{}\t{}\t{}",
                        s.provider,
                        s.version.as_deref().unwrap_or("-"),
                        modes.join(","),
                        s.binary_path
                    );
                }
            }
            Ok(0)
        }
        ProviderCommand::Enable { provider } => {
            let slug = PluginName::new(provider)?;
            let bin_name = format!("kleya-node-{slug}");
            let existing = bin_dir.join(&bin_name);
            let path = if existing.exists() {
                kleya_ipc::verify_trusted_bin_dir(&bin_dir)?;
                kleya_ipc::verify_trusted_executable(&bin_dir, &existing)?
            } else {
                update::install_named_binary(&bin_name, &bin_dir, cancel).await?
            };
            let mut client = NodeProviderClient::spawn(slug.clone(), &path)?;
            let info = client.describe_provider(cancel).await?;
            let _ = client.shutdown().await;
            println!(
                "enabled compute provider '{}' ({} {})",
                slug, info.protocol, info.version
            );
            Ok(0)
        }
        ProviderCommand::Disable { provider } => {
            let slug = PluginName::new(provider)?;
            println!(
                "disabled compute provider '{slug}' (cloud resources are unchanged; \
                 remove {}/kleya-node-{slug} to uninstall)",
                bin_dir.display()
            );
            Ok(0)
        }
        ProviderCommand::Update { provider } => {
            let targets: Vec<PluginName> = match provider {
                Some(raw) => vec![PluginName::new(raw)?],
                None => discover_node_providers(&bin_dir)?
                    .into_iter()
                    .map(|(p, _)| p)
                    .collect(),
            };
            for slug in targets {
                let bin_name = format!("kleya-node-{slug}");
                let path = update::install_named_binary(&bin_name, &bin_dir, cancel).await?;
                println!("updated compute provider '{slug}' ({})", path.display());
            }
            Ok(0)
        }
    }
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
            println!(
                "{}\t{}\t{:?}\t{}\t{}",
                n.node_id,
                n.name.as_deref().unwrap_or("-"),
                n.state,
                n.scope,
                n.summary.as_deref().unwrap_or("-"),
            );
        }
    }
    Ok(0)
}

/// Dispatch `kleya launch ...` including optional single-pass `--space` attachment.
pub async fn run_launch(
    args: &LaunchArgs,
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

    // Pre-validate local inputs before making any cloud API calls.
    let machine_bytes = match &args.machine {
        Some(path) => {
            let data = fs::read(path)?;
            let _ = RemoteMachine::parse(&data)?;
            Some(data)
        }
        None => None,
    };
    let job_bundle = match &args.remote_job {
        Some(path) => Some(load_job_bundle(path)?),
        None => None,
    };
    if args.connect && !args.dry_run && (!io::stdin().is_terminal() || !io::stdout().is_terminal())
    {
        return Err(Error::ConfigInvalid {
            reason: "a local terminal is required for --connect".into(),
        });
    }
    if let Some(space_name) = args.space.as_deref() {
        let _ = space::load_space_config(space_name)?;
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
        enabled_capabilities,
        dry_run: args.dry_run,
        provider_config: pcfg.clone(),
    };

    let (dry_run_summary, node_opt) = client.launch(spec, cancel).await?;
    if let Some(summary) = dry_run_summary {
        let _ = client.shutdown().await;
        println!("{summary}");
        return Ok(0);
    }
    let launched = node_opt.ok_or_else(|| {
        Error::Io(io::Error::other(
            "compute provider returned neither dry_run_summary nor node",
        ))
    })?;
    eprintln!(
        "launched: id={} name={} provider={} scope={}",
        launched.node_id,
        launched.name.as_deref().unwrap_or(&name),
        launched.provider,
        launched.scope
    );

    let pending = HostBinding {
        node_kind: infer_node_kind(&provider),
        provider: provider.clone(),
        scope: launched.scope.clone(),
        host_id: launched.node_id.as_str().to_owned(),
        nonce: nonce.clone(),
        delivery_key: delivery_key.clone(),
        controller: controller.clone(),
        node_endpoint: None,
        node_pqc: None,
        pairing_key: None,
        enrollment,
        state: HostBindingState::Pending,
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
    println!("ready: id={} name={handle}", running.node_id);

    if enrollment == Enrollment::Fingerprint {
        eprintln!(
            "fingerprint enrollment pending: obtain the Node's fingerprint out-of-band and run:\n  \
             kleya node enroll {handle} --fingerprint <64-HEX>"
        );
        return Ok(0);
    }

    let do_wait = args.wait_bootstrap
        || args.connect
        || args.space.is_some()
        || machine_bytes.is_some()
        || job_bundle.is_some();
    if !do_wait || args.no_wait_bootstrap {
        println!("connect with: kleya connect {handle}");
        return Ok(0);
    }

    let binding = store.resolve(running.node_id.as_str())?.unwrap_or(pending);
    if let Some(space_name) = args.space.as_deref() {
        let ws = args.ws.as_deref().unwrap_or("main");
        let lease_mode = to_space_lease_mode(args.lease_mode.unwrap_or(LeaseModeArg::Strict));
        space::attach_remote_space(
            cfg,
            space_name,
            &binding,
            Some(ws),
            None,
            lease_mode,
            24,
            cancel,
        )
        .await?;
    }
    if let Some(bytes) = machine_bytes {
        run_node_configure(cfg, &binding, &bytes, cancel).await?;
    }
    if let Some((job_bytes, script_bytes)) = job_bundle {
        let status =
            run_node_apply(cfg, &binding, &job_bytes, script_bytes.as_deref(), cancel).await?;
        if status != 0 {
            return Ok(status);
        }
    }
    if args.connect {
        return run_node_shell(cfg, &binding, cancel).await;
    }
    println!("connect with: kleya connect {handle}");
    Ok(0)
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

/// Dispatch `kleya terminate HANDLE [--yes]` with graceful Space lease release first.
pub async fn run_terminate(
    args: &TerminateArgs,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    if !args.yes && !crate::dispatch::confirm(&format!("terminate '{}'", args.handle))? {
        return Err(Error::UserAborted);
    }
    let store = BindingStore::open_default()?;
    let existing_binding = store.resolve(&args.handle)?;

    // Graceful Space lease release before terminating a paired Node.
    if let Some(ref binding) = existing_binding {
        if binding.state == HostBindingState::Paired {
            space::release_remote_spaces_best_effort(cfg, binding).await;
        }
    }

    let provider = resolve_active_provider(cli.provider.as_deref(), cfg)?;
    let binary = resolve_node_provider_binary(cfg, &provider)?;
    let pcfg = build_provider_config(
        cfg,
        &provider,
        cli.region.as_deref(),
        cli.profile.as_deref(),
    );
    let mut client = NodeProviderClient::spawn(provider, &binary)?;

    let target_id = if let Some(ref b) = existing_binding {
        ProviderNodeId::new(&b.host_id)?
    } else {
        resolve_provider_node_id(&mut client, &args.handle, &pcfg, cancel).await?
    };

    client.terminate(target_id.clone(), pcfg, cancel).await?;
    let _ = client.shutdown().await;
    let _ = store.remove(target_id.as_str())?;
    println!("terminated {target_id}");
    Ok(0)
}

/// Dispatch `kleya node <subcommand>`.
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
        } => run_node_enroll(cfg, &handle, &fingerprint, endpoint.as_deref(), node_kind).await,
        NodeCommand::Configure { handle, file } => {
            let bytes = fs::read(&file)?;
            let _ = RemoteMachine::parse(&bytes)?;
            let binding = resolve_binding_for_handle(&handle, cli, cfg, cancel).await?;
            run_node_configure(cfg, &binding, &bytes, cancel).await?;
            println!("configured {handle}");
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
            argv,
        } => {
            let argv = RemoteArgv::new(argv)?;
            let binding = resolve_binding_for_handle(&handle, cli, cfg, cancel).await?;
            if let Some(space_name) = space_opt.as_deref() {
                space::attach_remote_space(
                    cfg,
                    space_name,
                    &binding,
                    ws.as_deref(),
                    None,
                    space_core::model::LeaseMode::Strict,
                    24,
                    cancel,
                )
                .await?;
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
                run_local_terminal_adapter(&adapter_path, &handle, &argv).await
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
        NodeCommand::Update { handle, binary } => {
            let binding = resolve_binding_for_handle(&handle, cli, cfg, cancel).await?;
            run_node_update(cfg, &binding, binary.as_deref(), cancel).await
        }
        NodeCommand::Revoke { handle } => {
            let binding = resolve_binding_for_handle(&handle, cli, cfg, cancel).await?;
            run_node_revoke(cfg, &binding).await
        }
    }
}

async fn run_node_enroll(
    cfg: &ParsedConfig,
    handle: &str,
    fingerprint_hex: &str,
    endpoint_hex: Option<&str>,
    node_kind: NodeKindArg,
) -> Result<i32> {
    let fp = Blake3Digest::new(fingerprint_hex)?;
    let store = BindingStore::open_default()?;
    let paths = resolve_runtime_paths()?;
    let mut bus = KleyadBus::connect_or_start(cfg, &paths).await?;
    let host_info = bus.host_info().await?;

    let mut binding = if let Some(existing) = store.resolve(handle)? {
        existing
    } else {
        let ep_str = endpoint_hex.ok_or_else(|| Error::ConfigInvalid {
            reason: format!(
                "no pending launch for '{handle}'; pass --endpoint <64-HEX> to enroll a manual Node"
            ),
        })?;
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
            nonce: random_digest()?,
            delivery_key: None,
            controller: host_info.endpoint_id,
            node_endpoint: Some(IrohEndpointId::new(ep_str)?),
            node_pqc: Some(fp.clone()),
            pairing_key: Some(random_digest()?),
            enrollment: Enrollment::Fingerprint,
            state: HostBindingState::Paired,
        }
    };

    if binding.state == HostBindingState::Pending {
        let ep_str = endpoint_hex.ok_or_else(|| Error::ConfigInvalid {
            reason: "pass --endpoint <64-HEX> with --fingerprint to pin the Node endpoint".into(),
        })?;
        binding.node_endpoint = Some(IrohEndpointId::new(ep_str)?);
        binding.node_pqc = Some(fp);
        binding.pairing_key = Some(random_digest()?);
        binding.state = HostBindingState::Paired;
    }
    store.save(&binding, Some(handle))?;
    println!("enrolled node '{}' (host_id={})", handle, binding.host_id);
    Ok(0)
}

async fn run_node_revoke(cfg: &ParsedConfig, binding: &HostBinding) -> Result<i32> {
    let paths = resolve_runtime_paths()?;
    let mut bus = KleyadBus::connect_or_start(cfg, &paths).await?;
    let reply = bus.remote_core(binding.clone(), CoreFrame::Revoke).await?;
    if let CoreFrame::Error { code, reason } = reply {
        return Err(map_core_error(code, &reason));
    }
    let mut revoked = binding.clone();
    revoked.state = HostBindingState::Revoked;
    let store = BindingStore::open_default()?;
    store.save(&revoked, None)?;
    println!("revoked node '{}'", binding.host_id);
    Ok(0)
}

async fn run_node_update(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    binary: Option<&Path>,
    cancel: &CancellationToken,
) -> Result<i32> {
    let bin_path = match binary {
        Some(p) => p.to_path_buf(),
        None => {
            let bin_dir = resolve_bin_dir(cfg)?;
            let candidate = bin_dir.join("kleya-noded");
            if !candidate.exists() {
                return Err(Error::ConfigInvalid {
                    reason:
                        "pass --binary <FILE> or install kleya-noded via: kleya cap enable nodes"
                            .into(),
                });
            }
            candidate
        }
    };
    let bytes = fs::read(&bin_path)?;
    if bytes.is_empty() {
        return Err(Error::ConfigInvalid {
            reason: "node update binary is empty".into(),
        });
    }
    let digest = Blake3Digest::from_bytes(blake3::hash(&bytes).as_bytes());
    let paths = resolve_runtime_paths()?;
    let mut bus = KleyadBus::connect_or_start(cfg, &paths).await?;
    let frame = CoreFrame::InstallCapability {
        capability: CapabilityName::new("nodes")?,
        size: bytes.len() as u64,
        blake3: digest,
        revision: LOCAL_REVISION.to_owned(),
        restart_mode: RestartMode::RestartUnit,
    };
    let reply = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(Error::UserAborted),
        res = bus.remote_core(binding.clone(), frame) => res?,
    };
    match reply {
        CoreFrame::Ok => {
            println!("updated kleya-noded on {}", binding.host_id);
            Ok(0)
        }
        CoreFrame::Error { code, reason } => Err(map_core_error(code, &reason)),
        _ => Err(Error::Io(io::Error::other(
            "unexpected reply to InstallCapability",
        ))),
    }
}

async fn open_node_control_session(
    cfg: &ParsedConfig,
    binding: &HostBinding,
) -> Result<(KleyadBus, String, UnixStream)> {
    let peer = binding
        .node_endpoint
        .clone()
        .ok_or_else(|| Error::ConfigInvalid {
            reason: format!("node '{}' is not paired yet", binding.host_id),
        })?;
    let paths = resolve_runtime_paths()?;
    let mut bus = KleyadBus::connect_or_start(cfg, &paths).await?;
    let session = bus
        .dial_peer(peer, AlpnName::node_v1(), None, None, Vec::new())
        .await?;
    let (_stream_id, _token, ctrl) = bus
        .open_and_claim_stream(&session.session_id, StreamDirection::Bi, None)
        .await?;
    Ok((bus, session.session_id, ctrl))
}

async fn run_node_configure(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    machine_bytes: &[u8],
    cancel: &CancellationToken,
) -> Result<()> {
    let (mut bus, session_id, mut ctrl) = open_node_control_session(cfg, binding).await?;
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
            "unexpected node configure reply: {other:?}"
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
    let (mut bus, session_id, mut ctrl) = open_node_control_session(cfg, binding).await?;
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
            NodeFrame::Step { step } => eprintln!("step {step}"),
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
    let (mut bus, session_id, mut ctrl) = open_node_control_session(cfg, binding).await?;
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
    let (mut bus, session_id, mut ctrl) = open_node_control_session(cfg, binding).await?;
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

async fn pump_interactive_session(
    bus: &mut KleyadBus,
    session_id: &str,
    ctrl: &mut UnixStream,
    pty: bool,
    _zstd: bool,
    cancel: &CancellationToken,
) -> Result<i32> {
    let (_, _, mut input_stream) = bus
        .open_and_claim_stream(
            session_id,
            StreamDirection::Uni,
            Some(StreamRole::Input.as_u8()),
        )
        .await?;
    let stdin_task = tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        let _ = tokio::io::copy(&mut stdin, &mut input_stream).await;
        let _ = input_stream.shutdown().await;
    });

    let mut winch = if pty {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change()).ok()
    } else {
        None
    };

    let status = loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let _ = write_frame(ctrl, &NodeFrame::Cancel).await;
                break Err(Error::UserAborted);
            }
            Some(()) = async {
                match winch.as_mut() {
                    Some(sig) => sig.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Ok(size) = terminal_dimensions() {
                    let _ = write_frame(ctrl, &NodeFrame::Resize { size }).await;
                }
            }
            frame = read_frame::<NodeFrame, _>(ctrl) => {
                match frame? {
                    NodeFrame::Finished { status } => break Ok(status),
                    NodeFrame::Invalid { reason } => break Err(Error::ConfigInvalid { reason }),
                    NodeFrame::Failed { reason } => break Err(Error::Io(io::Error::other(reason))),
                    _ => {}
                }
            }
        }
    };
    stdin_task.abort();
    let _ = bus.close_session(session_id).await;
    status
}

async fn run_remote_terminal(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    argv: RemoteArgv,
    cancel: &CancellationToken,
) -> Result<i32> {
    let (mut bus, session_id, mut ctrl) = open_node_control_session(cfg, binding).await?;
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
            println!("{reference}");
            Ok(0)
        }
        NodeFrame::Invalid { reason } => Err(Error::ConfigInvalid { reason }),
        NodeFrame::Failed { reason } => Err(Error::Io(io::Error::other(reason))),
        other => Err(Error::Io(io::Error::other(format!(
            "unexpected terminal response: {other:?}"
        )))),
    }
}

async fn run_local_terminal_adapter(
    adapter_path: &Path,
    handle: &str,
    argv: &RemoteArgv,
) -> Result<i32> {
    let bytes = fs::read(adapter_path)?;
    let adapter = TerminalAdapter::parse(&bytes)?;
    let mut cmd = Command::new(adapter.launch.program());
    cmd.args(adapter.launch.args())
        .arg(std::env::current_exe()?)
        .args(["node", "harness", "--pty", handle, "--"])
        .args(argv.as_slice());
    let reference = launch_adapter_command(cmd, adapter.result).await?;
    println!("{reference}");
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

#[allow(clippy::too_many_arguments)]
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
    if dest.exists() && !force && !dest.is_dir() {
        return Err(Error::ConfigInvalid {
            reason: "destination exists, pass --force to replace it".into(),
        });
    }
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
    let parent = final_path.parent().unwrap_or_else(|| Path::new("."));
    let mut part_path = final_path.clone();
    if resume {
        let mut n = final_path
            .file_name()
            .ok_or_else(|| Error::ConfigInvalid {
                reason: "destination has no file name".into(),
            })?
            .to_owned();
        n.push(".kleya-part");
        part_path = final_path.with_file_name(n);
    }
    let existing_resume = if resume && part_path.exists() {
        Some(hash_file_prefix(&part_path)?)
    } else {
        None
    };

    let (mut bus, session_id, mut ctrl) = open_node_control_session(cfg, binding).await?;
    let op_id = random_digest()?;
    write_frame(
        &mut ctrl,
        &NodeFrame::Start {
            id: op_id.as_str().to_owned(),
            request: NodeRequest::Fetch {
                path: remote.to_owned(),
                resume: existing_resume.as_ref().map(|(_, s)| s.clone()),
                zstd,
            },
        },
    )
    .await?;

    let NodeFrame::File { mode, offset, .. } = read_frame_cancellable(&mut ctrl, cancel).await?
    else {
        let _ = bus.close_session(&session_id).await;
        return Err(Error::Io(io::Error::other("unexpected node copy header")));
    };

    let (_, _, raw_stream) = bus
        .open_and_claim_stream(
            &session_id,
            StreamDirection::Uni,
            Some(StreamRole::Fetch.as_u8()),
        )
        .await?;
    let mut reader: Box<dyn AsyncRead + Unpin> = if zstd {
        Box::new(async_compression::tokio::bufread::ZstdDecoder::new(
            tokio::io::BufReader::new(raw_stream),
        ))
    } else {
        Box::new(raw_stream)
    };

    let (mut tmp, mut hasher, mut total) =
        if let Some((h, s)) = existing_resume.filter(|(_, s)| s.size == offset) {
            let f = OpenOptions::new().append(true).open(&part_path)?;
            (None, (f, h), offset)
        } else {
            let t = tempfile::Builder::new()
                .prefix(".kleya-copy-")
                .tempfile_in(parent)?;
            let f = t.as_file().try_clone()?;
            (Some(t), (f, blake3::Hasher::new()), 0u64)
        };

    let mut buf = vec![0u8; COPY_BUF_BYTES];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.0.write_all(&buf[..n])?;
        hasher.1.update(&buf[..n]);
        total += n as u64;
    }
    hasher.0.sync_all()?;
    let actual = Sum {
        size: total,
        blake3: hasher.1.finalize().to_hex().to_string(),
    };

    let NodeFrame::Sent { sum: expected } = read_frame_cancellable(&mut ctrl, cancel).await? else {
        let _ = bus.close_session(&session_id).await;
        return Err(Error::Io(io::Error::other("missing Sent frame from node")));
    };
    let _ = bus.close_session(&session_id).await;
    if actual != expected {
        return Err(Error::Io(io::Error::other(
            "copy failed BLAKE3 verification; destination left unchanged",
        )));
    }
    if let Some(t) = tmp.take() {
        fs::set_permissions(t.path(), fs::Permissions::from_mode(mode & 0o777))?;
        t.persist(&final_path).map_err(|e| Error::Io(e.error))?;
    } else {
        fs::set_permissions(&part_path, fs::Permissions::from_mode(mode & 0o777))?;
        fs::rename(&part_path, &final_path)?;
    }
    println!("copied {} bytes blake3={}", actual.size, actual.blake3);
    Ok(0)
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
    let mut file = OpenOptions::new()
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
    let mode = meta.mode() & 0o777;

    let (mut bus, session_id, mut ctrl) = open_node_control_session(cfg, binding).await?;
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

    let NodeFrame::File { offset: 0, .. } = read_frame_cancellable(&mut ctrl, cancel).await? else {
        let _ = bus.close_session(&session_id).await;
        return Err(Error::Io(io::Error::other("remote refused upload")));
    };

    let (_, _, raw_stream) = bus
        .open_and_claim_stream(
            &session_id,
            StreamDirection::Uni,
            Some(StreamRole::Store.as_u8()),
        )
        .await?;
    let mut writer: Box<dyn AsyncWrite + Unpin> = if zstd {
        Box::new(async_compression::tokio::write::ZstdEncoder::new(
            raw_stream,
        ))
    } else {
        Box::new(raw_stream)
    };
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
            println!("copied {} bytes blake3={}", sum.size, sum.blake3);
            Ok(0)
        }
        NodeFrame::Invalid { reason } => Err(Error::ConfigInvalid { reason }),
        NodeFrame::Failed { reason } => Err(Error::Io(io::Error::other(reason))),
        other => Err(Error::Io(io::Error::other(format!(
            "unexpected upload completion frame: {other:?}"
        )))),
    }
}

fn hash_file_prefix(path: &Path) -> Result<(blake3::Hasher, Sum)> {
    let mut file = File::open(path)?;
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
        hasher,
        Sum {
            size,
            blake3: digest,
        },
    ))
}

async fn read_frame_cancellable(
    ctrl: &mut UnixStream,
    cancel: &CancellationToken,
) -> Result<NodeFrame> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Error::UserAborted),
        frame = read_frame(ctrl) => frame,
    }
}

/// Resolve a handle to a `HostBinding`, checking local paired bindings first
/// (so bare-metal/macOS Nodes need ZERO cloud provider plugins!) before consulting a provider.
pub async fn resolve_binding_for_handle(
    handle: &str,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<HostBinding> {
    let store = BindingStore::open_default()?;
    if let Some(binding) = store.resolve(handle)? {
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
    let mut client = NodeProviderClient::spawn(provider, &binary)?;
    let node_id = resolve_provider_node_id(&mut client, handle, &pcfg, cancel).await?;
    let _ = client.shutdown().await;
    store
        .resolve(node_id.as_str())?
        .ok_or_else(|| Error::InstanceNotFound {
            name: handle.to_owned(),
            region: "local-bindings".into(),
        })
}

async fn resolve_provider_node_id(
    client: &mut NodeProviderClient,
    handle: &str,
    pcfg: &serde_json::Value,
    cancel: &CancellationToken,
) -> Result<ProviderNodeId> {
    if let Ok(id) = ProviderNodeId::new(handle) {
        if client
            .describe(id.clone(), pcfg.clone(), cancel)
            .await
            .is_ok()
        {
            return Ok(id);
        }
    }
    let matches: Vec<ProviderNode> = client
        .list(Some(handle.to_owned()), pcfg.clone(), cancel)
        .await?;
    match matches.as_slice() {
        [one] => Ok(one.node_id.clone()),
        [] => Err(Error::InstanceNotFound {
            name: handle.to_owned(),
            region: "provider".into(),
        }),
        many => Err(Error::ConfigInvalid {
            reason: format!("ambiguous handle '{handle}' matched {} nodes", many.len()),
        }),
    }
}

fn load_job_bundle(path: &Path) -> Result<(Vec<u8>, Option<Vec<u8>>)> {
    let job_bytes = fs::read(path)?;
    let job = RemoteJob::parse(&job_bytes)?;
    let script_bytes = if let Some(rel) = &job.script {
        let base = path.parent().unwrap_or_else(|| Path::new("."));
        let bytes = fs::read(base.join(rel))?;
        if bytes.len() > FILE_MAX {
            return Err(Error::ConfigInvalid {
                reason: "job script exceeds 1 MiB limit".into(),
            });
        }
        Some(bytes)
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
        LeaseModeArg::Advisory => space_core::model::LeaseMode::Advisory,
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

/// Helper to seal an enrollment secret via `NodeProviderClient` (used during secret enrollment).
#[allow(dead_code)]
pub async fn seal_enrollment_secret(
    client: &mut NodeProviderClient,
    delivery_key: &str,
    host_id: &ProviderNodeId,
    nonce: &Blake3Digest,
    controller: &IrohEndpointId,
    node_endpoint: &IrohEndpointId,
    pcfg: serde_json::Value,
    cancel: &CancellationToken,
) -> Result<(Zeroizing<[u8; 32]>, String)> {
    let mut secret = Zeroizing::new([0u8; 32]);
    SystemRandom::new()
        .fill(secret.as_mut())
        .map_err(|_| Error::Io(io::Error::other("OS CSPRNG failed")))?;
    let secret_b64 = Zeroizing::new(B64.encode(secret.as_slice()));
    let envelope = client
        .enrollment_seal(
            delivery_key.to_owned(),
            host_id.clone(),
            nonce.as_str().to_owned(),
            controller.as_str().to_owned(),
            node_endpoint.as_str().to_owned(),
            secret_b64.to_string(),
            pcfg,
            cancel,
        )
        .await?;
    Ok((secret, envelope))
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
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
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
    fn protocol_constant_matches_spec() {
        assert_eq!(NODE_PROVIDER_PROTOCOL, "node-provider/v1");
    }
}
