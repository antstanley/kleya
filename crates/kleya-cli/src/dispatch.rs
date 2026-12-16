use std::sync::Arc;

use kleya_core::commands::{
    connect::{ConnectOpts, ConnectService},
    launch::{LaunchOpts, LaunchService},
    list::ListService,
    template::TemplateService,
    terminate::TerminateService,
};
use kleya_core::ports::cloud_compute::CloudCompute;
use kleya_core::ports::id_gen::AdjAnimalIdGen;
use kleya_core::ports::key_store::KeyStore;
use kleya_core::{JsonList, ParsedConfig};

use clap::CommandFactory as _;

use crate::clap_args::{Cli, Cmd, ConfigCmd, TemplateCmd};
use crate::config_loader;
use crate::key_store_fs::FsKeyStore;

fn select_profile<'a>(
    explicit: Option<&'a str>,
    aws: Option<&str>,
    file: &'a str,
) -> kleya_core::Result<Option<&'a str>> {
    let selected = if let Some(name) = explicit {
        name
    } else if aws.is_some_and(|name| !name.trim().is_empty()) {
        return Ok(None);
    } else if file == "default" {
        return Ok(aws.map(|_| "default"));
    } else {
        file
    };
    if selected.trim().is_empty() {
        return Err(kleya_core::Error::ConfigInvalid {
            reason: "AWS profile must not be blank".into(),
        });
    }
    Ok(Some(selected))
}

async fn aws_compute(
    region: &str,
    explicit: Option<&str>,
    file: &str,
) -> kleya_core::Result<(
    kleya_aws::ec2::AwsEc2,
    aws_config::SdkConfig,
    Option<String>,
)> {
    let aws = std::env::var("AWS_PROFILE").ok();
    let profile = select_profile(explicit, aws.as_deref(), file)?;
    let selected = profile
        .or(aws.as_deref().filter(|v| !v.is_empty()))
        .map(str::to_owned);
    let sdk = kleya_aws::client::load_config(region, None, profile).await;
    let compute = kleya_aws::ec2::AwsEc2 {
        ec2: Arc::new(aws_sdk_ec2::Client::new(&sdk)),
        ssm: Arc::new(aws_sdk_ssm::Client::new(&sdk)),
        region: region.into(),
    };
    Ok((compute, sdk, selected))
}

fn check_service(target: &kleya_core::model::instance::Instance) -> kleya_core::Result<()> {
    if !target
        .tags
        .iter()
        .any(|t| t.key() == "kleya:managed" && t.value() == "true")
    {
        return Err(kleya_core::Error::UnmanagedInstance {
            instance: target.id.clone(),
        });
    }
    if kleya_core::commands::service::transport(target, false)?
        != kleya_core::commands::service::Transport::Service
    {
        return Err(kleya_core::Error::ConfigInvalid {
            reason: "remote commands require a service instance".into(),
        });
    }
    Ok(())
}

async fn update(
    a: &crate::clap_args::UpdateArgs,
    cancel: &tokio_util::sync::CancellationToken,
) -> kleya_core::Result<i32> {
    let options = crate::update::Options {
        check: a.check,
        yes: a.yes,
        pre: a.pre,
        version: a.release.clone(),
    };
    crate::update::run(&options, cancel).await
}

async fn service(
    action: Option<&crate::clap_args::ServiceCommand>,
    cancel: tokio_util::sync::CancellationToken,
) -> kleya_core::Result<i32> {
    // What a box runs a pushed executable for, before it lets it take over.
    if matches!(action, Some(crate::clap_args::ServiceCommand::Revision)) {
        println!("{}", crate::remote::revision::LOCAL);
        return Ok(0);
    }
    crate::remote::daemon::run(action.is_some(), cancel)
        .await
        .map(|()| 0)
}

pub async fn run(
    mut cli: Cli,
    cancel: tokio_util::sync::CancellationToken,
) -> kleya_core::Result<i32> {
    use crate::remote::operator::{self, Operator};
    use kleya_core::commands::service::{self, Transport};
    if let Cmd::Daemon { action } = cli.command {
        return crate::remote::broker::manage(action, cancel).await;
    }
    if let Cmd::Update(a) = &cli.command {
        return update(a, &cancel).await;
    }
    let until = operator::deadline();
    if let Cmd::Service { action } = &cli.command {
        return service(action.as_ref(), cancel).await;
    }
    let mut config = Arc::new(config_loader::load(cli.config.as_deref())?);
    resolve_provider(cli.provider.as_deref(), config.provider)?;
    let region = cli
        .region
        .clone()
        .unwrap_or_else(|| config.default_region.as_str().to_string());
    let (compute, sdk, selection) =
        aws_compute(&region, cli.profile.as_deref(), &config.default_profile).await?;
    let compute: Arc<dyn CloudCompute> = Arc::new(compute);
    let selected = selection.as_deref();
    let expected = cli.expected_account.clone();
    let expected = expected.as_deref();
    match &mut cli.command {
        Cmd::Launch(a) if !a.service_options.ssh => {
            let (plan, work) = operator::prepare(a, &config, compute.as_ref()).await?;
            if a.dry_run {
                return Ok(0);
            }
            let op =
                Operator::new(&sdk, compute.as_ref(), &region, selected, expected, &cancel).await?;
            return Box::pin(op.launch(a, &config, plan, work)).await;
        }
        Cmd::Remote { action } => {
            let target = service::resolve(compute.as_ref(), action.handle(), None, &region).await?;
            check_service(&target)?;
            let op =
                Operator::new(&sdk, compute.as_ref(), &region, selected, expected, &cancel).await?;
            return Box::pin(op.remote(&target, action, until)).await;
        }
        Cmd::Connect(a) => {
            let target =
                service::resolve(compute.as_ref(), &a.name, a.instance_id.as_deref(), &region)
                    .await?;
            let op =
                Operator::new(&sdk, compute.as_ref(), &region, selected, expected, &cancel).await?;
            if service::transport(&target, op.registry.read(&target.id)?.is_some())?
                == Transport::Service
            {
                if a.print || a.no_tmux || a.tmux_session.is_some() || a.attachment.explicit() {
                    return Err(kleya_core::Error::ConfigInvalid {
                        reason: "SSH options cannot be used with a service instance".into(),
                    });
                }
                return Box::pin(op.access(&target, None, until)).await;
            }
            a.instance_id = Some(target.id.to_string());
        }
        Cmd::Terminate(a) => {
            if !a.yes && !confirm(&format!("terminate '{}'", a.name))? {
                return Err(kleya_core::Error::UserAborted);
            }
            let id = TerminateService {
                compute: compute.clone(),
                region: region.clone(),
            }
            .terminate_by_handle(&a.name)
            .await?;
            if let Ok(op) =
                Operator::new(&sdk, compute.as_ref(), &region, selected, expected, &cancel).await
            {
                op.confirm_termination(&id).await?;
            } else {
                eprintln!("termination submitted for {id}, unable to check local binding");
            }
            return Ok(0);
        }
        _ => {}
    }
    apply_attachment(&cli, &mut config)?;
    let key_store: Arc<dyn KeyStore> = Arc::new(FsKeyStore::from_parsed(&config)?);
    execute(
        cli,
        config,
        region,
        compute,
        key_store,
        cancel,
        crate::ssh_probe::probe_ssh_ready,
        crate::attachment::attach,
    )
    .await
    .map(|()| 0)
}

/// Resolve the effective provider given the CLI override (if any) and the
/// value parsed from the user's config. The CLI override wins.
pub(crate) fn resolve_provider(
    cli_provider: Option<&str>,
    config_provider: kleya_core::parsed_config::Provider,
) -> kleya_core::Result<kleya_core::parsed_config::Provider> {
    match cli_provider {
        Some(s) => kleya_core::parsed_config::Provider::parse(s),
        None => Ok(config_provider),
    }
}

pub async fn run_with(
    cli: Cli,
    mut config: Arc<ParsedConfig>,
    region: String,
    compute: Arc<dyn CloudCompute>,
    key_store: Arc<dyn KeyStore>,
    cancel: tokio_util::sync::CancellationToken,
) -> kleya_core::Result<()> {
    if !matches!(&cli.command,Cmd::Launch(a) if !a.service_options.ssh) {
        apply_attachment(&cli, &mut config)?;
    }
    execute(
        cli,
        config,
        region,
        compute,
        key_store,
        cancel,
        crate::ssh_probe::probe_ssh_ready,
        crate::attachment::attach,
    )
    .await
}

fn apply_attachment(cli: &Cli, config: &mut Arc<ParsedConfig>) -> kleya_core::Result<()> {
    match &cli.command {
        Cmd::Launch(a) => a.attachment.apply(config, a.connect && !a.dry_run)?,
        Cmd::Connect(a) => a.attachment.apply(config, true)?,
        _ => {}
    }
    if matches!(&cli.command, Cmd::Launch(a) if a.connect && !a.dry_run)
        || matches!(&cli.command, Cmd::Connect(a) if !a.print)
    {
        crate::session::preflight(&config.ssh)?;
    }
    Ok(())
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
async fn execute(
    cli: Cli,
    config: Arc<ParsedConfig>,
    region: String,
    compute: Arc<dyn CloudCompute>,
    key_store: Arc<dyn KeyStore>,
    cancel: tokio_util::sync::CancellationToken,
    probe: impl AsyncFn(
        &str,
        &kleya_core::model::instance::InstanceId,
        &tokio_util::sync::CancellationToken,
    ) -> kleya_core::Result<()>,
    attach: impl AsyncFn(&kleya_core::commands::connect::ConnectPlan) -> kleya_core::Result<()>,
) -> kleya_core::Result<()> {
    match cli.command {
        Cmd::Daemon { .. } | Cmd::Service { .. } | Cmd::Remote { .. } | Cmd::Update(_) => {
            Err(kleya_core::Error::ConfigInvalid {
                reason: "remote commands require a verified provider context".into(),
            })
        }
        Cmd::Launch(args) if !args.service_options.ssh => {
            crate::remote::operator::prepare(&args, &config, compute.as_ref()).await?;
            if args.dry_run {
                Ok(())
            } else {
                Err(kleya_core::Error::ConfigInvalid {
                    reason: "service launch requires verified provider context".into(),
                })
            }
        }
        Cmd::Template { action } => match action {
            TemplateCmd::Create(args) => {
                let spec = build_template_spec(&config, &args.name, &args).await?;
                TemplateService {
                    compute,
                    config: config.clone(),
                }
                .create(spec)
                .await
                .map(|_| ())
            }
            TemplateCmd::Update(args) => {
                let create_args = crate::clap_args::TemplateCreateArgs {
                    name: args.name.clone(),
                    ami: args.ami,
                    instance_type: args.instance_type,
                    key_name: args.key_name,
                    user_data: args.user_data,
                };
                let spec = build_template_spec(&config, &args.name, &create_args).await?;
                let svc = TemplateService {
                    compute: compute.clone(),
                    config: config.clone(),
                };
                let template_name = kleya_core::model::template::TemplateName::new(&args.name)?;
                let summary = compute
                    .template_get_by_name(&template_name)
                    .await?
                    .ok_or_else(|| kleya_core::Error::TemplateNotFound {
                        name: template_name.clone(),
                    })?;
                svc.update(&summary.id, spec).await.map(|_| ())
            }
            TemplateCmd::List(args) => {
                let svc = TemplateService {
                    compute: compute.clone(),
                    config: config.clone(),
                };
                let list = svc.list().await?;
                if args.json {
                    let json = serde_json::to_string_pretty(&JsonList::new(&list))
                        .map_err(|e| kleya_core::Error::Io(std::io::Error::other(e)))?;
                    println!("{json}");
                } else {
                    for t in list {
                        println!("{}\t{}\tv{}", t.id, t.name, t.latest_version.0);
                    }
                }
                Ok(())
            }
            TemplateCmd::Delete { name, yes } => {
                if !yes && !confirm(&format!("delete template '{name}'"))? {
                    return Err(kleya_core::Error::UserAborted);
                }
                let template_name = kleya_core::model::template::TemplateName::new(name)?;
                TemplateService { compute, config }
                    .delete_by_name(&template_name)
                    .await
            }
        },
        Cmd::Launch(args) => {
            let svc = LaunchService {
                compute: compute.clone(),
                key_store: key_store.clone(),
                id_gen: Arc::new(AdjAnimalIdGen),
                config: config.clone(),
            };
            let market = args.market.map(|m| match m {
                crate::clap_args::Market::OnDemand => {
                    kleya_core::model::market::MarketKind::OnDemand
                }
                crate::clap_args::Market::Spot => kleya_core::model::market::MarketKind::Spot,
            });
            let connect = args.connect;
            let do_wait = effective_wait_bootstrap(&args);
            let opts = LaunchOpts {
                template_name: args.template,
                instance_name: args.name.clone(),
                instance_type: args.instance_type,
                market,
                dry_run: args.dry_run,
                regenerate_key: args.regenerate_key,
                cancel: Some(cancel.clone()),
            };
            if opts.dry_run {
                let plan = svc.plan(&opts).await?;
                println!(
                    "template={} instance={} key={} ami={}",
                    plan.template,
                    plan.instance_name.as_str(),
                    plan.key_name,
                    plan.ami_id
                );
                return Ok(());
            }
            let res = svc.run(opts).await?;
            if let Some(inst) = &res {
                println!(
                    "launched: id={} name={} dns={}",
                    inst.id.as_str(),
                    inst.name
                        .as_ref()
                        .map_or("-", kleya_core::model::instance::InstanceName::as_str),
                    inst.public_dns.as_deref().unwrap_or("-"),
                );
                if !connect {
                    let handle = inst
                        .name
                        .as_ref()
                        .map_or_else(|| inst.id.as_str().to_string(), |n| n.as_str().to_string());
                    println!("connect with: kleya connect {handle}");
                }
                if connect || do_wait {
                    let endpoint =
                        inst.public_dns
                            .clone()
                            .ok_or_else(|| kleya_core::Error::NoPublicDns {
                                instance: inst.id.clone(),
                            })?;
                    probe(&endpoint, &inst.id, &cancel).await?;
                    let svc = ConnectService {
                        compute,
                        key_store,
                        config,
                        region,
                    };
                    if do_wait {
                        let key = svc.resolve_key(inst)?;
                        let key_path = svc.key_store.private_path(&key)?;
                        crate::ssh_probe::wait_cloud_init_cancellable(
                            &key_path,
                            &svc.config.ssh.user,
                            &endpoint,
                            &inst.id,
                            &cancel,
                        )
                        .await?;
                    }
                    if connect {
                        let plan = svc
                            .plan(&ConnectOpts {
                                handle: inst
                                    .name
                                    .as_ref()
                                    .map_or(inst.id.as_str().to_string(), |n| n.as_str().into()),
                                explicit_instance_id: Some(inst.id.as_str().into()),
                                no_tmux: false,
                                tmux_session: None,
                            })
                            .await?;
                        return attach(&plan).await;
                    }
                }
            }
            Ok(())
        }
        Cmd::List(args) => {
            let list = ListService { compute }.list_managed().await?;
            if args.json {
                let json = serde_json::to_string_pretty(&JsonList::new(&list))
                    .map_err(|e| kleya_core::Error::Io(std::io::Error::other(e)))?;
                println!("{json}");
            } else {
                for i in list {
                    println!(
                        "{}\t{}\t{:?}\t{}",
                        i.id.as_str(),
                        i.name
                            .as_ref()
                            .map_or("-", kleya_core::model::instance::InstanceName::as_str),
                        i.state,
                        i.public_dns.unwrap_or_else(|| "-".into()),
                    );
                }
            }
            Ok(())
        }
        Cmd::Connect(args) => {
            let svc = ConnectService {
                compute,
                key_store,
                config,
                region,
            };
            let plan = svc
                .plan(&ConnectOpts {
                    handle: args.name,
                    explicit_instance_id: args.instance_id,
                    no_tmux: args.no_tmux,
                    tmux_session: args.tmux_session,
                })
                .await?;
            if args.print {
                args.attachment.preview(&plan);
                return Ok(());
            }
            probe(&plan.endpoint, &plan.instance_id, &cancel).await?;
            attach(&plan).await
        }
        Cmd::Terminate(args) => {
            if !args.yes && !confirm(&format!("terminate '{}'", args.name))? {
                return Err(kleya_core::Error::UserAborted);
            }
            TerminateService {
                compute,
                region: region.clone(),
            }
            .terminate_by_handle(&args.name)
            .await
            .map(|_| ())
        }
        Cmd::Config { action } => match action {
            ConfigCmd::Show => {
                let s = toml::to_string_pretty(&config.raw)
                    .map_err(|e| kleya_core::Error::Io(std::io::Error::other(e)))?;
                println!("{s}");
                Ok(())
            }
            ConfigCmd::Path => {
                println!(
                    "{}",
                    config_loader::resolved_path(cli.config.as_deref())
                        .unwrap_or_else(|| "<defaults; no file loaded>".into())
                );
                Ok(())
            }
        },
        Cmd::Completions(args) => {
            let _ = (config, region, compute, key_store, cancel);
            let mut cmd = Cli::command();
            clap_complete::generate(args.shell, &mut cmd, "kleya", &mut std::io::stdout());
            Ok(())
        }
    }
}

async fn build_template_spec(
    config: &Arc<ParsedConfig>,
    name: &str,
    args: &crate::clap_args::TemplateCreateArgs,
) -> kleya_core::Result<kleya_core::model::template::TemplateSpec> {
    use kleya_core::bootstrap::{
        encode::{encode_user_data, encode_user_data_passthrough},
        render::{render, BootstrapVars},
    };
    use kleya_core::model::{
        key::KeyName,
        region::AmiId,
        tag::Tag,
        template::{TemplateName, TemplateSpec},
    };

    let template_name = TemplateName::new(name)?;
    let template_cfg = config.template(&template_name);
    let key_name = match (
        &args.key_name,
        template_cfg.and_then(|t| t.key_name.as_ref()),
    ) {
        (Some(k), _) => KeyName::new(k)?,
        (None, Some(k)) => k.clone(),
        (None, None) => config.default_key_name.clone(),
    };
    let instance_type = args
        .instance_type
        .clone()
        .or_else(|| template_cfg.and_then(|t| t.instance_type.clone()))
        .unwrap_or_else(|| config.default_instance_type.clone());
    let ami_id = match (&args.ami, template_cfg.and_then(|t| t.ami_id.as_ref())) {
        (Some(s), _) => Some(AmiId::new(s)?),
        (None, Some(a)) => Some(a.clone()),
        (None, None) => None,
    };
    let user_data_b64 = if let Some(path) = &args.user_data {
        let bytes = tokio::fs::read(path).await?;
        let raw = String::from_utf8(bytes).map_err(|e| kleya_core::Error::UserDataNotUtf8 {
            reason: e.to_string(),
        })?;
        encode_user_data_passthrough(&raw)?
    } else {
        let vars = BootstrapVars::from_config(&config.bootstrap);
        encode_user_data(&render(&vars)?)?
    };
    let mut tags = vec![Tag::new("Project", "kleya")?];
    if let Some(t) = template_cfg {
        tags.extend(t.tags.iter().cloned());
    }
    let security_group_ids = template_cfg.map_or_default(|t| t.security_group_ids.clone());
    let subnet_id = template_cfg.and_then(|t| t.subnet_id.clone());
    Ok(TemplateSpec {
        name: template_name,
        ami_id,
        ami_alias: None,
        instance_type,
        key_name,
        security_group_ids,
        subnet_id,
        market: config.default_market,
        spot_type: config.default_spot_type,
        tags,
        user_data_base64: user_data_b64,
    })
}

pub(crate) fn effective_wait_bootstrap(args: &crate::clap_args::LaunchArgs) -> bool {
    args.wait_bootstrap || (args.connect && !args.no_wait_bootstrap)
}

pub(crate) fn confirm(action: &str) -> kleya_core::Result<bool> {
    use std::io::Write as _;
    eprint!("{action}? [y/N] ");
    std::io::stderr().flush()?;
    let mut buf = String::new();
    std::io::stdin().read_line(&mut buf)?;
    let answer = buf.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clap_args::LaunchArgs;

    fn args(connect: bool, wait: bool, no_wait: bool) -> LaunchArgs {
        LaunchArgs {
            service_options: crate::clap_args::ServiceOptions::default(),
            attachment: crate::attachment::Attachment::default(),
            template: None,
            name: None,
            instance_type: None,
            market: None,
            connect,
            wait_bootstrap: wait,
            no_wait_bootstrap: no_wait,
            dry_run: false,
            regenerate_key: false,
        }
    }

    #[test]
    fn effective_wait_explicit_flag_wins() {
        assert!(effective_wait_bootstrap(&args(false, true, false)));
        assert!(effective_wait_bootstrap(&args(false, true, true)));
    }

    #[test]
    fn effective_wait_connect_implies_wait() {
        assert!(effective_wait_bootstrap(&args(true, false, false)));
    }

    #[test]
    fn effective_wait_connect_with_no_wait_skips() {
        assert!(!effective_wait_bootstrap(&args(true, false, true)));
    }

    #[test]
    fn effective_wait_neither_default_false() {
        assert!(!effective_wait_bootstrap(&args(false, false, false)));
    }

    #[test]
    fn resolve_provider_uses_config_when_cli_absent() {
        let got = resolve_provider(None, kleya_core::parsed_config::Provider::Aws)
            .expect("config-only resolve succeeds");
        assert_eq!(got, kleya_core::parsed_config::Provider::Aws);
    }

    #[test]
    fn resolve_provider_accepts_aws_override() {
        let got = resolve_provider(Some("aws"), kleya_core::parsed_config::Provider::Aws)
            .expect("aws override accepted");
        assert_eq!(got, kleya_core::parsed_config::Provider::Aws);
    }

    #[test]
    fn resolve_provider_rejects_fly_override() {
        let err = resolve_provider(Some("fly"), kleya_core::parsed_config::Provider::Aws)
            .expect_err("fly override rejected");
        match err {
            kleya_core::Error::ConfigInvalid { reason } => {
                assert!(reason.contains("fly"), "reason: {reason}");
            }
            other => panic!("expected ConfigInvalid, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod profiles {
    use super::select_profile;
    use aws_sdk_ec2::config::{
        interceptors::BeforeTransmitInterceptorContextRef, ConfigBag, Intercept, RuntimeComponents,
    };
    use clap::Parser as _;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    #[derive(Clone, Debug)]
    struct CheckSigner {
        expected: &'static str,
        signed: Arc<AtomicBool>,
    }

    impl Intercept for CheckSigner {
        fn name(&self) -> &'static str {
            "CheckSigner"
        }

        fn read_before_transmit(
            &self,
            context: &BeforeTransmitInterceptorContextRef<'_>,
            _: &RuntimeComponents,
            _: &mut ConfigBag,
        ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
            let auth = context.request().headers().get("authorization").unwrap();
            assert!(auth.contains(&format!("Credential={}/", self.expected)));
            self.signed.store(true, Ordering::Relaxed);
            Err("offline test stopped before transmission".into())
        }
    }

    async fn check_clients(explicit: Option<&str>, file: &str, expected: &'static str) {
        let mut args = vec!["kleya", "list"];
        if let Some(flag) = explicit {
            args.extend(["--profile", flag]);
        }
        let cli = super::Cli::try_parse_from(args).unwrap();
        let (compute, _, _) = super::aws_compute("eu-west-1", cli.profile.as_deref(), file)
            .await
            .unwrap();
        assert_eq!(compute.ec2.config().region(), compute.ssm.config().region());
        let check = CheckSigner {
            expected,
            signed: Arc::default(),
        };
        assert!(compute
            .ec2
            .describe_instances()
            .customize()
            .interceptor(check.clone())
            .send()
            .await
            .is_err());
        assert_eq!(
            check.signed.swap(false, Ordering::Relaxed),
            expected != "missing"
        );
        assert!(compute
            .ssm
            .get_parameter()
            .name("test")
            .customize()
            .interceptor(check.clone())
            .send()
            .await
            .is_err());
        assert_eq!(check.signed.load(Ordering::Relaxed), expected != "missing");
    }

    #[test]
    fn precedence() {
        for aws in [None, Some(""), Some(" "), Some("env")] {
            for file in ["default", "named", ""] {
                for flag in ["default", "override"] {
                    assert_eq!(select_profile(Some(flag), aws, file).unwrap(), Some(flag));
                }
                for blank in ["", "  "] {
                    assert!(select_profile(Some(blank), aws, file).is_err());
                }
                if aws == Some("env") {
                    assert_eq!(select_profile(None, aws, file).unwrap(), None);
                } else if file.is_empty() {
                    assert!(select_profile(None, aws, file).is_err());
                } else {
                    assert_eq!(
                        select_profile(None, aws, file).unwrap(),
                        (file != "default" || aws.is_some()).then_some(file)
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn offline_clients() {
        if std::env::var_os("KLEYA_PROFILE_TEST_CHILD").is_some() {
            if std::env::var_os("KLEYA_PROFILE").is_some() {
                check_clients(None, "default", "named").await;
                check_clients(Some("default"), "named", "default").await;
            } else {
                let env = (std::env::var("AWS_PROFILE").as_deref() == Ok("env")).then_some("env");
                let absent = super::config_loader::load(None).unwrap();
                check_clients(None, &absent.default_profile, env.unwrap_or("default")).await;
                for file in ["default", "named"] {
                    check_clients(None, file, env.unwrap_or(file)).await;
                }
                check_clients(Some("default"), "named", "default").await;
                check_clients(Some("named"), "default", "named").await;
                check_clients(Some("missing"), "named", "missing").await;
            }
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("credentials");
        std::fs::write(
            &file,
            ["default", "named", "env"]
                .map(|name| {
                    format!("[{name}]\naws_access_key_id={name}\naws_secret_access_key=fake\n")
                })
                .concat(),
        )
        .unwrap();
        for (aws, kleya) in [
            (None, None),
            (Some(""), None),
            (Some("  "), None),
            (Some("env"), None),
            (Some("env"), Some("named")),
        ] {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .env_clear()
                .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|path| ("LLVM_PROFILE_FILE", path)))
                .env("HOME", dir.path())
                .env("AWS_SHARED_CREDENTIALS_FILE", &file)
                .env("AWS_EC2_METADATA_DISABLED", "true")
                .env("KLEYA_PROFILE_TEST_CHILD", "1");
            #[cfg(target_os = "macos")]
            child.env("SSL_CERT_FILE", "/etc/ssl/cert.pem");
            if let Some(value) = aws {
                child.env("AWS_PROFILE", value);
            }
            if let Some(value) = kleya {
                child.env("KLEYA_PROFILE", value);
            }
            assert!(child
                .args(["--exact", "dispatch::profiles::offline_clients"])
                .status()
                .unwrap()
                .success());
        }
    }
}

#[cfg(test)]
mod attachment_tests {
    use super::*;
    use clap::Parser as _;
    use kleya_core::test_support::{InMemoryCompute, InMemoryKeyStore};
    #[tokio::test]
    async fn both_routes_honor_session_selection() {
        use kleya_core::sources::Provider as P;
        for (provider, preset, selector, identity) in [
            (
                P::SshAgent,
                "git",
                "current",
                "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            ),
            (P::Gh, "github", "github.com", "alice"),
            (P::Credsd, "aws", "dev", "111122223333/Dev"),
            (P::AwsSso, "aws", "dev", "111122223333/Dev"),
            (P::Gcloud, "gcp", "alice@example.com", "alice@example.com"),
            (
                P::Az,
                "azure",
                "https://dev.vault.azure.net/secrets/name/0123456789abcdef0123456789abcdef",
                "11111111-1111-4111-8111-111111111111/22222222-2222-4222-8222-222222222222",
            ),
            (
                P::Op,
                "agent",
                "aaaaaaaaaaaaaaaaaaaaaaaaaa/bbbbbbbbbbbbbbbbbbbbbbbbbb/cccccccccccccccccccccccccc",
                "alice",
            ),
            (
                P::MacosKeychain,
                "cloudflare",
                "dns",
                "0123456789abcdef0123456789abcdef",
            ),
            (P::WindowsCredentialManager, "agent", "dev", "alice"),
        ] {
            let compute = Arc::new(InMemoryCompute::new());
            let keys = Arc::new(InMemoryKeyStore::new());
            let mut config = kleya_core::Config::default();
            config.ssh.credential_sources.insert(
                preset.into(),
                kleya_core::sources::SessionSource {
                    provider,
                    selector: selector.into(),
                    identity: identity.into(),
                },
            );
            let config = Arc::new(config.parse().unwrap());
            for args in [
                &[
                    "launch",
                    "--ssh",
                    "--name",
                    "test",
                    "--connect",
                    "--no-wait-bootstrap",
                    "--creds",
                    preset,
                ][..],
                &["connect", "test", "--creds", preset],
            ] {
                let cli = Cli::parse_from(std::iter::once("kleya").chain(args.iter().copied()));
                let mut cfg = config.clone();
                apply_attachment(&cli, &mut cfg).unwrap();
                let result = execute(
                    cli,
                    cfg,
                    "eu-west-1".into(),
                    compute.clone(),
                    keys.clone(),
                    tokio_util::sync::CancellationToken::new(),
                    async |_, _, _| Ok(()),
                    async |plan| {
                        assert_eq!(plan.credentials.names(), [preset]);
                        assert!(plan
                            .command
                            .shell_quote()
                            .contains("kleya-session open env-only"));
                        assert_eq!(plan.credential_sources[preset].provider, provider);
                        crate::session::Session::new(plan).prepare(&mut |_| false)?;
                        Ok(())
                    },
                )
                .await;
                assert!(matches!(result, Err(kleya_core::Error::UserAborted)));
            }
        }
    }
    #[test]
    fn explicit_flags_fail_before_setup() {
        for args in [
            &["launch", "--creds", "git"][..],
            &["launch", "--connect", "--dry-run", "--no-creds", "agent"],
            &["connect", "x", "--creds", "aws", "--no-creds", "aws"],
            &["connect", "x", "--creds", "git,"],
        ] {
            let cli = Cli::parse_from(std::iter::once("kleya").chain(args.iter().copied()));
            let mut cfg = Arc::new(kleya_core::Config::default().parse().unwrap());
            assert!(matches!(
                apply_attachment(&cli, &mut cfg),
                Err(kleya_core::Error::ConfigInvalid { .. })
            ));
        }
    }
}
