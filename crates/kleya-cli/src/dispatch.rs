//! Unified CLI command dispatcher with zero-provider bypass guarantees.

use clap::CommandFactory as _;
use kleya_core::{Error, Result};
use tokio_util::sync::CancellationToken;

use crate::{
    clap_args::{Cli, Cmd, ConfigCmd},
    config_loader,
};

/// Dispatch a parsed CLI invocation.
///
/// Commands that do not require a cloud compute provider (`daemon`, `cap` local,
/// `node provider`, `space` local, `update`, `config`, `completions`, and paired
/// bare-metal/macOS `node` operations) never require or spawn a compute plugin.
pub async fn run(cli: Cli, cancel: CancellationToken) -> Result<i32> {
    if let Cmd::Completions(args) = &cli.command {
        let mut cmd = Cli::command();
        clap_complete::generate(args.shell, &mut cmd, "kleya", &mut std::io::stdout());
        return Ok(0);
    }
    if let Cmd::Config {
        action: ConfigCmd::Path,
    } = &cli.command
    {
        println!(
            "{}",
            config_loader::resolved_path(cli.config.as_deref())
                .unwrap_or_else(|| "<defaults; no file loaded>".into())
        );
        return Ok(0);
    }

    let cfg = config_loader::load(cli.config.as_deref())?;

    if let Cmd::Config {
        action: ConfigCmd::Show,
    } = &cli.command
    {
        let s = toml::to_string_pretty(&cfg.raw)
            .map_err(|e| kleya_core::Error::Io(std::io::Error::other(e)))?;
        println!("{s}");
        return Ok(0);
    }

    match cli.command {
        Cmd::Daemon { action } => crate::cap::run_daemon(action, &cfg, &cancel).await,
        Cmd::Cap { action } => crate::cap::run_cap(action, &cfg, &cancel).await,
        Cmd::Update(ref a) => {
            let options = crate::update::Options {
                check: a.check,
                yes: a.yes,
                pre: a.pre,
                version: a.release.clone(),
                json: a.json,
            };
            crate::update::run(&options, &cfg, &cancel).await
        }
        Cmd::Launch(ref args) => crate::node::run_launch(args, &cli, &cfg, &cancel).await,
        Cmd::List(ref args) => crate::node::run_list(args, &cli, &cfg, &cancel).await,
        Cmd::Connect(ref args) => crate::node::run_connect(args, &cli, &cfg, &cancel).await,
        Cmd::Terminate(ref args) => crate::node::run_terminate(args, &cli, &cfg, &cancel).await,
        Cmd::Node { action } => {
            let cli_ctx = Cli {
                command: Cmd::Config {
                    action: ConfigCmd::Path,
                },
                config: cli.config,
                profile: cli.profile,
                region: cli.region,
                provider: cli.provider,
                expected_account: cli.expected_account,
                verbose: cli.verbose,
                log_format: cli.log_format,
            };
            crate::node::run_node(action, &cli_ctx, &cfg, &cancel).await
        }
        Cmd::Space { action } => crate::space::run_space(action, &cfg, &cancel).await,
        Cmd::Config { .. } | Cmd::Completions(_) => Ok(0),
    }
}

pub(crate) fn confirm(action: &str) -> Result<bool> {
    confirm_question(&format!("{action}?"))
}

/// Ask `question`, which defaults to no.
pub(crate) fn confirm_question(question: &str) -> Result<bool> {
    use std::io::Write as _;
    eprint!("{question} [y/N] ");
    std::io::stderr().flush()?;
    let mut buf = String::new();
    std::io::stdin().read_line(&mut buf)?;
    let answer = buf.trim().to_ascii_lowercase();
    Ok(answer == "y" || answer == "yes")
}

/// Ask `question` like [`confirm_question`], but stop waiting as soon as the user interrupts.
pub(crate) async fn confirm_or_cancel(
    question: String,
    cancel: &CancellationToken,
) -> Result<bool> {
    let (sender, answer) = tokio::sync::oneshot::channel();
    // Not a task of the runtime, which would wait for the answer before it shuts down.
    std::thread::spawn(move || {
        let _ = sender.send(confirm_question(&question));
    });
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(Error::UserAborted),
        answer = answer => answer.unwrap_or(Err(Error::UserAborted)),
    }
}
