//! `kleya task log`.

use super::{answer, invalid, open, unexpected};
use crate::{
    memory::exhausted,
    node_control::{of_file, Control},
    output,
};
use kleya_core::{limits::TASK_LOG_BYTES_MAX, Error, ParsedConfig, Result};
use kleya_ipc::HostBinding;
use node_core::{
    NodeFrame, NodeRequest, StreamRole, TaskId, TaskOutput, TaskState, TaskStatus, TaskUntil,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    net::UnixStream,
};

const CHUNK_BYTES: usize = 64 * 1024;

/// What was passed on of one stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Passed {
    bytes: u64,
    /// Whether it ended within a line.
    within_line: bool,
}

/// Write what the Node keeps of the output of a task to the same streams of `kleya`.
pub(super) async fn run(
    cfg: &ParsedConfig,
    binding: &HostBinding,
    id: &TaskId,
    follow: bool,
) -> Result<i32> {
    let until = if follow {
        TaskUntil::Follow
    } else {
        TaskUntil::Now
    };
    let task = id.clone();
    let request = NodeRequest::TaskLog { task, until };
    let (mut bus, session_id, mut ctrl) = open(cfg, binding, request).await?;
    task_of(answer(ctrl.receive()).await?, id)?;
    let opening = async {
        let stdout = bus.accept_uni_stream(&session_id, StreamRole::Output.as_u8());
        let stdout = stdout.await?;
        let stderr = bus.accept_uni_stream(&session_id, StreamRole::Stderr.as_u8());
        Ok((stdout, stderr.await?))
    };
    let (stdout, stderr) = ctrl.beside(opening).await?;
    let (stdout, stderr) = pass_both(&mut ctrl, (stdout, stderr), follow).await?;
    let last = task_of(answer(ctrl.receive()).await?, id)?;
    match answer(ctrl.receive()).await? {
        NodeFrame::Finished { .. } => {}
        other => return Err(unexpected(&other)),
    }
    let on_one_terminal = output::stdout_is_terminal() && output::stderr_is_terminal();
    let mut notes = missing(&last, stdout.bytes, stderr.bytes);
    if follow {
        notes.push(end_of(&last));
    }
    if !notes.is_empty() && ((stdout.within_line && on_one_terminal) || stderr.within_line) {
        output::hint("");
    }
    for note in notes {
        output::hint(note);
    }
    let _ = bus.close_session(&session_id).await;
    Ok(0)
}

async fn pass_both(
    ctrl: &mut Control,
    (stdout, stderr): (UnixStream, UnixStream),
    follow: bool,
) -> Result<(Passed, Passed)> {
    let passing = async {
        tokio::try_join!(
            pass(stdout, output::process_stdout(), follow),
            pass(stderr, output::process_stderr(), follow),
        )
    };
    ctrl.beside(passing).await
}

/// Pass a stream on, unchanged, until it ends. Unless the user follows the program, the Node has
/// everything already, so that it may neither pause for long nor send more than it keeps.
async fn pass(
    mut stream: UnixStream,
    mut sink: impl AsyncWrite + Unpin,
    follow: bool,
) -> Result<Passed> {
    let mut passed = Passed::default();
    let mut buffer = vec![0; CHUNK_BYTES];
    loop {
        let reading = async { Ok(stream.read(&mut buffer).await?) };
        let read = if follow {
            reading.await?
        } else {
            answer(reading).await?
        };
        if read == 0 {
            return Ok(passed);
        }
        passed.bytes += read as u64;
        passed.within_line = buffer[read - 1] != b'\n';
        if !follow && passed.bytes > TASK_LOG_BYTES_MAX {
            return Err(invalid("more output than a Node keeps"));
        }
        let written = async {
            sink.write_all(&buffer[..read]).await?;
            sink.flush().await
        };
        // About this host, so that nobody asks the Node for the reason.
        written
            .await
            .map_err(|error| match output::unwritable(&error) {
                Error::Io(error) => of_file(error),
                other => other,
            })?;
    }
}

/// The task in a frame, which has to be the one that was asked for.
fn task_of(frame: NodeFrame, id: &TaskId) -> Result<TaskStatus> {
    match frame {
        NodeFrame::Task { task } if task.id == *id => Ok(task),
        NodeFrame::Task { .. } => Err(invalid("it is about another task")),
        other => Err(unexpected(&other)),
    }
}

/// What the program has written until `last` and the Node did not send.
fn missing(last: &TaskStatus, stdout: u64, stderr: u64) -> Vec<String> {
    let streams = [
        ("stdout", last.stdout, stdout),
        ("stderr", last.stderr, stderr),
    ];
    let notes = streams.into_iter().filter_map(|(name, output, passed)| {
        let written = output.unwrap_or(TaskOutput::default()).bytes;
        let missing = written.saturating_sub(passed);
        (missing > 0).then(|| {
            format!("{name}: {missing} of {written} bytes are missing, which the Node did not keep")
        })
    });
    notes.collect()
}

/// What became of a task that was followed.
fn end_of(task: &TaskStatus) -> String {
    let id = &task.id;
    match (task.state, task.status) {
        (TaskState::Ended, Some(status)) => match &task.memory {
            Some(memory) => format!("task {id}: {}", exhausted(memory, status)),
            None => format!("task {id} ended with status {status}"),
        },
        (TaskState::Lost, _) => match &task.reason {
            Some(reason) => format!("task {id} is lost: {reason}"),
            None => format!("task {id} is lost: nobody saw its program end"),
        },
        _ => format!("task {id} goes on, but the Node sends no more of it"),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::{exit_code::code_for, task::ANSWER_LIMIT};
    use node_core::{RemoteArgv, TaskNote};

    /// `bytes` on a stream that then ends.
    async fn passed(bytes: usize, follow: bool) -> Result<(Passed, Vec<u8>)> {
        let (stream, mut node) = UnixStream::pair().unwrap();
        let sending = async move {
            let _ = node.write_all(&vec![b'x'; bytes]).await;
        };
        let mut sink = Vec::new();
        let (passed, ()) = tokio::join!(
            async {
                let passed = pass(stream, &mut sink, follow).await;
                passed
            },
            sending
        );
        passed.map(|passed| (passed, sink))
    }

    #[tokio::test]
    async fn no_more_is_read_than_a_node_keeps_unless_it_is_followed() {
        let most = usize::try_from(TASK_LOG_BYTES_MAX).unwrap();
        for (bytes, follow, fits) in [
            (0, false, true),
            (most - 1, false, true),
            (most, false, true),
            (most + 1, false, false),
            (most + 1, true, true),
        ] {
            let done = passed(bytes, follow).await;
            assert_eq!(done.is_ok(), fits, "{bytes}");
            match done {
                Ok((passed, written)) => {
                    assert_eq!((passed.bytes, written.len()), (bytes as u64, bytes));
                    assert_eq!(passed.within_line, bytes > 0);
                }
                Err(error) => assert_eq!(code_for(&error), 74),
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stream_without_an_end_is_awaited_only_by_who_follows() {
        for (follow, code) in [(false, Some(74)), (true, None)] {
            let (stream, _node) = UnixStream::pair().unwrap();
            let passing = pass(stream, Vec::new(), follow);
            let done = tokio::time::timeout(ANSWER_LIMIT * 10, passing).await;
            let done = done.ok().map(|done| code_for(&done.unwrap_err()));
            assert_eq!(done, code);
        }
    }

    fn task(state: TaskState, status: Option<i32>, reason: Option<&str>) -> TaskStatus {
        let output = |bytes, dropped| Some(TaskOutput { bytes, dropped });
        TaskStatus {
            state,
            status,
            reason: reason.map(str::to_owned),
            started_seconds_ago: Some(1),
            stdout: output(100, 40),
            stderr: output(7, 0),
            note: Some(TaskNote {
                argv: RemoteArgv::new(vec!["true".into()]).unwrap(),
                space: None,
                ws: None,
                memory: None,
                input: false,
                harness: false,
            }),
            ..TaskStatus::unknown(TaskId::new("3fa91c02").unwrap())
        }
    }

    #[test]
    fn what_was_not_sent_is_counted_for_each_stream() {
        let last = task(TaskState::Running, None, None);
        assert_eq!(missing(&last, 100, 7), Vec::<String>::new());
        let notes = missing(&last, 60, 0);
        assert!(notes[0].starts_with("stdout: 40 of 100 bytes are missing"));
        assert!(notes[1].starts_with("stderr: 7 of 7 bytes are missing"));
        assert_eq!(missing(&last, 101, 6).len(), 1);
    }

    #[test]
    fn the_end_of_a_followed_task_is_named() {
        for (task, end) in [
            (task(TaskState::Ended, Some(3), None), "ended with status 3"),
            (
                task(TaskState::Lost, None, Some("reboot")),
                "is lost: reboot",
            ),
            (task(TaskState::Lost, None, None), "is lost: nobody"),
            (task(TaskState::Running, None, None), "goes on"),
        ] {
            assert!(end_of(&task).contains(end), "{}", end_of(&task));
        }
    }

    #[test]
    fn another_task_is_no_answer() {
        let task = task(TaskState::Running, None, None);
        let id = |id| TaskId::new(id).unwrap();
        let frame = || NodeFrame::Task { task: task.clone() };
        assert_eq!(task_of(frame(), &id("3fa91c02")).unwrap(), task);
        for refused in [
            task_of(frame(), &id("3fa91c03")),
            task_of(NodeFrame::finished(0), &id("3fa91c02")),
        ] {
            assert_eq!(code_for(&refused.unwrap_err()), 74);
        }
    }
}
