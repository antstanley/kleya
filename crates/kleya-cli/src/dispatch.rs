//! Unified CLI command dispatcher with zero-provider bypass guarantees.

use clap::CommandFactory as _;
use kleya_core::{Config, Error, ParsedConfig, ProviderOverrides, Result};
use nix::{
    errno::Errno,
    sys::{
        select::{select, FdSet},
        termios::{tcflush, FlushArg},
        time::{TimeVal, TimeValLike as _},
    },
    unistd::read,
};
use std::{
    io::{self, IsTerminal as _},
    os::fd::AsFd as _,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

use crate::{
    caller,
    clap_args::{Cli, Cmd, ConfigCmd, LibraryCommand, SpaceCommand},
    config_loader, lost_node, output,
};

/// Dispatch a parsed CLI invocation.
///
/// Commands that do not require a cloud compute provider (`daemon`, `cap` local,
/// `node provider`, `status`, `space` local, `update`, `config`, `completions`, and paired
/// bare-metal/macOS `node` operations) never require or spawn a compute plugin.
pub async fn run(cli: Cli, cancel: CancellationToken) -> Result<i32> {
    if let Cmd::Completions(args) = &cli.command {
        let mut cmd = Cli::command();
        let mut script = Vec::new();
        clap_complete::generate(args.shell, &mut cmd, "kleya", &mut script);
        let script = String::from_utf8(script).map_err(|e| Error::Io(io::Error::other(e)))?;
        output::raw(&script)?;
        return Ok(0);
    }
    if let Cmd::Config {
        action: ConfigCmd::Path,
    } = &cli.command
    {
        output::line(
            config_loader::resolved_path(cli.config.as_deref())
                .unwrap_or_else(|| "<defaults; no file loaded>".into()),
        )?;
        return Ok(0);
    }

    if let Cmd::Library {
        action: LibraryCommand::StartServer { set, server },
    } = &cli.command
    {
        // A harness starts this in any directory, and no setting has a say in it.
        return Err(crate::library::start_server(set, server));
    }

    let cfg = config_for(&cli)?;
    let makes_space = matches!(
        cli.command,
        Cmd::Space {
            action: SpaceCommand::Init(_)
        }
    );
    caller::remember(&cfg, !makes_space);

    if let Cmd::Config {
        action: ConfigCmd::Show,
    } = &cli.command
    {
        let s = toml::to_string_pretty(&cfg.raw).map_err(|e| Error::Io(io::Error::other(e)))?;
        output::raw(&(s + "\n"))?;
        return Ok(0);
    }

    let done = Box::pin(run_command(cli, &cfg, &cancel)).await;
    match done {
        // The terminal has its usual modes again here.
        Err(error) => Err(lost_node::explained(error, &cfg, &cancel).await),
        Ok(code) => Ok(code),
    }
}

/// Run a command that needs the configuration `cfg`.
async fn run_command(cli: Cli, cfg: &ParsedConfig, cancel: &CancellationToken) -> Result<i32> {
    match cli.command {
        Cmd::Daemon { action } => crate::cap::run_daemon(action, cfg, cancel).await,
        Cmd::Cap { action } => crate::cap::run_cap(action, cfg, cancel).await,
        Cmd::Update(ref a) => {
            let options = crate::update::Options {
                check: a.check,
                yes: a.yes,
                pre: a.pre,
                version: a.release.clone(),
                json: a.json,
            };
            crate::update::run(&options, cfg, cancel).await
        }
        Cmd::Launch(ref args) => crate::node::run_launch(args, &cli, cfg, cancel).await,
        Cmd::List(ref args) => crate::node::run_list(args, &cli, cfg, cancel).await,
        Cmd::Status(ref args) => crate::status::run(&args.handles, args.json, cfg, cancel).await,
        Cmd::Connect(ref args) => crate::node::run_connect(args, &cli, cfg, cancel).await,
        Cmd::Terminate(ref args) => crate::terminate::run(args, &cli, cfg, cancel).await,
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
            Box::pin(crate::node::run_node(action, &cli_ctx, cfg, cancel)).await
        }
        Cmd::Task { ref action } => crate::task::run(action, &cli, cfg, cancel).await,
        Cmd::Space { action } => crate::space::run_space(action, cfg, cancel).await,
        Cmd::Creds { action } => crate::creds::run(action, cfg, cancel).await,
        Cmd::Library { ref action } => crate::library::run(action, &cli, cfg, cancel).await,
        Cmd::Config { .. } | Cmd::Completions(_) => Ok(0),
    }
}

/// The configuration for `cli`, with the defaults for a command that uses none.
///
/// Git runs `sign-commit` in its own directory. A file that cannot be found from there, or that
/// is being edited, must not keep it from signing a commit or checking a signature.
fn config_for(cli: &Cli) -> Result<ParsedConfig> {
    if let Cmd::Space {
        action: SpaceCommand::SignCommit(_),
    } = &cli.command
    {
        return Config::default().parse();
    }
    let mut cfg = config_loader::load(cli.config.as_deref())?;
    cfg.provider_overrides = ProviderOverrides {
        region: cli.region.clone(),
        profile: cli.profile.clone(),
    };
    Ok(cfg)
}

/// Ask `question`, which defaults to no.
pub(crate) fn confirm_question(question: &str) -> Result<bool> {
    output::prompt(format_args!("{question} [y/N] "))?;
    let mut buf = String::new();
    io::stdin().read_line(&mut buf)?;
    Ok(is_yes(&buf))
}

fn is_yes(line: &str) -> bool {
    let answer = line.trim();
    answer.eq_ignore_ascii_case("y") || answer.eq_ignore_ascii_case("yes")
}

/// Longest wait for input before the deadline and a cancellation are looked at again.
const ANSWER_POLL: Duration = Duration::from_millis(100);
/// Longest line that can be an answer, in bytes. A longer one means no.
const ANSWER_BYTES_MAX: usize = 256;
const _: () = assert!(ANSWER_POLL.as_millis() > 0 && ANSWER_BYTES_MAX >= "yes\r\n".len());

/// How a question that has a time limit ended. Only [`Answer::Yes`] is consent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    Yes,
    /// Any other line, or the end of the input.
    No,
    /// Nothing was entered in time.
    Late,
    Cancelled,
    /// Nobody can be asked, because stdin or stderr is not a terminal.
    NotAsked,
}

/// Whether somebody can see a question and answer it.
pub(crate) fn can_ask() -> bool {
    io::stdin().is_terminal() && output::stderr_is_terminal()
}

/// Drop what was typed at the terminal before a question that nobody can have seen yet. Input from
/// a pipe or a file stays.
pub(crate) fn drop_typed_ahead() -> Result<()> {
    if io::stdin().is_terminal() {
        tcflush(io::stdin(), FlushArg::TCIFLUSH).map_err(io::Error::from)?;
    }
    Ok(())
}

/// Ask `question`, which means no unless it is answered within `limit`.
///
/// What was typed before the question appeared does not count. The mode of the terminal is
/// never changed, and no thread is left waiting for input.
pub async fn ask_within(
    question: &str,
    limit: Duration,
    cancel: &CancellationToken,
) -> Result<Answer> {
    assert!(!limit.is_zero(), "nobody could answer");
    if !can_ask() {
        return Ok(Answer::NotAsked);
    }
    drop_typed_ahead()?;
    output::prompt(format_args!(
        "{question} [y/N] ({} s, then no) ",
        limit.as_secs()
    ))?;
    wait_for_answer(Some(Instant::now() + limit), cancel).await
}

/// Ask `question` for as long as it takes. An interrupt ends the wait.
///
/// What was typed before the question appeared does not count.
pub(crate) async fn ask_person(question: &str, cancel: &CancellationToken) -> Result<Answer> {
    if !can_ask() {
        return Ok(Answer::NotAsked);
    }
    tcflush(io::stdin(), FlushArg::TCIFLUSH).map_err(io::Error::from)?;
    output::prompt(format_args!("{question} [y/N] "))?;
    wait_for_answer(None, cancel).await
}

async fn wait_for_answer(deadline: Option<Instant>, cancel: &CancellationToken) -> Result<Answer> {
    let cancel = cancel.clone();
    let answer = tokio::task::spawn_blocking(move || read_answer(deadline, &cancel))
        .await
        .map_err(|err| Error::Io(io::Error::other(err)))??;
    if matches!(answer, Answer::Late | Answer::Cancelled) {
        // The cursor is still behind the question.
        output::hint("");
    }
    Ok(answer)
}

/// Read one line from stdin, without ever blocking for longer than [`ANSWER_POLL`].
fn read_answer(deadline: Option<Instant>, cancel: &CancellationToken) -> Result<Answer> {
    let stdin = io::stdin();
    let mut line = Vec::with_capacity(ANSWER_BYTES_MAX);
    loop {
        if cancel.is_cancelled() {
            return Ok(Answer::Cancelled);
        }
        let left = deadline.map_or(ANSWER_POLL, |deadline| {
            deadline.saturating_duration_since(Instant::now())
        });
        if left.is_zero() {
            return Ok(Answer::Late);
        }
        let micros = left.min(ANSWER_POLL).as_micros();
        let mut wait = TimeVal::microseconds(i64::try_from(micros).unwrap_or(0));
        let mut readable = FdSet::new();
        readable.insert(stdin.as_fd());
        match select(None, &mut readable, None, None, &mut wait) {
            Ok(0) | Err(Errno::EINTR) => continue,
            Ok(_) => {}
            Err(errno) => return Err(Error::Io(errno.into())),
        }
        let mut bytes = [0u8; ANSWER_BYTES_MAX];
        match read(&stdin, &mut bytes) {
            Err(Errno::EINTR | Errno::EAGAIN) => continue,
            // A terminal that has gone away reports an error in place of the end of its input.
            Ok(0) | Err(_) => return Ok(Answer::No),
            Ok(count) => line.extend_from_slice(&bytes[..count]),
        }
        if line.len() > ANSWER_BYTES_MAX {
            return Ok(Answer::No);
        }
        if line.contains(&b'\n') {
            let consent = std::str::from_utf8(&line).is_ok_and(is_yes);
            return Ok(if consent { Answer::Yes } else { Answer::No });
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_y_and_yes_are_consent() {
        for yes in ["y\n", "Y\n", "yes\n", " YES \r\n"] {
            assert!(is_yes(yes), "{yes:?}");
        }
        for no in ["", "\n", "n\n", "no\n", "yy\n", "yes please\n", "y\ny\n"] {
            assert!(!is_yes(no), "{no:?}");
        }
    }
}
