//! `kleya task`, and the start of a task with `--detach`: programs on Nodes that go on without
//! `kleya`.
//!
//! Everything that a Node says about its tasks is a claim. `kleya` reads a limited part of it, and
//! waits without a limit only where the user asked to follow a program.

mod list;
mod log;
mod start;

use crate::{
    caller::Kleya,
    clap_args::{Cli, TaskCommand},
    interrupt::wait_or_cancel,
    node::resolve_for_session,
    node_control::Control,
    node_session::{open_session_for_tasks, NodeSession},
    output,
};
use kleya_core::{limits::TASK_ANSWER_SECONDS, util::shell_word, Error, ParsedConfig, Result};
use kleya_ipc::HostBinding;
use node_core::{NodeFrame, NodeRequest, TaskId, NO_SUCH_TASK};
pub(crate) use start::NewTask;
use std::{future::Future, io, time::Duration};
use tokio_util::sync::CancellationToken;

/// Time that a Node has for each answer about a task.
const ANSWER_LIMIT: Duration = Duration::from_secs(TASK_ANSWER_SECONDS);

/// Dispatch `kleya task <subcommand>`.
pub(crate) async fn run(
    action: &TaskCommand,
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
) -> Result<i32> {
    match action {
        TaskCommand::List { handles, json } => list::run(handles, *json, cli, cfg, cancel).await,
        TaskCommand::Log { node, follow } => {
            let binding = resolve_for_session(&node.handle, cli, cfg, cancel).await?;
            let work = log::run(cfg, &binding, &node.id, *follow);
            let done = wait_or_cancel(&node.handle, cancel, work).await;
            done.map_err(|error| named(error, &node.handle, &node.id))
        }
        TaskCommand::Stop { node } => {
            let task = node.id.clone();
            let request = NodeRequest::TaskStop { task };
            change(cli, cfg, cancel, (&node.handle, &node.id), request).await?;
            output::line(format_args!("task {} has ended", node.id))?;
            Ok(0)
        }
        TaskCommand::Remove { node } => {
            let task = node.id.clone();
            let request = NodeRequest::TaskRemove { task };
            change(cli, cfg, cancel, (&node.handle, &node.id), request).await?;
            output::line(format_args!("removed task {}", node.id))?;
            Ok(0)
        }
    }
}

/// Send a `request` that only ends well or not. The Node completes it also without `kleya`.
async fn change(
    cli: &Cli,
    cfg: &ParsedConfig,
    cancel: &CancellationToken,
    (handle, id): (&str, &TaskId),
    request: NodeRequest,
) -> Result<()> {
    let binding = resolve_for_session(handle, cli, cfg, cancel).await?;
    let work = async {
        let (mut bus, session_id, mut ctrl) = open(cfg, &binding, request).await?;
        match answer(ctrl.receive()).await? {
            NodeFrame::Finished { status: 0, .. } => {}
            other => return Err(unexpected(&other)),
        }
        let _ = bus.close_session(&session_id).await;
        Ok(())
    };
    let done = wait_or_cancel(handle, cancel, work).await;
    done.map_err(|error| named(error, handle, id))
}

/// Open a session with a Node, which need not be ready, for a `request` that starts nothing.
async fn open(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    request: NodeRequest,
) -> Result<(crate::bus::KleyadBus, String, Control)> {
    assert!(request.can_ignore_readiness());
    let (bus, session_id, ctrl): NodeSession = open_session_for_tasks(cfg, binding).await?;
    let ctrl = Control::start(ctrl, &binding.host_id, request, true).await?;
    Ok((bus, session_id, ctrl))
}

/// Wait for something that a Node has to send at once.
async fn answer<T>(waiting: impl Future<Output = Result<T>>) -> Result<T> {
    let late = |_| {
        let reason = format!("the Node did not answer within {TASK_ANSWER_SECONDS} s");
        Error::Io(io::Error::new(io::ErrorKind::TimedOut, reason))
    };
    tokio::time::timeout(ANSWER_LIMIT, waiting)
        .await
        .map_err(late)?
}

/// The error of a request about the task `id`, which says so if the Node does not have it.
fn named(error: Error, handle: &str, id: &TaskId) -> Error {
    match error {
        Error::ConfigInvalid { reason } if reason == NO_SUCH_TASK => Error::InstanceNotFound {
            name: format!("task {id}"),
            region: handle.to_owned(),
        },
        other => other,
    }
}

fn unexpected(frame: &NodeFrame) -> Error {
    invalid(&format!("unexpected answer '{}'", frame.kind()))
}

/// An answer that a Node of this revision does not give.
fn invalid(what: &str) -> Error {
    Error::Io(io::Error::other(format!("invalid answer: {what}")))
}

/// The command that shows the output of a task until it ends.
fn command_to_follow(handle: &str, id: &TaskId) -> String {
    format!("{Kleya} task log {} {id} --follow", shell_word(handle))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::exit_code::code_for;

    #[tokio::test(start_paused = true)]
    async fn an_answer_has_a_limited_time() {
        for (after, code) in [
            (ANSWER_LIMIT.checked_sub(Duration::from_millis(1)), None),
            (ANSWER_LIMIT.checked_add(Duration::from_millis(1)), Some(74)),
        ] {
            let late = async {
                tokio::time::sleep(after.unwrap()).await;
                Ok(())
            };
            assert_eq!(answer(late).await.err().map(|e| code_for(&e)), code);
        }
    }

    #[test]
    fn only_a_missing_task_is_not_found() {
        let id = TaskId::new("3fa91c02").unwrap();
        for (reason, code) in [(NO_SUCH_TASK, 3), ("no such tasks", 2), ("", 2)] {
            let reason = reason.to_owned();
            let error = named(Error::ConfigInvalid { reason }, "dev", &id);
            assert_eq!(code_for(&error), code, "{error}");
        }
        assert_eq!(
            command_to_follow("dev", &id),
            "kleya task log dev 3fa91c02 --follow"
        );
    }
}
