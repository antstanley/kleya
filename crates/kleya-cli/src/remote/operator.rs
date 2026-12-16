//! Public CLI operations. Resolve and verify the selected cloud account before
//! touching local trust records. The service itself never enters this module.
use super::{
    broker::Halt,
    controller::{self, Action},
    copy, failure, invalid,
    pairing::Admission,
    push::{self, Origin},
    registry::{Pending, Registry},
    storage::{self, JobInput},
    terminal,
    trust::{self, Binding, State},
    wire,
};
use crate::clap_args::{EnrollmentArg, LaunchArgs, Market, RemoteCommand};
use kleya_core::{
    bootstrap::{
        encode::encode_user_data,
        render::BootstrapVars,
        service::{render_service, Release, ServiceConfig},
    },
    commands::service::{self, Transport},
    limits::{LAUNCH_POLL_INTERVAL_SECONDS, LAUNCH_WAIT_SECONDS_MAX},
    model::{
        instance::{Instance, InstanceId, InstanceState},
        launch::{Deadline, ServiceLaunch},
        market::MarketKind,
    },
    ports::{cloud_compute::CloudCompute, id_gen::AdjAnimalIdGen},
    remote::{
        validate_argv, Enrollment, EnrollmentProvider, RemoteMachine, TerminalAdapter, FILE_MAX,
    },
    Error, ParsedConfig, Result,
};
use std::{
    fs::File,
    io::{BufRead, BufReader, IsTerminal},
    path::Path,
    time::Duration,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

pub struct Operator<'a> {
    pub sdk: &'a aws_config::SdkConfig,
    pub cloud: &'a dyn CloudCompute,
    pub registry: Registry,
    pub cancel: &'a CancellationToken,
    pub profile: Option<&'a str>,
}

pub(crate) fn deadline() -> Instant {
    Instant::now() + Duration::from_mins(15)
}
fn fingerprint(value: &str) -> Result<&str> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("expected the full SHA-256 fingerprint"));
    }
    Ok(value)
}

fn machine(path: &Path) -> Result<Action> {
    let bytes = storage::read(path, FILE_MAX)?;
    RemoteMachine::parse(&bytes)?;
    Ok(Action::Configure(bytes))
}

fn inputs(args: &LaunchArgs, config: &ParsedConfig) -> Result<Vec<Action>> {
    if args.template.is_some()
        || config.bootstrap.user_data_path.is_some()
        || args.regenerate_key
        || args.attachment.explicit()
    {
        return Err(invalid(
            "templates, user data, key regeneration and SSH options require launch --ssh",
        ));
    }
    let opts = &args.service_options;
    let mut work = Vec::new();
    if let Some(path) = &opts.machine {
        work.push(machine(path)?);
    }
    if let Some(path) = &opts.remote_job {
        work.push(Action::Apply(JobInput::load(path)?));
    }
    if args.connect {
        if !args.dry_run {
            terminal::dimensions()?;
        }
        work.push(Action::Shell);
    }
    if args.no_wait_bootstrap && (args.wait_bootstrap || !work.is_empty()) {
        return Err(invalid("service work requires bootstrap readiness"));
    }
    if !args.dry_run
        && (!work.is_empty() || args.wait_bootstrap)
        && matches!(opts.enrollment, Some(EnrollmentArg::Fingerprint))
        && !File::open("/dev/tty").is_ok_and(|f| f.is_terminal())
    {
        return Err(invalid("fingerprint enrollment requires a controlling terminal or a separate remote enroll command"));
    }
    Ok(work)
}

pub async fn prepare(
    args: &LaunchArgs,
    config: &ParsedConfig,
    cloud: &dyn CloudCompute,
) -> Result<(service::Plan, Vec<Action>)> {
    let work = inputs(args, config)?;
    let market = args.market.map(|m| match m {
        Market::OnDemand => MarketKind::OnDemand,
        Market::Spot => MarketKind::Spot,
    });
    let plan = service::plan(
        cloud,
        config,
        &AdjAnimalIdGen,
        args.name.as_deref(),
        args.instance_type.as_deref(),
        market,
    )
    .await?;
    if args.dry_run {
        println!(
            "transport=iroh instance={} ami={} type={}",
            plan.name.as_str(),
            plan.ami.as_str(),
            plan.instance_type
        );
    }
    Ok((plan, work))
}

fn bootstrap(config: &ParsedConfig, pending: &Pending) -> Result<String> {
    let pin = |arch: &str| -> Result<Option<(String, String)>> {
        let url = std::env::var(format!("KLEYA_SERVICE_{arch}_URL")).ok();
        let sha = std::env::var(format!("KLEYA_SERVICE_{arch}_SHA256")).ok();
        match (url, sha) {
            (None, None) => Ok(None),
            (Some(url), Some(sha)) => Ok(Some((url, sha))),
            _ => Err(invalid("service release needs both URL and SHA256")),
        }
    };
    let arm = pin("AARCH64")?;
    let x86 = pin("X86_64")?;
    let selected = match config.default_ami_alias.as_str() {
        "amazon-linux-2023-arm64" => arm.as_ref(),
        "amazon-linux-2023-x86_64" => x86.as_ref(),
        _ => return Err(invalid("unsupported service image")),
    };
    if selected.is_some_and(|(url, _)| url.starts_with("s3://"))
        && pending.enrollment != Enrollment::Secret
    {
        return Err(invalid(
            "private S3 artifacts require the automatic enrollment instance profile",
        ));
    }
    if selected.is_none() {
        return Err(invalid("configure the pinned Linux service release (KLEYA_SERVICE_AARCH64_URL and KLEYA_SERVICE_AARCH64_SHA256 or X86_64 equivalents)"));
    }
    let service = ServiceConfig {
        controller: pending.controller.to_string(),
        nonce: pending.nonce.clone(),
        enrollment: pending.enrollment,
        delivery_key: pending.delivery_key.clone(),
    };
    let script = render_service(
        BootstrapVars::from_config(&config.bootstrap),
        &service,
        arm.as_ref()
            .map(|(url, sha256)| Release { url, sha256 })
            .as_ref(),
        x86.as_ref()
            .map(|(url, sha256)| Release { url, sha256 })
            .as_ref(),
    )?;
    encode_user_data(&script)
}

impl<'a> Operator<'a> {
    pub async fn new(
        sdk: &'a aws_config::SdkConfig,
        cloud: &'a dyn CloudCompute,
        region: &str,
        profile: Option<&'a str>,
        expected: Option<&str>,
        cancel: &'a CancellationToken,
    ) -> Result<Self> {
        let account = kleya_aws::enrollment::account(sdk).await?;
        if expected.is_some_and(|expected| account != expected) {
            return Err(invalid("AWS account changed before terminal handoff"));
        }
        Ok(Self {
            sdk,
            cloud,
            registry: Registry::new(account, region.into())?,
            cancel,
            profile,
        })
    }

    pub async fn confirm_termination(&self, id: &InstanceId) -> Result<()> {
        if self.registry.read(id)?.is_none() {
            return Ok(());
        }
        let check = async {
            loop {
                let current = self.cloud.instance_describe(id).await?;
                if current.id != *id {
                    return Err(failure("termination lookup returned another instance"));
                }
                if current.state == InstanceState::Terminated {
                    if self.registry.read(id)?.is_none() {
                        return Ok(());
                    }
                    if let Ok(_lock) = trust::lock(&self.registry.root) {
                        return self.registry.forget(id);
                    }
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        };
        tokio::select! {
            () = self.cancel.cancelled() => Err(Error::Cancelled {instance: id.clone()}),
            result = tokio::time::timeout(Duration::from_secs(120), check) =>
                result.map_err(|_| failure("termination unconfirmed, local trust record retained"))?,
        }
    }

    // A session can outlive the invocation that requested termination. Only an
    // authoritative state transition permits removal of its trust record.
    async fn watch_shutdown(&self, id: &InstanceId) -> Result<i32> {
        loop {
            tokio::time::sleep(Duration::from_secs(15)).await;
            let Ok(current) = self.cloud.instance_describe(id).await else {
                continue;
            };
            if current.id != *id {
                return Err(failure("instance lookup returned another instance"));
            }
            if current.state == InstanceState::Terminated {
                self.registry.forget(id)?;
                return Err(failure("instance terminated"));
            }
            if !matches!(
                current.state,
                InstanceState::Pending | InstanceState::Running
            ) {
                return Err(failure("instance is not available"));
            }
            service::transport(&current, true)?;
        }
    }

    async fn session(
        &self,
        mut binding: Binding,
        actions: Vec<Action>,
        manual: Option<&str>,
        until: Instant,
    ) -> Result<i32> {
        let id = InstanceId::new(&binding.instance)?;
        let key = trust::identity(&self.registry.root, false)?;
        if binding.controller != key.public() || binding.state == State::Revoked {
            return Err(failure("inactive or mismatched service identity"));
        }
        let path = self.registry.path(&id);
        if let Some(fp) = manual {
            fingerprint(fp)?;
            binding.manual(&path)?;
        }
        if binding.enrollment == Enrollment::Fingerprint
            && binding.state == State::Pending
            && manual.is_none()
        {
            return Err(failure(
                "verify this instance with remote enroll --fingerprint before connecting",
            ));
        }
        let provider =
            if binding.enrollment == Enrollment::Secret && binding.state == State::Pending {
                Some(kleya_aws::enrollment::KmsDelivery::controller(
                    self.sdk,
                    binding
                        .delivery_key
                        .as_deref()
                        .ok_or_else(|| failure("missing delivery key"))?,
                    &binding.account,
                    &binding.region,
                )?)
            } else {
                None
            };
        let mut admission = Admission {
            record: &mut binding,
            path: &path,
            fingerprint: manual,
            provider: provider.as_ref().map(|p| p as &dyn EnrollmentProvider),
        };
        let root = &self.registry.root;
        let mut direct = std::env::var_os("KLEYA_NO_DAEMON").is_some_and(|v| v == "1");
        if !direct && !super::broker::reachable(root) {
            eprintln!(
                "warning: {} is too long for a Unix socket, connecting without the local daemon",
                root.display()
            );
            direct = true;
        }
        if direct {
            let _owner = trust::lock(&self.registry.root.join("daemon"))?;
            let endpoint = wire::endpoint(key, true).await?;
            let result = tokio::select! {
                result = controller::run(&endpoint, &mut admission, actions, until, self.cancel) => result,
                result = self.watch_shutdown(&id) => result,
            };
            wire::close(&endpoint).await;
            return result;
        }
        tokio::select! {
            result = controller::local(&self.registry.root, &mut admission, actions, until,self.cancel) => result,
            result = self.watch_shutdown(&id) => result,
        }
    }

    async fn submit(
        &self,
        plan: service::Plan,
        config: &ParsedConfig,
        pending: &Pending,
    ) -> Result<(Instance, Binding)> {
        let user_data_base64 = bootstrap(config, pending)?;
        let subnet_id = self.cloud.resolve_default_subnet().await?;
        let group = self
            .cloud
            .ensure_service_security_group("kleya-service", &subnet_id)
            .await?;
        let request = ServiceLaunch {
            nonce: pending.nonce.clone(),
            enrollment: pending.enrollment,
            instance_name: plan.name,
            ami_id: plan.ami,
            instance_type: plan.instance_type,
            subnet_id,
            group,
            market: plan.market,
            spot_type: plan.spot,
            user_data_base64,
        };
        request.validate()?;
        if self.cancel.is_cancelled() {
            return Err(Error::UserAborted);
        }
        self.registry.begin(pending)?;
        let instance = match self.cloud.instance_launch_service(&request).await {
            Ok(instance) => instance,
            Err(e) => {
                if kleya_aws::ec2::definitive_refusal(&e) {
                    self.registry.refused()?;
                }
                return Err(e);
            }
        };
        let binding = self
            .registry
            .finish(&instance.id, pending)
            .inspect_err(|_| {
                eprintln!(
                    "could not save trust for {}, inspect or terminate it",
                    instance.id
                );
            })?;
        let running = self
            .cloud
            .instance_wait_running(
                &instance.id,
                Deadline {
                    timeout: Duration::from_secs(LAUNCH_WAIT_SECONDS_MAX.into()),
                    poll_interval: Duration::from_secs(LAUNCH_POLL_INTERVAL_SECONDS.into()),
                    cancel: Some(self.cancel.clone()),
                },
            )
            .await?;
        if running.id != instance.id || service::transport(&running, true)? != Transport::Service {
            return Err(failure(
                "launched instance failed service transport validation",
            ));
        }
        Ok((running, binding))
    }

    pub async fn launch(
        &self,
        args: &LaunchArgs,
        config: &ParsedConfig,
        plan: service::Plan,
        work: Vec<Action>,
    ) -> Result<i32> {
        let _lock = trust::lock(&self.registry.root)?;
        self.registry.reconcile(self.cloud, true).await?;
        let (enrollment, delivery_key) = match args.service_options.enrollment {
            Some(EnrollmentArg::Fingerprint) => (Enrollment::Fingerprint, None),
            _ => (
                Enrollment::Secret,
                Some(
                    kleya_aws::enrollment::preflight(
                        self.sdk,
                        &self.registry.account,
                        &self.registry.region,
                    )
                    .await?,
                ),
            ),
        };
        let controller = trust::identity(&self.registry.root, true)?.public();
        let pending = Pending {
            controller,
            nonce: hex::encode(trust::random()?),
            enrollment,
            delivery_key,
            account: self.registry.account.clone(),
            region: self.registry.region.clone(),
        };
        let (instance, binding) = self.submit(plan, config, &pending).await?;
        let until = deadline();
        let id = &instance.id;
        let name = instance
            .name
            .as_ref()
            .map_or("-", kleya_core::model::instance::InstanceName::as_str);
        println!(
            "launched: id={id} name={name} dns={}",
            instance.public_dns.as_deref().unwrap_or("-")
        );
        let wait = args.wait_bootstrap || !work.is_empty();
        let mut fp = None;
        if enrollment == Enrollment::Fingerprint {
            eprintln!("controller {controller}, target {id}. Verify kleya service fingerprint through an independent console.");
            if wait {
                eprintln!("Enter the full service fingerprint:");
                fp = Some(read_fingerprint(until, self.cancel, id).await?);
            } else {
                println!("enroll with: kleya remote enroll {id} --fingerprint SHA256_HEX");
            }
        }
        if !args.connect {
            println!("connect with: kleya connect {id}");
        }
        if !wait {
            return Ok(0);
        }
        self.session(binding, work, fp.as_deref(), until).await
    }

    pub async fn access(
        &self,
        instance: &Instance,
        action: Option<&RemoteCommand>,
        until: Instant,
    ) -> Result<i32> {
        let id = &instance.id;
        let lock = trust::lock(&self.registry.root)?;
        if let Err(e) = self.registry.reconcile(self.cloud, false).await {
            // An unresolved launch refuses new launches and its own enrollment.
            // It must not lock out a box that already holds a trust record.
            if self.registry.read(id)?.is_none() {
                return Err(e);
            }
            eprintln!("warning: {e}");
        }
        if instance.state == InstanceState::Terminated {
            self.registry.forget(id)?;
            return Err(failure("instance terminated"));
        }
        if !matches!(
            instance.state,
            InstanceState::Running | InstanceState::Pending
        ) {
            return Err(failure("instance is not available"));
        }
        let binding = self
            .registry
            .read(id)?
            .ok_or_else(|| failure("missing service trust record"))?;
        let mut manual = None;
        let op = match action {
            None => {
                terminal::dimensions()?;
                Action::Shell
            }
            Some(RemoteCommand::Configure { file, .. }) => machine(file)?,
            Some(RemoteCommand::Apply { file, .. }) => Action::Apply(JobInput::load(file)?),
            Some(RemoteCommand::Exec { argv, .. } | RemoteCommand::Harness { argv, .. }) => {
                validate_argv(argv)?;
                let pty = matches!(action, Some(RemoteCommand::Harness { pty: true, .. }));
                if pty {
                    terminal::dimensions()?;
                }
                Action::Exec(argv.clone(), pty)
            }
            Some(RemoteCommand::Terminal {
                local_adapter,
                argv,
                ..
            }) => {
                validate_argv(argv)?;
                if let Some(path) = local_adapter {
                    if binding.state == State::Revoked {
                        return Err(failure("revoked service"));
                    }
                    if binding.state == State::Pending
                        && binding.enrollment == Enrollment::Fingerprint
                    {
                        return Err(failure("verify this instance with remote enroll --fingerprint before connecting"));
                    }
                    drop(lock);
                    return self.local_terminal(path, id, argv).await;
                }
                Action::Terminal(argv.clone())
            }
            Some(RemoteCommand::Enroll {
                fingerprint: fp, ..
            }) => {
                manual = Some(fp.as_str());
                Action::Enroll
            }
            // Dispatched to `update`, which does not use a session.
            Some(RemoteCommand::Update { .. }) => return Err(wire::protocol()),
            Some(RemoteCommand::Revoke { .. }) => {
                if binding.state != State::Paired {
                    return Err(failure("revocation requires a paired instance"));
                }
                Action::Revoke
            }
            Some(RemoteCommand::Copy {
                source,
                dest,
                force,
                resume,
                ..
            }) => copy::plan(source, dest, *force, *resume)?,
        };
        op.validate()?;
        self.session(binding, vec![op], manual, until).await
    }

    /// One `kleya remote` command against a resolved box.
    pub async fn remote(
        &self,
        instance: &Instance,
        action: &RemoteCommand,
        until: Instant,
    ) -> Result<i32> {
        if let RemoteCommand::Update { binary, .. } = action {
            return self.update(instance, binary.as_deref(), until).await;
        }
        self.access(instance, Some(action), until).await
    }

    /// Push the service of this revision to a paired box. `binary` is the
    /// executable to push, where the release of this version is not it.
    pub async fn update(
        &self,
        instance: &Instance,
        binary: Option<&Path>,
        until: Instant,
    ) -> Result<i32> {
        let id = &instance.id;
        let root = &self.registry.root;
        let _lock = trust::lock(root)?;
        if !matches!(
            instance.state,
            InstanceState::Running | InstanceState::Pending
        ) {
            return Err(failure("instance is not available"));
        }
        let mut binding = self
            .registry
            .read(id)?
            .ok_or_else(|| failure("missing service trust record"))?;
        let key = trust::identity(root, false)?;
        if binding.controller != key.public() || binding.state != State::Paired {
            return Err(failure("only a box paired with this controller is updated"));
        }
        let origin = match binary {
            Some(path) => Origin::File(path.to_owned()),
            None => Origin::Release(crate::update::release::Source::from_env()?),
        };
        origin.check().await?;
        // The daemon holds the endpoint and its sessions are of no use here.
        if super::broker::reachable(root) && super::broker::halt(root).await? == Halt::Busy {
            return Err(failure(
                "another command is using the connection to the box: retry when it has finished",
            ));
        }
        let _owner = trust::lock(&root.join("daemon"))?;
        let endpoint = wire::endpoint(key, true).await?;
        let path = self.registry.path(id);
        let mut admission = Admission {
            record: &mut binding,
            path: &path,
            fingerprint: None,
            provider: None,
        };
        let result = tokio::select! {
            () = self.cancel.cancelled() => Err(Error::Cancelled { instance: id.clone() }),
            result = push::run(&endpoint, &mut admission, &origin, until) => result,
            result = self.watch_shutdown(id) => result,
        };
        wire::close(&endpoint).await;
        result
    }

    async fn local_terminal(&self, path: &Path, id: &InstanceId, argv: &[String]) -> Result<i32> {
        let adapter = TerminalAdapter::parse(&storage::read(path, FILE_MAX)?)?;
        let mut cmd = terminal::command(&adapter)?;
        cmd.env("KLEYA_EXPECTED_ACCOUNT", &self.registry.account)
            .arg(std::env::current_exe()?)
            .args(["--provider", "aws", "--region", &self.registry.region]);
        cmd.args(["--profile", self.profile.unwrap_or("default")]);
        // A terminal may start the command without this process environment.
        cmd.args(["--expected-account", &self.registry.account]);
        cmd.args(["remote", "harness", "--pty", id.as_str(), "--"])
            .args(argv);
        let reference = tokio::select! {
            () = self.cancel.cancelled() => return Err(Error::Cancelled { instance: id.clone() }),
            result = terminal::launch(cmd, adapter.result) => result?,
        };
        println!("{reference}");
        Ok(0)
    }
}

async fn read_fingerprint(
    until: Instant,
    cancel: &CancellationToken,
    id: &InstanceId,
) -> Result<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tty = File::open("/dev/tty")?;
    std::thread::Builder::new().spawn(move || {
        let mut line = String::new();
        let result = BufReader::new(tty)
            .read_line(&mut line)
            .map(|_| line.trim().to_owned());
        let _ = tx.send(result);
    })?;
    tokio::select! {
    ()=cancel.cancelled()=>Err(Error::Cancelled{instance:id.clone()}),
    r=tokio::time::timeout_at(until,rx)=>Ok(r.map_err(|_|Error::CloudInitFailed{status:"fingerprint wait expired".into()})?.map_err(wire::channel_error)??),
    }
}
