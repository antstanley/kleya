//! The start of a program with `--detach`.

use super::{answer, command_to_follow, unexpected};
use crate::{
    caller::Kleya, interrupt::wait_or_cancel, node::random_digest, node_control::Control,
    node_session::open_verified_node_session, output,
};
use kleya_core::{
    limits::TASK_INPUT_BYTES_MAX, remote::MemorySize, util::shell_word, Error, ParsedConfig, Result,
};
use kleya_ipc::{HostBinding, StreamDirection};
use node_core::{NodeFrame, NodeRequest, Payload, RemoteArgv, StreamRole, TaskId, TaskNote};
use std::{
    cell::Cell,
    io::{self, IsTerminal as _},
};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio_util::sync::CancellationToken;

/// How far the start of a task has come. It decides what to say about one that was given up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// The Node does not start the program without its input.
    NothingSent,
    /// The Node may have started it, and has not said so.
    Unknown,
    /// The Node has said what became of it.
    Answered,
}

/// What `--detach` starts, apart from its input.
#[derive(Debug)]
pub(crate) struct NewTask {
    pub argv: RemoteArgv,
    pub memory: Option<MemorySize>,
    /// Whether `kleya node harness` starts it, with the credentials of the Library.
    pub harness: bool,
}

/// A task whose command fits the record that the Node keeps.
#[derive(Debug)]
pub(crate) struct Detached {
    note: TaskNote,
}

impl NewTask {
    /// Check the command before anything is read or sent.
    pub fn check(self) -> Result<Detached> {
        let note = TaskNote {
            argv: self.argv,
            space: None,
            ws: None,
            memory: self.memory,
            // The larger of the two forms.
            input: true,
            harness: self.harness,
        };
        note.validate().map_err(|error| match error {
            Error::ConfigInvalid { reason } => Error::ConfigInvalid {
                reason: format!("{reason}. Put a long prompt on stdin"),
            },
            other => other,
        })?;
        Ok(Detached { note })
    }
}

impl Detached {
    /// Read stdin, start the program on the Node `binding`, and print the ID of the task.
    pub async fn start(
        mut self,
        cfg: &ParsedConfig,
        (handle, binding): (&str, &HostBinding),
        cancel: &CancellationToken,
    ) -> Result<i32> {
        let op_id = random_digest()?;
        let id = TaskId::of_operation(op_id.as_str())?;
        let stage = Cell::new(Stage::NothingSent);
        let work = async {
            let input = read_stdin().await?;
            self.note.input = !input.is_empty();
            let start = Start {
                op_id: op_id.as_str(),
                note: self.note,
                input,
            };
            start.send(cfg, (handle, binding), &id, &stage).await
        };
        let done = wait_or_cancel(handle, cancel, work).await;
        if done.is_err() && stage.get() == Stage::Unknown {
            let node = shell_word(handle);
            output::hint(format_args!(
                "task {id} may run on '{handle}': {Kleya} task list {node}"
            ));
        }
        done.map(|()| 0)
    }
}

struct Start<'a> {
    op_id: &'a str,
    note: TaskNote,
    input: Vec<u8>,
}

impl Start<'_> {
    async fn send(
        self,
        cfg: &ParsedConfig,
        (handle, binding): (&str, &HostBinding),
        id: &TaskId,
        stage: &Cell<Stage>,
    ) -> Result<()> {
        let (mut bus, session_id, ctrl) = open_verified_node_session(cfg, binding).await?;
        let request = NodeRequest::TaskStart {
            argv: self.note.argv.clone(),
            input: Payload::from_bytes(&self.input)?,
            memory: self.note.memory,
            library_env: self.note.harness,
            note: self.note,
        };
        let mut ctrl =
            Control::start_as(self.op_id, ctrl, &binding.host_id, request, false).await?;
        let sending = async {
            let role = Some(StreamRole::Input.as_u8());
            let opened = bus.open_and_claim_stream(&session_id, StreamDirection::Uni, role);
            let (_, _, mut stream) = opened.await?;
            stage.set(Stage::Unknown);
            stream.write_all(&self.input).await?;
            stream.shutdown().await?;
            Ok(())
        };
        let reply = async {
            ctrl.beside(sending).await?;
            answer(ctrl.receive()).await
        };
        let reply = reply.await;
        if reply.is_ok() || ctrl.was_refused() {
            stage.set(Stage::Answered);
        }
        match reply? {
            NodeFrame::Finished { status: 0, .. } => {}
            other => return Err(unexpected(&other)),
        }
        // Nothing is awaited from here on, or an interrupt could hide the ID of a task that runs.
        // `kleyad` closes the session when this connection to it ends.
        output::hint(format_args!("follow: {}", command_to_follow(handle, id)));
        output::line(id)
    }
}

/// The input of the program. A terminal gives none.
async fn read_stdin() -> Result<Vec<u8>> {
    if io::stdin().is_terminal() {
        return Ok(Vec::new());
    }
    read_input(tokio::io::stdin()).await
}

async fn read_input(source: impl AsyncRead + Unpin) -> Result<Vec<u8>> {
    let mut input = Vec::new();
    let mut source = source.take(TASK_INPUT_BYTES_MAX as u64 + 1);
    source.read_to_end(&mut input).await?;
    if input.len() > TASK_INPUT_BYTES_MAX {
        return Err(Error::ConfigInvalid {
            reason: format!("the input of a task has at most {TASK_INPUT_BYTES_MAX} bytes"),
        });
    }
    Ok(input)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use kleya_core::limits::TASK_NOTE_BYTES_MAX;

    #[tokio::test]
    async fn input_up_to_its_limit_is_read() {
        for (bytes, fits) in [
            (0, true),
            (TASK_INPUT_BYTES_MAX - 1, true),
            (TASK_INPUT_BYTES_MAX, true),
            (TASK_INPUT_BYTES_MAX + 1, false),
        ] {
            let source = vec![b'x'; bytes];
            let read = read_input(source.as_slice()).await;
            assert_eq!(read.is_ok(), fits, "{bytes}");
            assert!(read.map_or(true, |read| read.len() == bytes));
        }
    }

    #[test]
    fn a_command_that_does_not_fit_its_record_is_told_to_use_stdin() {
        let of = |last: usize| {
            let argv = RemoteArgv::new(vec!["claude".into(), "x".repeat(last)]).unwrap();
            let task = NewTask {
                argv,
                memory: None,
                harness: true,
            };
            task.check()
        };
        let rest = serde_json::to_vec(&of(0).unwrap().note).unwrap().len();
        let most = TASK_NOTE_BYTES_MAX - rest;
        assert!(of(most - 1).is_ok() && of(most).is_ok());
        let refused = of(most + 1).unwrap_err().to_string();
        assert!(refused.contains("Put a long prompt on stdin"), "{refused}");
    }
}
