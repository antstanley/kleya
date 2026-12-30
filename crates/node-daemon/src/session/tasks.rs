//! The requests of a session that are about tasks.

use super::{library, machine_settings, ControlChannel, SessionContext, SessionStreams};
use crate::{
    channel_error, failure, protocol,
    tasks::{output::Reader, NewTask, Pairing},
};
use kleya_core::{limits::TASK_LOG_BYTES_MAX, remote::MemorySize, Result};
use node_core::{
    NodeFrame, NodeRequest, Payload, RemoteArgv, StreamRole, TaskId, TaskNote, TaskOutput,
    TaskUntil,
};
use std::time::Duration;
use tokio::{io::AsyncWriteExt as _, net::UnixStream};

const READ_BYTES: usize = 256 * 1024;
/// Time between two looks for new output of a task that runs.
const FOLLOW_POLL: Duration = Duration::from_millis(200);

/// Carry out a request about tasks.
pub(super) async fn execute(
    ctx: &SessionContext,
    control: &mut ControlChannel,
    streams: &mut SessionStreams,
    request: NodeRequest,
    op_id: &str,
) -> Result<NodeFrame> {
    match request {
        NodeRequest::TaskStart {
            argv,
            input,
            memory,
            library_env,
            note,
        } => {
            let start = Start {
                argv,
                memory,
                library_env,
                note,
            };
            execute_start(ctx, streams, start, &input, op_id).await?;
        }
        NodeRequest::TaskList {} => {
            for task in ctx.tasks.list().await? {
                control.send(&NodeFrame::Task { task }).await?;
            }
        }
        NodeRequest::TaskLog { task, until } => {
            execute_log(ctx, control, streams, &task, until).await?;
        }
        NodeRequest::TaskStop { task } => ctx.tasks.stop(&task).await?,
        NodeRequest::TaskRemove { task } => ctx.tasks.remove(&task).await?,
        _ => return Err(protocol()),
    }
    Ok(NodeFrame::finished(0))
}

struct Start {
    argv: RemoteArgv,
    memory: Option<MemorySize>,
    library_env: bool,
    note: TaskNote,
}

async fn execute_start(
    ctx: &SessionContext,
    streams: &mut SessionStreams,
    start: Start,
    input: &Payload,
    op_id: &str,
) -> Result<()> {
    let pairing: Pairing = streams.pairing;
    let input = streams.receive_payload(StreamRole::Input, input).await?;
    ctx.mark_begun(op_id)?;
    let mut settings = machine_settings(ctx).await?;
    settings.memory = start.memory.or(settings.memory);
    let library = if start.library_env {
        library::secrets(ctx).await
    } else {
        None
    };
    let new = NewTask {
        op_id: op_id.to_owned(),
        argv: start.argv,
        settings,
        library,
        input,
        note: start.note,
    };
    ctx.tasks.start(new, pairing).await
}

/// Send the output of a task between two frames that say how it is. The bytes in the second one
/// are those up to which the streams go, so that the controller knows how many it did not get.
async fn execute_log(
    ctx: &SessionContext,
    control: &mut ControlChannel,
    streams: &mut SessionStreams,
    id: &TaskId,
    until: TaskUntil,
) -> Result<()> {
    let log = ctx.tasks.log(id).await?;
    let first = log.task;
    let task = first.clone();
    control.send(&NodeFrame::Task { task }).await?;
    let out = streams.open_uni(StreamRole::Output).await?;
    let err = streams.open_uni(StreamRole::Stderr).await?;
    let follow = matches!(until, TaskUntil::Follow);
    let sent = async {
        tokio::try_join!(
            copy(ctx, id, log.stdout, out, kept(first.stdout, follow)),
            copy(ctx, id, log.stderr, err, kept(first.stderr, follow)),
        )
    };
    tokio::select! {
        sent = sent => drop(sent?),
        _ = control.receive() => return Err(failure("the controller has left the log")),
    }
    // It can have been removed since.
    let last = match until {
        TaskUntil::Now => first,
        TaskUntil::Follow => ctx.tasks.status(id).await?,
    };
    control.send(&NodeFrame::Task { task: last }).await
}

/// How many bytes to send of a stream, or none to go on until the task is over.
fn kept(output: Option<TaskOutput>, follow: bool) -> Option<u64> {
    let output = output.unwrap_or_default();
    let kept = output.bytes.saturating_sub(output.dropped);
    (!follow).then(|| kept.min(TASK_LOG_BYTES_MAX))
}

async fn copy(
    ctx: &SessionContext,
    id: &TaskId,
    mut reader: Reader,
    mut stream: UnixStream,
    mut left: Option<u64>,
) -> Result<()> {
    let mut buffer = vec![0; READ_BYTES];
    loop {
        // Before the look at the files, so that nothing is written after the last one.
        let is_last = left.is_some() || ctx.tasks.is_over(id).await?;
        let wanted = left.map_or(READ_BYTES, |left| {
            usize::try_from(left).unwrap_or(READ_BYTES).min(READ_BYTES)
        });
        if wanted == 0 {
            break;
        }
        let read;
        (reader, buffer, read) = tokio::task::spawn_blocking(move || {
            let read = reader.read(&mut buffer[..wanted]);
            (reader, buffer, read)
        })
        .await
        .map_err(channel_error)?;
        let read = read?;
        stream
            .write_all(&buffer[..read])
            .await
            .map_err(channel_error)?;
        left = left.map(|left| left.saturating_sub(read as u64));
        if read == 0 {
            if is_last {
                break;
            }
            tokio::time::sleep(FOLLOW_POLL).await;
        }
    }
    stream.shutdown().await.map_err(channel_error)
}
