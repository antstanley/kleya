//! `--preset` of the commands that start a program on a Node.

use crate::{
    bus::KleyadBus,
    clap_args::LaunchArgs,
    interrupt::wait_or_cancel,
    launch_rest::{commands_from, Step},
    node_session::{self, NodeSession},
    session::{
        say_how_to_go_on, AtTerminal, Consented, ForRun, Named, Plan, Purpose, Receiver, Terms,
    },
};
use kleya_core::{remote::Enrollment, ParsedConfig, Result};
use kleya_ipc::HostBinding;
use node_core::RunCredentialsId;
use tokio_util::sync::CancellationToken;

/// Read the names in `presets`. `None` if there are none.
pub(crate) fn secrets_named(
    presets: &[String],
    space: Option<&str>,
    cfg: &ParsedConfig,
) -> Result<Option<Named>> {
    if presets.is_empty() {
        return Ok(None);
    }
    Named::read(presets, space, cfg).map(Some)
}

/// Ask for the secrets of `what` on the Node `handle`, unless they are approved, and get their
/// values.
///
/// A Node that waits for its first contact is paired before, because the question names the
/// machine that gets them. `binding` is then the new one.
pub(crate) async fn secrets_for<'a>(
    named: Option<&'a Named>,
    cfg: &ParsedConfig,
    (handle, binding): (&str, &mut HostBinding),
    what: &str,
    cancel: &CancellationToken,
) -> Result<Option<ForRun<'a>>> {
    let Some(named) = named else {
        return Ok(None);
    };
    let plan = named.plan()?;
    // Boxed, because the future is large and part of those of most commands.
    let paired = Box::pin(node_session::paired(cfg, binding.clone()));
    *binding = wait_or_cancel(handle, cancel, paired).await?;
    let terms = Terms {
        receiver: Receiver::node(handle, binding),
        purpose: Purpose::Command(what),
    };
    let consented = plan.ask(&terms, &mut AtTerminal { cancel }).await?;
    ForRun::issue(&consented, handle, binding).map(Some)
}

/// The session in which `secrets` were to be sent. Without one, a launch says what does the rest.
pub(crate) fn or_say_left_out(
    session: Result<NodeSession>,
    secrets: Option<&ForRun<'_>>,
) -> Result<NodeSession> {
    session.inspect_err(|_| {
        if let Some(secrets) = secrets {
            secrets.say_left_out();
        }
    })
}

/// Send `secrets`, if there are any, and return what the request has to name.
pub(crate) async fn deliver(
    secrets: Option<ForRun<'_>>,
    bus: &mut KleyadBus,
) -> Result<Option<RunCredentialsId>> {
    match secrets {
        Some(secrets) => Box::pin(secrets.deliver(bus)).await.map(Some),
        None => Ok(None),
    }
}

/// Ask for the secrets of a launch, before there is a Node.
pub(crate) async fn ask_for_launch<'p, 'a>(
    plan: &'p Plan<'a>,
    args: &LaunchArgs,
    (name, enrollment): (&str, Enrollment),
    cancel: &CancellationToken,
) -> Result<Consented<'p, 'a>> {
    assert!(!args.dry_run, "a dry run asks nothing");
    let terms = Terms {
        receiver: Receiver::NewNode { name, enrollment },
        purpose: Purpose::Command(programs_of_launch(args)),
    };
    plan.ask(&terms, &mut AtTerminal { cancel }).await
}

/// The programs of a launch that get its secrets, as the question names them.
const fn programs_of_launch(args: &LaunchArgs) -> &'static str {
    match (args.remote_job.is_some(), args.connect) {
        (true, true) => "its job and its shell",
        (true, false) => "its job",
        (false, _) => "its shell",
    }
}

/// What the operator has agreed to send to the job and the shell of a launch.
pub(crate) struct LaunchSecrets<'a> {
    pub(crate) args: &'a LaunchArgs,
    pub(crate) cfg: &'a ParsedConfig,
    /// How the operator names the Node.
    pub(crate) handle: &'a str,
    pub(crate) consented: Option<&'a Consented<'a, 'a>>,
}

impl<'a> LaunchSecrets<'a> {
    /// The secrets for the job, or else for the shell, with their values from now.
    ///
    /// A session of another program can have ended while the Node started. Then the launch ends
    /// here, and the operator reads what does the rest.
    pub(crate) fn issue(&self, binding: &HostBinding, for_job: bool) -> Result<Option<ForRun<'a>>> {
        let Some(consented) = self.consented else {
            return Ok(None);
        };
        let first = if for_job { Step::Job } else { Step::Shell };
        let rest = commands_from(first, self.args, self.cfg, self.handle);
        debug_assert!(!rest.is_empty(), "nobody would get the secrets");
        let secrets = ForRun::issue(consented, self.handle, binding);
        let secrets = secrets.inspect_err(|_| say_how_to_go_on(&rest))?;
        Ok(Some(secrets.or_else_go_on(rest)))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::clap_args::{Cli, Cmd};
    use clap::Parser as _;

    fn launch(options: &str) -> LaunchArgs {
        let line = format!("kleya launch --preset npm --preset docs=DOCS_KEY {options}");
        match Cli::try_parse_from(line.split(' ')).unwrap().command {
            Cmd::Launch(args) => args,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_question_names_the_programs_that_get_the_secrets() {
        let both = launch("--connect --remote-job job.json");
        assert_eq!(programs_of_launch(&both), "its job and its shell");
        assert_eq!(
            programs_of_launch(&launch("--remote-job job.json")),
            "its job"
        );
        assert_eq!(programs_of_launch(&launch("--connect")), "its shell");
    }
}
