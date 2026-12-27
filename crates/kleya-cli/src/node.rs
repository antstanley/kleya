//! Nodes capability commands (`kleya launch|list|connect|terminate` and `kleya node ...`)
//! over `node-provider/v1` stdio plugins and `kleyad.sock` bridged streams (zero `iroh`).

use crate::{
    bindings::{can_be_of, read_bounded_file, refuse_other_endpoint, refuse_revoked, BindingStore},
    bus::{
        invalid_reply, is_invalid_reply, read_next_frame_from, resolve_bin_dir,
        resolve_runtime_paths, KleyadBus, LOCAL_REVISION,
    },
    caller::Kleya,
    cap::map_core_error,
    clap_args::{
        Cli, ConnectArgs, EnrollmentArg, LaunchArgs, LeaseModeArg, ListArgs, Market, NodeCommand,
        NodeKindArg, ProgramSecrets, ProviderCommand, SessionLimit,
    },
    envelope::{print_json_list, ProviderPluginStatus},
    interrupt::{give_way, told_apart, wait_or_cancel},
    launch_rest::Step,
    launch_wait::{self, pair_and_wait, Progress, WaitEnd},
    library::LaunchLibrary,
    memory::{SessionEnd, Unsaid},
    missing_nodes,
    node_control::{of_file, Control},
    node_names, node_revoke,
    node_secrets::{
        ask_for_launch, deliver, or_say_left_out, secrets_for, secrets_named, LaunchSecrets,
    },
    node_session::{mismatch_allowed, open_session_to_run, open_verified_node_session},
    node_update::{self, UpdateFiles},
    output,
    plugin::{
        build_provider_config, discover_node_providers, resolve_active_provider,
        resolve_node_provider_binary, Described, NodeProviderClient,
    },
    session::{ForRun, Named},
    setup::{self, Asked},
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
    limits::LOST_OUTPUT_PAUSE_MILLIS,
    model::{instance::InstanceId, market::MarketKind},
    remote::{Enrollment, MemorySize, FILE_MAX, FRAME_MAX},
    Blake3Digest, Error, IrohEndpointId, ParsedConfig, PluginName, Result,
};
use kleya_ipc::{
    CoreFrame, FrameReader, HostBinding, HostBindingState, NodeKind, RemoteCoreOptions,
    StreamDirection,
};
use nix::sys::termios::{self, SetArg, Termios};
use node_core::{
    is_valid_node_name, AdapterResult, NodeFrame, NodeLaunchSpec, NodeRequest, Payload,
    ProviderNode, ProviderNodeId, RemoteArgv, RemoteJob, RemoteMachine, StreamRole, Sum,
    TerminalAdapter, TerminalSize,
};
use space_core::model::SiteLabel;
use std::{
    fs::{self, File, OpenOptions},
    future::Future,
    io::{self, ErrorKind, IsTerminal as _, Read as _, Seek as _, SeekFrom, Write as _},
    os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader},
    net::UnixStream,
    process::Command,
    signal::unix::{signal, Signal, SignalKind},
    sync::watch,
    time::Instant,
};
use tokio_util::{sync::CancellationToken, task::AbortOnDropHandle};

/// Most Nodes that are named if a name fits several.
const CHOICES_SHOWN_MAX: usize = 8;
/// Status of a process that a signal ended, without the number of the signal.
const SIGNAL_STATUS_BASE: i32 = 128;
const WAIT_RUNNING_TIMEOUT_SECS: u32 = 600;
const STREAM_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const LOST_OUTPUT_PAUSE: Duration = Duration::from_millis(LOST_OUTPUT_PAUSE_MILLIS);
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

/// Dispatch `kleya node provider [list | enable | disable | update | setup | teardown]`.
pub async fn run_provider(
    action: ProviderCommand,
    cli: &Cli,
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
        ProviderCommand::Setup(args) => setup::run(Asked::setup(&args)?, cli, cfg, cancel).await,
        ProviderCommand::Teardown(args) => {
            setup::run(Asked::teardown(&args)?, cli, cfg, cancel).await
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
    let pcfg = build_provider_config(cfg, &provider);
    let mut client = NodeProviderClient::spawn(provider.clone(), &binary)?;
    let nodes = client.list(None, pcfg, cancel).await?;
    let _ = client.shutdown().await;
    let missing = missing_nodes::hint(&provider, &nodes);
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
    if let Some(missing) = missing {
        output::hint(missing);
    }
    Ok(0)
}

fn validate_launch_flags(args: &LaunchArgs) -> Result<()> {
    // `NodeLaunchSpec` says the same, but only after `kleyad`, the provider and the operator were
    // asked.
    if args
        .name
        .as_deref()
        .is_some_and(|name| !is_valid_node_name(name))
    {
        return Err(Error::ConfigInvalid {
            reason: "node name must match ^[a-z0-9][a-z0-9-]{0,62}$".into(),
        });
    }
    if args.no_wait_bootstrap
        && (args.wait_bootstrap
            || args.connect
            || args.space.is_some()
            || args.machine.is_some()
            || args.library.is_some()
            || args.remote_job.is_some())
    {
        return Err(Error::ConfigInvalid {
            reason: "--no-wait-bootstrap cannot be combined with --wait-bootstrap, --connect, \
                     --space, --machine, --library, or --remote-job"
                .into(),
        });
    }
    if !args.secrets.presets.is_empty() {
        let by_fingerprint = matches!(args.enrollment, Some(EnrollmentArg::Fingerprint));
        if by_fingerprint || !(args.connect || args.remote_job.is_some()) {
            return Err(Error::ConfigInvalid {
                reason: "--preset gives secrets to the job of --remote-job and the shell of \
                         --connect; this launch starts neither"
                    .into(),
            });
        }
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
pub async fn run_launch(
    args: &LaunchArgs,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let started = Instant::now();
    validate_launch_flags(args)?;
    let library = LaunchLibrary::choose(args, cfg)?;
    let ended = launch_and_set_up(args, cli, cfg, library.as_ref(), started, cancel).await;
    if let Some(library) = &library {
        library.say_if_left_out(args, cfg);
    }
    ended
}

/// Start a Node, and set it up as `args` say.
#[allow(clippy::too_many_lines)]
async fn launch_and_set_up(
    args: &LaunchArgs,
    cli: &Cli,
    cfg: &ParsedConfig,
    library: Option<&LaunchLibrary>,
    started: Instant,
    cancel: &CancellationToken,
) -> Result<i32> {
    let provider = resolve_active_provider(cli.provider.as_deref(), cfg)?;
    let binary = resolve_node_provider_binary(cfg, &provider)?;
    let pcfg = build_provider_config(cfg, &provider);

    let machine_bytes = match &args.machine {
        Some(path) => {
            let data = read_bounded_file(path, FILE_MAX)?;
            let machine = RemoteMachine::parse(&data)?;
            if let Some(library) = library {
                library.check_machine(&machine)?;
            }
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
    node_names::refuse_known_here(&name)?;
    // The sources and the consent come before anything that costs money.
    let named = secrets_named(&args.secrets.presets, args.space.as_deref(), cfg)?;
    let plan = named.as_ref().map(Named::plan).transpose()?;
    let consented = match &plan {
        Some(plan) if !args.dry_run => {
            let node = (name.as_str(), enrollment);
            Some(ask_for_launch(plan, args, node, cancel).await?)
        }
        _ => None,
    };
    let nonce = random_digest()?;

    let release_artifacts = update::first_boot::release_artifacts(&provider, &pcfg, LOCAL_REVISION);
    let release_artifacts = wait_or_cancel(&name, cancel, release_artifacts).await?;

    let waits = enrollment == Enrollment::Secret && !args.no_wait_bootstrap;
    let controller = launch_controller(cfg, args.dry_run, waits);
    let controller = wait_or_cancel(&name, cancel, controller).await?;

    let mut client = NodeProviderClient::spawn(provider.clone(), &binary)?;
    // Nobody else types a name that is made up.
    if args.name.is_some() {
        node_names::refuse_known_at(&mut client, &provider, &name, &pcfg, cancel).await?;
    }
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
        enabled_capabilities: capabilities_of(cfg, args.space.is_some()),
        release_artifacts,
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
    if let Some(library) = library {
        library.node_started(launched.name.as_deref().unwrap_or(&name));
    }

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
    // Another launch on this host can have been faster.
    let handle = if store.save(&pending, Some(&name))? {
        name
    } else {
        output::hint(format_args!(
            "the name '{name}' was taken on this host while the Node started: it is known here \
             only as {}",
            pending.host_id
        ));
        pending.host_id.clone()
    };

    let running = client
        .wait_running(
            launched.node_id.clone(),
            WAIT_RUNNING_TIMEOUT_SECS,
            pcfg.clone(),
            cancel,
        )
        .await?;
    let _ = client.shutdown().await;

    let started = Started {
        node: &running,
        handle: &handle,
        since: started,
    };
    if enrollment == Enrollment::Fingerprint {
        started.say_how_to_enroll()?;
        return Ok(0);
    }
    if args.no_wait_bootstrap {
        started.say("running")?;
        started.say_how_to_connect()?;
        return Ok(0);
    }
    let setup = Setup {
        machine: machine_bytes.as_deref(),
        library,
        job: job_bundle.as_ref(),
        secrets: LaunchSecrets {
            args,
            cfg,
            handle: started.handle,
            consented: consented.as_ref(),
        },
    };
    let host_id = pending.host_id.clone();
    finish_launch_bootstrap(args, cfg, &store, pending, pcfg, &started, &setup, cancel)
        .await
        .map_err(|e| map_launch_wait_cancel(told_apart(e, &host_id, cancel), &host_id))
}

/// The capabilities of a new Node: those of the configuration, and `spaces` if it gets a Space.
fn capabilities_of(cfg: &ParsedConfig, with_space: bool) -> Vec<String> {
    let configured = cfg.enabled_capabilities.iter();
    let mut names: Vec<String> = configured.map(|c| c.as_str().to_owned()).collect();
    if with_space && !names.iter().any(|name| name == "spaces") {
        names.push("spaces".into());
    }
    names
}

/// The endpoint of this host, whose `kleyad` a launch needs if it `waits` for its Node.
async fn launch_controller(
    cfg: &ParsedConfig,
    dry_run: bool,
    waits: bool,
) -> Result<IrohEndpointId> {
    let paths = resolve_runtime_paths()?;
    if dry_run {
        return match KleyadBus::connect_existing(&paths).await? {
            Some(mut bus) => Ok(bus.host_info().await?.endpoint_id),
            None => IrohEndpointId::new("0".repeat(64)),
        };
    }
    let mut bus = KleyadBus::connect_or_start(cfg, &paths).await?;
    let info = if waits && !mismatch_allowed() {
        // Another one would refuse every session with the Node that this launch waits for.
        bus.require_own_revision().await?
    } else {
        bus.host_info().await?
    };
    Ok(info.endpoint_id)
}

/// A Node that this command has launched and that now runs.
struct Started<'a> {
    node: &'a ProviderNode,
    /// How the operator names it.
    handle: &'a str,
    /// When the command began.
    since: Instant,
}

impl Started<'_> {
    /// Print the line that scripts read.
    fn say(&self, state: &str) -> Result<()> {
        let (id, name) = (&self.node.node_id, self.handle);
        output::line(format_args!("{state}: id={id} name={name}"))
    }

    fn say_how_to_enroll(&self) -> Result<()> {
        // The hints are shown whether or not anybody reads this.
        let shown = self.say("running");
        output::hint(
            "fingerprint enrollment pending: obtain the Node's fingerprint out-of-band and run:",
        );
        output::hint(format_args!(
            "  {Kleya} node enroll {} --fingerprint <64-HEX>",
            self.handle
        ));
        shown
    }

    fn say_how_to_connect(&self) -> Result<()> {
        output::line(format_args!(
            "connect with: {Kleya} connect {}",
            self.handle
        ))
    }
}

/// What a new Node gets when it is ready, apart from a Space.
struct Setup<'a> {
    machine: Option<&'a [u8]>,
    library: Option<&'a LaunchLibrary>,
    job: Option<&'a (Vec<u8>, Option<Vec<u8>>)>,
    secrets: LaunchSecrets<'a>,
}

/// Wait until the Node is ready, say so and set it up.
#[allow(clippy::too_many_arguments)] // Each comes from another part of the command.
async fn finish_launch_bootstrap(
    args: &LaunchArgs,
    cfg: &ParsedConfig,
    store: &BindingStore,
    pending: HostBinding,
    pcfg: serde_json::Value,
    started: &Started<'_>,
    setup: &Setup<'_>,
    cancel: &CancellationToken,
) -> Result<i32> {
    let host_id = pending.host_id.clone();
    let mut progress = Progress::node_runs(started.since);
    let handle = started.handle;
    let waited =
        async { Ok(pair_and_wait(cfg, store, pending, pcfg, handle, &mut progress).await) };
    let binding = match wait_or_cancel(&host_id, cancel, waited).await? {
        Ok(binding) => binding,
        Err(WaitEnd::Failed(e)) => return Err(e),
        Err(WaitEnd::GaveUp {
            error,
            can_examine,
            possible_cause,
        }) => {
            let cause = possible_cause.as_deref();
            return Ok(launch_wait::explain(&error, handle, can_examine, cause));
        }
    };
    // The Node is set up whether or not anybody reads this.
    let shown = started.say("ready");
    let status = set_up_node(args, cfg, &binding, setup, cancel).await?;
    if status != 0 {
        return Ok(status);
    }
    shown?;
    if !args.connect {
        started.say_how_to_connect()?;
    }
    Ok(0)
}

/// Attach the Space, apply the machine settings, attach the Library, run the job and open the
/// shell that `args` ask for, and return the exit code.
async fn set_up_node(
    args: &LaunchArgs,
    cfg: &ParsedConfig,
    binding: &HostBinding,
    setup: &Setup<'_>,
    cancel: &CancellationToken,
) -> Result<i32> {
    assert_eq!(binding.state, HostBindingState::Paired);
    let host_id = &binding.host_id;
    if let Some(space_name) = args.space.as_deref() {
        output::hint(format_args!("attaching space '{space_name}'"));
        let mode = to_space_lease_mode(args.lease_mode.unwrap_or(LeaseModeArg::Strict));
        let scope = Scope::to_enter(args.ws.as_deref(), args.shared_write)?;
        let mut options = AttachOptions::to_enter(scope, args.site.clone());
        options.lease_mode = Some(mode);
        space::attach_new_node(cfg, space_name, binding, &options, cancel).await?;
    }
    if let Some(library) = setup.library {
        library.reached(Step::Machine);
    }
    if let Some(bytes) = setup.machine {
        output::hint("applying machine settings");
        let configure = run_node_configure(cfg, binding, bytes);
        wait_or_cancel(host_id, cancel, configure).await?;
    }
    if let Some(library) = setup.library {
        library.reached(Step::Library);
        let node = (setup.secrets.handle, binding);
        library.attach(args, cfg, node, cancel).await?;
    }
    if let Some((job_bytes, script_bytes)) = setup.job {
        output::hint("running the job");
        let secrets = setup.secrets.issue(binding, true)?;
        let job = (job_bytes.as_slice(), script_bytes.as_deref());
        let apply = run_node_apply(cfg, binding, job, None, secrets);
        let status = wait_or_cancel(host_id, cancel, apply).await?.of_command()?;
        if status != 0 {
            return Ok(status);
        }
    }
    if args.connect {
        let secrets = setup.secrets.issue(binding, false)?;
        let Some(space) = args.space.as_deref() else {
            let shell = run_node_shell(cfg, binding, None, false, secrets);
            return Ok(wait_or_cancel(host_id, cancel, shell).await?.of_shell());
        };
        let own = secrets.as_ref().map_or_else(Vec::new, ForRun::variables);
        let shell = space::enter::remote_argv(space, args.ws.as_deref(), &own, &[])?;
        let mode = RunMode {
            pty: true,
            ..RunMode::default()
        };
        let run = run_node_exec(cfg, binding, shell, mode, secrets);
        return Ok(wait_or_cancel(host_id, cancel, run).await?.of_shell());
    }
    Ok(0)
}

fn map_launch_wait_cancel(err: Error, host_id: &str) -> Error {
    match err {
        Error::NodeWaitCancelled { .. } => InstanceId::new(host_id).map_or_else(
            |_| Error::NodeWaitCancelled {
                node: host_id.to_owned(),
            },
            |instance| Error::Cancelled { instance },
        ),
        other => other,
    }
}

/// Dispatch `kleya connect HANDLE`.
pub async fn run_connect(
    args: &ConnectArgs,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let named = secrets_named(&args.secrets.presets, None, cfg)?;
    let mut binding = resolve_for_session(&args.handle, cli, cfg, cancel).await?;
    let node = (args.handle.as_str(), &mut binding);
    let secrets = secrets_for(named.as_ref(), cfg, node, "one shell", cancel).await?;
    let (memory, ignore) = (args.limit.memory, args.ignore_readiness);
    let shell = run_node_shell(cfg, &binding, memory, ignore, secrets);
    let end = wait_or_cancel(&args.handle, cancel, shell).await?;
    Ok(end.of_shell())
}

/// What every command has from its start.
#[derive(Clone, Copy)]
struct Caller<'a> {
    cli: &'a Cli,
    cfg: &'a ParsedConfig,
    cancel: &'a CancellationToken,
}

impl Caller<'_> {
    async fn resolve(self, handle: &str) -> Result<HostBinding> {
        resolve_for_session(handle, self.cli, self.cfg, self.cancel).await
    }
}

/// Dispatch `kleya node apply HANDLE FILE`.
async fn run_apply(
    caller: Caller<'_>,
    handle: &str,
    file: &Path,
    limit: SessionLimit,
    secrets: &ProgramSecrets,
) -> Result<i32> {
    let Caller { cfg, cancel, .. } = caller;
    let (job_bytes, script_bytes) = load_job_bundle(file)?;
    let named = secrets_named(&secrets.presets, None, cfg)?;
    let mut binding = caller.resolve(handle).await?;
    let node = (handle, &mut binding);
    let secrets = secrets_for(named.as_ref(), cfg, node, "one job", cancel).await?;
    let job = (job_bytes.as_slice(), script_bytes.as_deref());
    let apply = run_node_apply(cfg, &binding, job, limit.memory, secrets);
    wait_or_cancel(handle, cancel, apply).await?.of_command()
}

/// Dispatch `kleya node exec HANDLE -- ARGV...`.
async fn run_exec(
    caller: Caller<'_>,
    handle: &str,
    mode: RunMode,
    secrets: &ProgramSecrets,
    argv: Vec<String>,
) -> Result<i32> {
    let Caller { cfg, cancel, .. } = caller;
    let argv = RemoteArgv::new(argv)?;
    let named = secrets_named(&secrets.presets, None, cfg)?;
    let mut binding = caller.resolve(handle).await?;
    let node = (handle, &mut binding);
    let secrets = secrets_for(named.as_ref(), cfg, node, "one program", cancel).await?;
    let run = run_node_exec(cfg, &binding, argv, mode, secrets);
    wait_or_cancel(handle, cancel, run).await?.of_command()
}

/// Where a harness starts: in the home directory, or in a workspace of `space`.
struct Place {
    space: Option<String>,
    ws: Option<String>,
    shared_write: bool,
    site: Option<SiteLabel>,
}

/// Dispatch `kleya node harness HANDLE -- ARGV...`.
async fn run_harness(
    caller: Caller<'_>,
    handle: &str,
    mode: RunMode,
    secrets: &ProgramSecrets,
    place: Place,
    argv: &[String],
) -> Result<i32> {
    let Caller { cfg, cancel, .. } = caller;
    let (space, ws) = (place.space.as_deref(), place.ws.as_deref());
    let command_line = |own: &[String]| match space {
        Some(space) => space::enter::remote_argv(space, ws, own, argv),
        None => RemoteArgv::new(argv.to_vec()),
    };
    command_line(&[])?;
    let named = secrets_named(&secrets.presets, space, cfg)?;
    let mut binding = caller.resolve(handle).await?;
    let node = (handle, &mut binding);
    let secrets = secrets_for(named.as_ref(), cfg, node, "one program", cancel).await?;
    let argv = command_line(&secrets.as_ref().map_or_else(Vec::new, ForRun::variables))?;
    if let Some(space) = space {
        let scope = Scope::to_enter(ws, place.shared_write)?;
        let options = AttachOptions::to_enter(scope, place.site);
        let entered = space::enter_on_node(cfg, space, (handle, &binding), &options, cancel).await;
        entered.map_err(|e| told_apart(e, handle, cancel))?;
    }
    let run = run_node_exec(cfg, &binding, argv, mode, secrets);
    wait_or_cancel(handle, cancel, run).await?.of_command()
}

/// Dispatch `kleya node terminal HANDLE -- ARGV...`.
async fn run_terminal(
    caller: Caller<'_>,
    handle: &str,
    local_adapter: Option<&Path>,
    secrets: &ProgramSecrets,
    argv: Vec<String>,
) -> Result<i32> {
    let Caller { cfg, cancel, .. } = caller;
    let argv = RemoteArgv::new(argv)?;
    let named = secrets_named(&secrets.presets, None, cfg)?;
    let mut binding = caller.resolve(handle).await?;
    if let Some(adapter) = local_adapter {
        // The command in that terminal asks and sends. This one finds a missing one first.
        named.as_ref().map(Named::plan).transpose()?;
        let create = run_local_terminal_adapter(adapter, &binding, &secrets.presets, &argv);
        return wait_or_cancel(handle, cancel, create).await;
    }
    let node = (handle, &mut binding);
    let secrets = secrets_for(named.as_ref(), cfg, node, "one program", cancel).await?;
    let create = run_remote_terminal(cfg, &binding, argv, secrets);
    wait_or_cancel(handle, cancel, create).await
}

/// Dispatch `kleya node <subcommand>`.
#[allow(clippy::too_many_lines)]
pub async fn run_node(
    action: NodeCommand,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    let caller = Caller { cli, cfg, cancel };
    match action {
        NodeCommand::Provider { action } => run_provider(action, cli, cfg, cancel).await,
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
            let binding = resolve_for_session(&handle, cli, cfg, cancel).await?;
            let configure = run_node_configure(cfg, &binding, &bytes);
            wait_or_cancel(&handle, cancel, configure).await?;
            output::line(format_args!("configured {handle}"))?;
            Ok(0)
        }
        NodeCommand::Apply {
            handle,
            file,
            limit,
            secrets,
        } => run_apply(caller, &handle, &file, limit, &secrets).await,
        NodeCommand::Exec {
            handle,
            limit,
            secrets,
            ignore_readiness,
            argv,
        } => {
            let mode = RunMode {
                ignore_readiness,
                memory: limit.memory,
                ..RunMode::default()
            };
            run_exec(caller, &handle, mode, &secrets, argv).await
        }
        NodeCommand::Harness {
            handle,
            pty,
            limit,
            secrets,
            space,
            ws,
            shared_write,
            site,
            argv,
        } => {
            let mode = RunMode {
                pty,
                memory: limit.memory,
                ..RunMode::default()
            };
            let place = Place {
                space,
                ws,
                shared_write,
                site,
            };
            run_harness(caller, &handle, mode, &secrets, place, &argv).await
        }
        NodeCommand::Terminal {
            handle,
            local_adapter,
            secrets,
            argv,
        } => run_terminal(caller, &handle, local_adapter.as_deref(), &secrets, argv).await,
        NodeCommand::Copy {
            handle,
            source,
            dest,
            force,
            resume,
        } => {
            let binding = resolve_for_session(&handle, cli, cfg, cancel).await?;
            let copy = run_node_copy(cfg, &binding, &source, &dest, force, resume);
            wait_or_cancel(&handle, cancel, copy).await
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
        refuse_other_endpoint(handle, existing, target_endpoint.as_ref())?;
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
    let handle = if store.save_enrolled(&paired, handle)? {
        handle
    } else {
        output::hint(format_args!(
            "the name '{handle}' was given to another Node on this host meanwhile: this one is \
             known here only as {}",
            paired.host_id
        ));
        &paired.host_id
    };
    output::line(format_args!(
        "enrolled node '{}' (host_id={})",
        handle, paired.host_id
    ))?;
    Ok(0)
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

/// Once a process is over, the longest pause in the rest of its output.
type RestOfOutput = watch::Receiver<Option<Duration>>;

/// Pass the output of a process on, unchanged, until it ends.
///
/// Once `rest` says that the process is over, the rest is on its way and has to arrive without a
/// pause of the length that `rest` names. However slowly `sink` takes it, nothing is left out.
///
/// Returns whether it ended within a line.
async fn copy_stream_to_std<W>(
    stream: UnixStream,
    mut sink: W,
    zstd: bool,
    rest: &RestOfOutput,
) -> Result<bool>
where
    W: AsyncWrite + Unpin,
{
    let mut within_line = false;
    let mut reader = zstd_reader(stream, zstd);
    let mut buf = vec![0u8; PIPE_CHUNK_BYTES];
    loop {
        let stalled = async {
            let mut rest = rest.clone();
            let pause = rest.wait_for(Option::is_some).await.ok().and_then(|p| *p);
            match pause {
                Some(pause) => tokio::time::sleep(pause).await,
                None => std::future::pending().await,
            }
        };
        let n = tokio::select! {
            biased;
            read = reader.read(&mut buf) => read?,
            () = stalled => return Err(Error::Io(io::Error::other(
                "the end of the output did not arrive from the node",
            ))),
        };
        if n == 0 {
            return Ok(within_line);
        }
        within_line = buf[n - 1] != b'\n';
        let written = sink.write_all(&buf[..n]).await;
        written.map_err(|e| output::unwritable(&e))?;
        sink.flush().await.map_err(|e| output::unwritable(&e))?;
    }
}

/// Pass on both streams of a process. A failure of one does not end the other.
///
/// Returns whether a message on stderr would continue a line of the process.
async fn copy_output(
    stdout: UnixStream,
    stderr: Option<UnixStream>,
    zstd: bool,
    rest: RestOfOutput,
) -> Result<bool> {
    let errors = async {
        match stderr {
            Some(stream) => copy_stream_to_std(stream, output::process_stderr(), zstd, &rest).await,
            None => Ok(false),
        }
    };
    let (stdout, stderr) = tokio::join!(
        copy_stream_to_std(stdout, output::process_stdout(), zstd, &rest),
        errors
    );
    let on_one_terminal = output::stdout_is_terminal() && output::stderr_is_terminal();
    Ok((stdout? && on_one_terminal) | stderr?)
}

/// Wait for the rest of the output of a process whose session had this `end`. If the session
/// failed instead, what has arrived until then is still passed on. Dropping this stops copying.
///
/// Success is not reported if some of the output was lost.
async fn finish_output(
    copying: AbortOnDropHandle<Result<bool>>,
    rest: &watch::Sender<Option<Duration>>,
    end: Result<SessionEnd>,
) -> Result<SessionEnd> {
    let pause = if end.is_ok() {
        STREAM_DRAIN_TIMEOUT
    } else {
        LOST_OUTPUT_PAUSE
    };
    rest.send_replace(Some(pause));
    let copied = copying.await;
    let mut end = end?;
    match copied.map_err(|e| Error::Io(io::Error::other(e)))? {
        Ok(within_line) => end.within_line = within_line,
        Err(error) if end.status == 0 => return Err(error),
        Err(_) => {}
    }
    Ok(end)
}

async fn run_node_configure(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    machine_bytes: &[u8],
) -> Result<()> {
    let (mut bus, session_id, ctrl) = open_verified_node_session(cfg, binding).await?;
    let request = NodeRequest::Configure {
        document: Payload::from_bytes(machine_bytes)?,
    };
    let mut ctrl = Control::start(ctrl, &binding.host_id, request, false).await?;
    let sending = send_document(&mut bus, &session_id, StreamRole::Machine, machine_bytes);
    ctrl.beside(sending).await?;
    let reply = ctrl.receive().await?;
    let _ = bus.close_session(&session_id).await;
    match reply {
        NodeFrame::Finished { status: 0, .. } => Ok(()),
        other => Err(Error::Io(io::Error::other(format!(
            "unexpected node configure reply: {}",
            other.kind()
        )))),
    }
}

/// Send a whole document on a stream of its own.
async fn send_document(
    bus: &mut KleyadBus,
    session_id: &str,
    role: StreamRole,
    bytes: &[u8],
) -> Result<()> {
    let opened = bus.open_and_claim_stream(session_id, StreamDirection::Uni, Some(role.as_u8()));
    let (_, _, mut stream) = opened.await?;
    stream.write_all(bytes).await?;
    stream.shutdown().await?;
    Ok(())
}

async fn run_node_apply(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    (job_bytes, script_bytes): (&[u8], Option<&[u8]>),
    memory: Option<MemorySize>,
    secrets: Option<ForRun<'_>>,
) -> Result<SessionEnd> {
    let session = open_verified_node_session(cfg, binding).await;
    let (mut bus, session_id, ctrl) = or_say_left_out(session, secrets.as_ref())?;
    let credentials = deliver(secrets, &mut bus).await?;
    let request = NodeRequest::Apply {
        document: Payload::from_bytes(job_bytes)?,
        script: script_bytes.map(Payload::from_bytes).transpose()?,
        memory,
        credentials,
    };
    let mut ctrl = Control::start(ctrl, &binding.host_id, request, false).await?;
    let sending = async {
        send_document(&mut bus, &session_id, StreamRole::Job, job_bytes).await?;
        if let Some(script) = script_bytes {
            send_document(&mut bus, &session_id, StreamRole::Script, script).await?;
        }
        Ok(())
    };
    ctrl.beside(sending).await?;
    follow_job(&mut bus, &session_id, &mut ctrl).await
}

/// Show the steps of a job and their output until it ends, and close its session.
async fn follow_job(
    bus: &mut KleyadBus,
    session_id: &str,
    ctrl: &mut Control,
) -> Result<SessionEnd> {
    let mut within_line = false;
    loop {
        match ctrl.receive().await? {
            NodeFrame::Step { step } => {
                output::hint(format_args!("step {step}"));
                let mut streams = ProcessStreams::default();
                let opening = open_output_streams(bus, session_id, false, &mut streams);
                let opened = ctrl.beside(opening).await;
                let (out_stream, err_stream) = match (opened, streams.output) {
                    (Ok(()), Some(output)) => (output, streams.errors),
                    (opened, output) => {
                        return Err(failed_to_open(opened, output, streams.errors, false).await)
                    }
                };
                // The Node ends both streams before it says that the step is done.
                let (_running, rest) = watch::channel(None);
                within_line = copy_output(out_stream, err_stream, false, rest).await?;
            }
            NodeFrame::StepDone => ctrl.send(&NodeFrame::Drained).await?,
            NodeFrame::Finished { status, memory } => {
                let end = SessionEnd::new(status, memory);
                let end = SessionEnd { within_line, ..end };
                let mut unsaid = Unsaid::default();
                unsaid.hold(end);
                let _ = bus.close_session(session_id).await;
                unsaid.release();
                return Ok(end);
            }
            _ => {}
        }
    }
}

async fn run_node_shell(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    memory: Option<MemorySize>,
    ignore_readiness: bool,
    secrets: Option<ForRun<'_>>,
) -> Result<SessionEnd> {
    terminal_dimensions()?;
    let term = std::env::var("TERM").ok();
    let session = open_session_to_run(cfg, binding, ignore_readiness).await;
    let (mut bus, session_id, ctrl) = or_say_left_out(session, secrets.as_ref())?;
    let credentials = deliver(secrets, &mut bus).await?;
    let request = NodeRequest::Shell {
        size: terminal_dimensions()?,
        term,
        memory,
        credentials,
    };
    let mut ctrl = Control::start(ctrl, &binding.host_id, request, ignore_readiness).await?;
    pump_interactive_session(&mut bus, &session_id, &mut ctrl, true, false).await
}

/// How a program runs on a Node.
#[derive(Debug, Clone, Copy, Default)]
struct RunMode {
    /// On a terminal, with one stream for its output.
    pty: bool,
    /// Although the Node is not ready.
    ignore_readiness: bool,
    /// With this limit in place of that of the machine settings.
    memory: Option<MemorySize>,
}

async fn run_node_exec(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    argv: RemoteArgv,
    mode: RunMode,
    secrets: Option<ForRun<'_>>,
) -> Result<SessionEnd> {
    let RunMode {
        pty,
        ignore_readiness,
        memory,
    } = mode;
    let term = pty.then(|| std::env::var("TERM").ok()).flatten();
    if pty {
        terminal_dimensions()?;
    }
    let zstd = !pty && std::env::var_os("KLEYA_NO_COMPRESSION").as_deref() != Some("1".as_ref());
    let session = open_session_to_run(cfg, binding, ignore_readiness).await;
    let (mut bus, session_id, ctrl) = or_say_left_out(session, secrets.as_ref())?;
    let credentials = deliver(secrets, &mut bus).await?;
    let request = NodeRequest::Run {
        argv,
        pty: pty.then(terminal_dimensions).transpose()?,
        term,
        zstd,
        memory,
        credentials,
    };
    let mut ctrl = Control::start(ctrl, &binding.host_id, request, ignore_readiness).await?;
    pump_interactive_session(&mut bus, &session_id, &mut ctrl, pty, zstd).await
}

fn spawn_stdin_pump(input_raw: UnixStream, zstd: bool) -> AbortOnDropHandle<()> {
    AbortOnDropHandle::new(tokio::spawn(async move {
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
    }))
}

/// The streams of a process that are open.
#[derive(Default)]
struct ProcessStreams {
    input: Option<UnixStream>,
    output: Option<UnixStream>,
    /// Not with a terminal.
    errors: Option<UnixStream>,
}

/// Open the streams of a process one after another. `streams` has those that were opened even if
/// this is dropped or fails, because the process can have written to them.
async fn open_process_streams(
    bus: &mut KleyadBus,
    session_id: &str,
    pty: bool,
    streams: &mut ProcessStreams,
) -> Result<()> {
    let input = Some(StreamRole::Input.as_u8());
    let opened = bus.open_and_claim_stream(session_id, StreamDirection::Uni, input);
    streams.input = Some(opened.await?.2);
    open_output_streams(bus, session_id, pty, streams).await
}

/// Open the output of a process and, without a terminal, its errors, as [`open_process_streams`].
async fn open_output_streams(
    bus: &mut KleyadBus,
    session_id: &str,
    pty: bool,
    streams: &mut ProcessStreams,
) -> Result<()> {
    let output = StreamRole::Output.as_u8();
    streams.output = Some(bus.accept_uni_stream(session_id, output).await?);
    if !pty {
        let errors = StreamRole::Stderr.as_u8();
        streams.errors = Some(bus.accept_uni_stream(session_id, errors).await?);
    }
    Ok(())
}

/// Why not all streams of a process were `opened`. What it has written to the open ones by then is
/// passed on first.
async fn failed_to_open(
    opened: Result<()>,
    output: Option<UnixStream>,
    errors: Option<UnixStream>,
    zstd: bool,
) -> Error {
    if let Some(output) = output {
        let (_ended, rest) = watch::channel(Some(LOST_OUTPUT_PAUSE));
        // The session has failed already, and that is what the command reports.
        let _ = copy_output(output, errors, zstd, rest).await;
    }
    let missing = || Error::Io(io::Error::other("a stream of the program is missing"));
    opened.err().unwrap_or_else(missing)
}

/// Connect the streams of a process on the Node with those of `kleya` until it ends.
///
/// The terminal becomes raw only once the process runs. While `kleya` waits for the Node, Ctrl-C
/// is still an interrupt and not a key that nobody reads.
async fn pump_interactive_session(
    bus: &mut KleyadBus,
    session_id: &str,
    ctrl: &mut Control,
    pty: bool,
    zstd: bool,
) -> Result<SessionEnd> {
    let mut streams = ProcessStreams::default();
    let opening = open_process_streams(bus, session_id, pty, &mut streams);
    let opened = ctrl.beside(opening).await;
    let (input_raw, out_raw, err_raw) = match (opened, streams) {
        (
            Ok(()),
            ProcessStreams {
                input: Some(input),
                output: Some(output),
                errors,
            },
        ) => (input, output, errors),
        (opened, streams) => {
            let error = failed_to_open(opened, streams.output, streams.errors, zstd).await;
            return ctrl.end_without_output(error);
        }
    };

    let killed = pty.then(told_to_end).transpose()?;
    let killed = async {
        match killed {
            Some(killed) => killed.await,
            None => std::future::pending().await,
        }
    };
    let mut unsaid = Unsaid::default();
    let _raw = pty.then(RawTerminal::enter).transpose()?;
    let stdin_task = spawn_stdin_pump(input_raw, zstd);
    let (ended, rest) = watch::channel(None);
    let copying = tokio::spawn(copy_output(out_raw, err_raw, zstd, rest));
    let copying = AbortOnDropHandle::new(copying);

    let resized = if pty {
        signal(SignalKind::window_change()).ok()
    } else {
        None
    };
    let work = async {
        let end = follow_process(ctrl, resized).await;
        drop(stdin_task);
        let failed = end.is_err();
        let end = end.inspect(|end| unsaid.hold(*end));
        (failed, finish_output(copying, &ended, end).await)
    };
    let (failed, end) = tokio::select! {
        biased;
        ended = work => ended,
        // Returned like the status of a process, so that the terminal is restored on the way.
        status = killed => return Ok(SessionEnd::new(status, None)),
    };
    if !failed {
        let _ = bus.close_session(session_id).await;
    }
    end.inspect(|_| unsaid.release())
}

/// Ends with the status `128 + signal` once SIGTERM or SIGHUP arrives, which from now on do not
/// end `kleya` by themselves. They would leave a raw terminal behind. Without one they keep their
/// effect, because `nohup` has a command ignore SIGHUP.
fn told_to_end() -> Result<impl Future<Output = i32>> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    Ok(async move {
        let kind = tokio::select! {
            _ = terminate.recv() => SignalKind::terminate(),
            _ = hangup.recv() => SignalKind::hangup(),
        };
        SIGNAL_STATUS_BASE + kind.as_raw_value()
    })
}

/// Wait for the end of a remote process, and pass on each new size of the terminal until then.
async fn follow_process(ctrl: &mut Control, mut resized: Option<Signal>) -> Result<SessionEnd> {
    loop {
        tokio::select! {
            biased;
            Some(()) = async {
                match resized.as_mut() {
                    Some(signal) => signal.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                if let Ok(size) = terminal_dimensions() {
                    ctrl.resize(size).await;
                }
            }
            frame = ctrl.receive() => {
                if let NodeFrame::Finished { status, memory } = frame? {
                    return Ok(SessionEnd::new(status, memory));
                }
            }
        }
    }
}

async fn run_remote_terminal(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    argv: RemoteArgv,
    secrets: Option<ForRun<'_>>,
) -> Result<i32> {
    let (mut bus, session_id, ctrl) = open_verified_node_session(cfg, binding).await?;
    let credentials = deliver(secrets, &mut bus).await?;
    let request = NodeRequest::Terminal { argv, credentials };
    let mut ctrl = Control::start(ctrl, &binding.host_id, request, false).await?;
    let reply = ctrl.receive().await?;
    let _ = bus.close_session(&session_id).await;
    match reply {
        NodeFrame::Created { reference } => {
            output::line(&reference)?;
            Ok(0)
        }
        other => Err(Error::Io(io::Error::other(format!(
            "unexpected terminal response: {}",
            other.kind()
        )))),
    }
}

async fn run_local_terminal_adapter(
    adapter_path: &Path,
    binding: &HostBinding,
    presets: &[String],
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
        .args(["node", "harness", "--pty"])
        .args(presets.iter().flat_map(|it| ["--preset", it.as_str()]))
        .args([binding.host_id.as_str(), "--"])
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
) -> Result<i32> {
    let zstd = std::env::var_os("KLEYA_NO_COMPRESSION").as_deref() != Some("1".as_ref());
    match (source.strip_prefix(':'), dest.strip_prefix(':')) {
        (Some(remote), None) => {
            download_file(cfg, binding, remote, Path::new(dest), force, resume, zstd).await
        }
        (None, Some(_)) if resume => Err(Error::ConfigInvalid {
            reason: "--resume applies only to downloads from a Node".into(),
        }),
        (None, Some(remote)) => {
            let remote = if remote.is_empty() { "." } else { remote };
            upload_file(cfg, binding, Path::new(source), remote, force, zstd).await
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

async fn open_locked_part_file(part_path: &Path) -> Result<(File, Option<(blake3::Hasher, Sum)>)> {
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
        give_way().await;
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
        let (file, prefix) = open_locked_part_file(&part_path).await?;
        Some((part_path, file, prefix))
    } else {
        None
    };

    let resume_sum = part_state
        .as_ref()
        .and_then(|(_, _, p)| p.as_ref().map(|(_, s)| s.clone()));
    let (mut bus, session_id, ctrl) = open_verified_node_session(cfg, binding).await?;
    let request = NodeRequest::Fetch {
        path: remote.to_owned(),
        resume: resume_sum,
        zstd,
    };
    let mut ctrl = Control::start(ctrl, &binding.host_id, request, false).await?;
    let (mode, offset) = match ctrl.receive().await? {
        NodeFrame::File { mode, offset, .. } => (mode, offset),
        other => {
            let _ = bus.close_session(&session_id).await;
            return Err(Error::Io(io::Error::other(format!(
                "unexpected node copy header: {}",
                other.kind()
            ))));
        }
    };

    let opening = bus.accept_uni_stream(&session_id, StreamRole::Fetch.as_u8());
    let raw_stream = ctrl.beside(opening).await?;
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

    let receiving = async {
        let mut buf = vec![0u8; COPY_BUF_BYTES];
        loop {
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                return Ok(());
            }
            sink_file.write_all(&buf[..n]).map_err(of_file)?;
            hasher.update(&buf[..n]);
            total += n as u64;
            give_way().await;
        }
    };
    ctrl.beside(receiving).await?;
    // This can take long. An interrupt ends the wait for it and leaves the destination alone.
    let synced = tokio::task::spawn_blocking(move || sink_file.sync_all()).await;
    synced.map_err(io::Error::other)??;
    let actual = Sum {
        size: total,
        blake3: hasher.finalize().to_hex().to_string(),
    };

    let NodeFrame::Sent { sum: expected } = ctrl.receive().await? else {
        let _ = bus.close_session(&session_id).await;
        return Err(Error::Io(io::Error::other("missing Sent frame from node")));
    };
    let last = ctrl.receive().await;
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

/// Send the content of `file` on a stream of its own, and return its sum.
async fn send_file(
    bus: &mut KleyadBus,
    session_id: &str,
    file: &mut File,
    zstd: bool,
) -> Result<Sum> {
    let role = Some(StreamRole::Store.as_u8());
    let opened = bus.open_and_claim_stream(session_id, StreamDirection::Uni, role);
    let (_, _, raw_stream) = opened.await?;
    let mut writer = zstd_writer(raw_stream, zstd);
    let mut hasher = blake3::Hasher::new();
    let mut total = 0u64;
    let mut buf = vec![0u8; COPY_BUF_BYTES];
    loop {
        let n = file.read(&mut buf).map_err(of_file)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n]).await?;
        hasher.update(&buf[..n]);
        total += n as u64;
        give_way().await;
    }
    writer.shutdown().await?;
    Ok(Sum {
        size: total,
        blake3: hasher.finalize().to_hex().to_string(),
    })
}

async fn upload_file(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    source: &Path,
    remote: &str,
    force: bool,
    zstd: bool,
) -> Result<i32> {
    let (mut file, name, mode) = open_upload_source(source)?;

    let (mut bus, session_id, ctrl) = open_verified_node_session(cfg, binding).await?;
    let request = NodeRequest::Store {
        path: remote.to_owned(),
        name,
        mode,
        force,
        zstd,
    };
    let mut ctrl = Control::start(ctrl, &binding.host_id, request, false).await?;
    match ctrl.receive().await? {
        NodeFrame::File { offset: 0, .. } => {}
        other => {
            let _ = bus.close_session(&session_id).await;
            return Err(Error::Io(io::Error::other(format!(
                "remote refused upload: {}",
                other.kind()
            ))));
        }
    }

    let sending = send_file(&mut bus, &session_id, &mut file, zstd);
    let sum = ctrl.beside(sending).await?;
    ctrl.send(&NodeFrame::Sent { sum: sum.clone() }).await?;
    let reply = ctrl.receive().await?;
    let _ = bus.close_session(&session_id).await;
    match reply {
        NodeFrame::Finished { status: 0, .. } => {
            output::line(format_args!(
                "copied {} bytes blake3={}",
                sum.size, sum.blake3
            ))?;
            Ok(0)
        }
        other => Err(Error::Io(io::Error::other(format!(
            "unexpected upload completion frame: {}",
            other.kind()
        )))),
    }
}

/// Read and validate one frame of `kleya-noded`.
pub(crate) async fn read_node_frame(ctrl: &mut UnixStream) -> Result<NodeFrame> {
    read_next_node_frame(&mut FrameReader::default(), ctrl).await
}

/// The same for a read that may be dropped before its end and is then repeated with `frames`.
pub(crate) async fn read_next_node_frame(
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

/// [`resolve_binding_for_handle`] for a command that opens a session with the Node.
async fn resolve_for_session(
    handle: &str,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<HostBinding> {
    let binding = resolve_binding_for_handle(handle, cli, cfg, cancel).await;
    binding.map_err(|e| told_apart(e, handle, cancel))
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
    let pcfg = build_provider_config(cfg, &provider);
    let mut client = NodeProviderClient::spawn(provider.clone(), &binary)?;
    let node = resolve_provider_node(&mut client, handle, &pcfg, cancel).await?;
    let _ = client.shutdown().await;
    let binding = store
        .of_machine(node.node_id.as_str())?
        .filter(|binding| can_be_of(binding, &provider))
        .ok_or_else(|| Error::InstanceNotFound {
            name: handle.to_owned(),
            region: "local-bindings".into(),
        })?;
    verify_expected_account(&binding, cli)?;
    Ok(binding)
}

/// The Node that the provider knows by `handle`, which is its ID or its exact name.
pub(crate) async fn resolve_provider_node(
    client: &mut NodeProviderClient,
    handle: &str,
    pcfg: &serde_json::Value,
    cancel: &CancellationToken,
) -> Result<ProviderNode> {
    if let Ok(id) = ProviderNodeId::new(handle) {
        match client.describe(id.clone(), pcfg.clone(), cancel).await {
            Ok(Described::Node(node)) if node.node_id == id => {
                return refuse_unmanaged(&node).map(|()| node);
            }
            // It is not the ID of a Node, so it can be a name.
            Ok(_) | Err(Error::ConfigInvalid { .. }) => {}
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

/// The only Node called `handle` that has not ended, by what the provider answered to a request
/// for that name.
///
/// A plugin can ignore the name or take it for a pattern, so each Node is compared.
fn only_named(mut nodes: Vec<ProviderNode>, handle: &str) -> Result<ProviderNode> {
    nodes.retain(|node| node.name.as_deref() == Some(handle));
    let (ended, nodes): (Vec<_>, Vec<_>) =
        nodes.into_iter().partition(|node| node.state.has_ended());
    match nodes.as_slice() {
        [one] => refuse_unmanaged(one).map(|()| one.clone()),
        [] => {
            if !ended.is_empty() {
                output::hint(former_owners(&ended));
            }
            Err(Error::InstanceNotFound {
                name: handle.to_owned(),
                region: "provider".into(),
            })
        }
        many => {
            output::hint(choices(many));
            Err(ambiguous(handle, many))
        }
    }
}

/// The IDs to choose from if several Nodes have the name that was given.
fn choices(nodes: &[ProviderNode]) -> String {
    assert!(nodes.len() > 1, "there is something to choose");
    let shown = some_of(nodes, |node| format!("{} ({:?})", node.node_id, node.state));
    format!("name one by its ID: {shown}")
}

/// Which Nodes had the name that was given until they ended.
fn former_owners(ended: &[ProviderNode]) -> String {
    assert!(ended.iter().all(|node| node.state.has_ended()));
    let shown = some_of(ended, |node| node.node_id.to_string());
    let have = if ended.len() == 1 { "has" } else { "have" };
    format!("{shown} had this name and {have} ended")
}

/// The first [`CHOICES_SHOWN_MAX`] of `nodes`, each as `show` writes it, and how many more.
pub(crate) fn some_of(nodes: &[ProviderNode], show: impl Fn(&ProviderNode) -> String) -> String {
    let shown: Vec<_> = nodes.iter().take(CHOICES_SHOWN_MAX).map(show).collect();
    let more = nodes.len() - shown.len();
    let rest = if more == 0 {
        String::new()
    } else {
        format!(" and {more} more in `{Kleya} list`")
    };
    format!("{}{rest}", shown.join(", "))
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

pub(crate) fn random_digest() -> Result<Blake3Digest> {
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
        read_node_frame(&mut ctrl).await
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
            (
                r#"{"kind":"finished","status":1,"memory":{"ended":0,"scope":"node"}}"#,
                "'finished' frame",
            ),
            (
                r#"{"kind":"finished","status":1,"memory":{"ended":1,"scope":"forged"}}"#,
                "NodeFrame",
            ),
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
            NodeFrame::finished(3),
        ] {
            let json = serde_json::to_string(&frame).unwrap();
            assert_eq!(answered(&json).await.unwrap(), frame);
        }
    }

    #[tokio::test]
    async fn a_resize_while_a_frame_arrives_does_not_break_the_session() {
        let kind = SignalKind::window_change();
        let json = serde_json::to_vec(&NodeFrame::finished(3)).unwrap();
        let length = u32::try_from(json.len()).unwrap().to_be_bytes();
        let sent = [&length[..], &json].concat();
        for cut in 1..sent.len() {
            let (ctrl, mut node) = UnixStream::pair().unwrap();
            let mut ctrl = Control::new(ctrl, "box-1", true);
            let resized = signal(kind).unwrap();
            let mut seen = signal(kind).unwrap();
            let follow = follow_process(&mut ctrl, Some(resized));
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
            assert_eq!(status.unwrap().unwrap().status, 3, "{cut}");
        }
    }

    /// Bytes that a Node still sends after it has said that the process ended.
    const LATE_BYTES: usize = 300_000;

    #[tokio::test(start_paused = true)]
    async fn a_slow_reader_gets_the_whole_output() {
        let (mut node, stream) = UnixStream::pair().unwrap();
        let (sink, mut reader) = tokio::io::duplex(LATE_BYTES / 10);
        let (ended, rest) = watch::channel(None);
        let copy = async move { copy_stream_to_std(stream, sink, false, &rest).await };
        let copying = AbortOnDropHandle::new(tokio::spawn(copy));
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
        let end = finish_output(copying, &ended, Ok(SessionEnd::new(0, None))).await;
        assert_eq!(end.unwrap().status, 0);
        // Not before the reader has taken all but the last piece.
        assert!(started.elapsed() > 20 * STREAM_DRAIN_TIMEOUT);
        sending.await.unwrap();
        assert_eq!(reading.await.unwrap(), LATE_BYTES);
    }

    #[tokio::test(start_paused = true)]
    async fn output_whose_end_is_missing_is_not_success() {
        let lost = || Err(Error::ConfigInvalid { reason: "x".into() });
        let ended_with = |status| Ok(SessionEnd::new(status, None));
        for (end, code, pause) in [
            (ended_with(0), 74, STREAM_DRAIN_TIMEOUT),
            (ended_with(3), 3, STREAM_DRAIN_TIMEOUT),
            (lost(), 2, LOST_OUTPUT_PAUSE),
        ] {
            // The other end stays open and sends nothing.
            let (_node, stream) = UnixStream::pair().unwrap();
            let (ended, rest) = watch::channel(None);
            let copying = copy_output(stream, None, false, rest);
            let copying = AbortOnDropHandle::new(tokio::spawn(copying));
            // While the process runs, silence is no failure.
            tokio::time::sleep(3 * STREAM_DRAIN_TIMEOUT).await;
            assert!(!copying.is_finished());
            let started = tokio::time::Instant::now();
            let outcome = finish_output(copying, &ended, end).await;
            assert_eq!(started.elapsed(), pause);
            let outcome = outcome.map_or_else(|e| code_for(&e), |end| end.status);
            assert_eq!(outcome, code);
        }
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
            library: None,
            no_library: false,
            remote_job: None,
            space: None,
            ws: None,
            shared_write: false,
            lease_mode: None,
            site: None,
            secrets: ProgramSecrets::default(),
        };
        assert!(validate_launch_flags(&base).is_ok());

        // Without a job and a shell, no program would get the secret.
        base.secrets.presets.push("npm".into());
        assert!(validate_launch_flags(&base).is_err());
        base.no_wait_bootstrap = false;
        base.remote_job = Some("job.json".into());
        assert!(validate_launch_flags(&base).is_ok());
        base.enrollment = Some(EnrollmentArg::Fingerprint);
        assert!(validate_launch_flags(&base).is_err());
        base.enrollment = None;
        base.remote_job = None;
        base.no_wait_bootstrap = true;
        base.secrets.presets.clear();

        base.wait_bootstrap = true;
        assert!(validate_launch_flags(&base).is_err());
        base.wait_bootstrap = false;

        base.connect = true;
        assert!(validate_launch_flags(&base).is_err());
        base.connect = false;

        base.library = Some("team".into());
        assert!(validate_launch_flags(&base).is_err());
        base.library = None;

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
    fn nodes_that_had_a_name_are_named_by_their_ids() {
        let node = |n: usize| -> ProviderNode {
            serde_json::from_value(serde_json::json!({
                "provider": "mock", "scope": "lab", "node_id": format!("n-{n}"),
                "state": "terminated", "managed": true,
            }))
            .unwrap()
        };
        let text = |count: usize| former_owners(&(0..count).map(node).collect::<Vec<_>>());
        assert_eq!(text(1), "n-0 had this name and has ended");
        assert_eq!(text(2), "n-0, n-1 had this name and have ended");
        let most = text(CHOICES_SHOWN_MAX + 1);
        let end = "n-7 and 1 more in `kleya list` had this name and have ended";
        assert!(most.ends_with(end), "{most}");
    }

    #[test]
    fn protocol_constant_matches_spec() {
        assert_eq!(node_core::NODE_PROVIDER_PROTOCOL, "node-provider/v1");
    }
}
