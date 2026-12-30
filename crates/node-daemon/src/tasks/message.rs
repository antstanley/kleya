//! What `kleya-noded` and the supervisor of a task say to each other, over a socket that only
//! their user can open.
//!
//! The arguments, the environment, the secrets and the input of a task are in no file, argument
//! or property of a unit, but only here.

use super::record::TASK_FORMAT;
use crate::{failure, library_credentials::LibrarySecrets, process::Settings, protocol};
use kleya_core::{limits::TASK_INPUT_BYTES_MAX, remote::MemorySize, Result};
use node_core::{library::LibraryPacket, Environment, RemoteArgv, TaskId, TaskNote};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::UnixStream,
};
use zeroize::Zeroizing;

/// Directory of the sockets of all supervisors, below the runtime directory.
const SOCKETS_DIR: &str = "tasks";
const SOCKET_NAME: &str = "sock";
/// Largest message without the input. The settings of a machine have at most 1 MiB, and the
/// arguments and the secrets fit into frames of 64 KiB.
const MESSAGE_BYTES_MAX: usize = 4 << 20;

/// Directory in which the supervisor of the task `id` listens. It is there from before the start
/// of the supervisor until its end.
pub(crate) fn socket_dir(run_dir: &Path, id: &TaskId) -> PathBuf {
    run_dir.join(SOCKETS_DIR).join(id.as_str())
}

/// Socket of the supervisor of the task `id`.
pub(crate) fn socket(run_dir: &Path, id: &TaskId) -> PathBuf {
    socket_dir(run_dir, id).join(SOCKET_NAME)
}

/// Directory with the socket directories of all tasks.
pub(crate) fn sockets_dir(run_dir: &Path) -> PathBuf {
    run_dir.join(SOCKETS_DIR)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<T> {
    format: u32,
    message: T,
}

/// What `kleya-noded` asks of a supervisor.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Request {
    /// Start the program. Its input follows.
    Start(Box<StartTask>),
    /// End the program and everything that it has started.
    Stop {},
}

/// Everything that a supervisor has to know.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StartTask {
    /// Directory of the task, which exists.
    pub dir: PathBuf,
    /// ID of the start, after which the control group is named.
    pub op_id: String,
    pub argv: RemoteArgv,
    pub cwd: PathBuf,
    pub env: Environment,
    pub memory: Option<MemorySize>,
    /// Credentials for the servers of the Library.
    pub library: Option<Arc<LibraryPacket>>,
    pub input_bytes: usize,
    pub note: TaskNote,
}

impl StartTask {
    /// Divide it into what says how the program runs and its credentials.
    pub fn into_settings(self) -> (Settings, LibrarySecrets) {
        let settings = Settings {
            cwd: self.cwd,
            env: self.env,
            memory: self.memory,
        };
        (settings, self.library)
    }
}

/// What a supervisor answers.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Reply {
    /// The program runs, or has already ended.
    Started {},
    /// Nothing of the task runs any more, and its result is written.
    Stopped {},
    /// The request cannot be carried out.
    Invalid { reason: String },
    /// Nothing was started.
    Failed { reason: String },
}

/// Send one message.
pub(crate) async fn send<T: Serialize>(stream: &mut UnixStream, message: &T) -> Result<()> {
    let envelope = Envelope {
        format: TASK_FORMAT,
        message,
    };
    let json = serde_json::to_vec(&envelope).map_err(|_| failure("invalid task message"))?;
    let json = Zeroizing::new(json);
    if json.len() > MESSAGE_BYTES_MAX {
        return Err(crate::invalid("the settings of the task are too large"));
    }
    let length = u32::try_from(json.len()).map_err(|_| protocol())?;
    stream.write_all(&length.to_be_bytes()).await?;
    stream.write_all(&json).await?;
    Ok(stream.flush().await?)
}

/// Receive one message.
pub(crate) async fn receive<T: DeserializeOwned>(stream: &mut UnixStream) -> Result<T> {
    let length = stream.read_u32().await? as usize;
    if length == 0 || length > MESSAGE_BYTES_MAX {
        return Err(protocol());
    }
    let mut json = Zeroizing::new(vec![0; length]);
    stream.read_exact(&mut json).await?;
    // The error of the parser could quote a secret.
    let read: Option<Envelope<T>> = serde_json::from_slice(&json).ok();
    let envelope = read.filter(|envelope| envelope.format == TASK_FORMAT);
    let envelope = envelope.ok_or_else(|| failure("a task message of another revision"))?;
    Ok(envelope.message)
}

/// Receive the input that follows a start.
pub(crate) async fn receive_input(stream: &mut UnixStream, bytes: usize) -> Result<Vec<u8>> {
    if bytes > TASK_INPUT_BYTES_MAX {
        return Err(protocol());
    }
    let mut input = vec![0; bytes];
    stream.read_exact(&mut input).await?;
    Ok(input)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_message_of_another_form_is_refused() {
        let (mut one, mut other) = UnixStream::pair().unwrap();
        send(&mut one, &Request::Stop {}).await.unwrap();
        assert!(matches!(receive(&mut other).await, Ok(Request::Stop {})));
        for json in [
            r#"{"format":2,"message":{"kind":"stop"}}"#,
            r#"{"format":1,"message":{"kind":"pause"}}"#,
            r#"{"message":{"kind":"stop"}}"#,
        ] {
            let length = u32::try_from(json.len()).unwrap();
            one.write_all(&length.to_be_bytes()).await.unwrap();
            one.write_all(json.as_bytes()).await.unwrap();
            assert!(receive::<Request>(&mut other).await.is_err(), "{json}");
        }
        for length in [0, 4 << 20 | 1] {
            one.write_all(&u32::to_be_bytes(length)).await.unwrap();
            assert!(receive::<Request>(&mut other).await.is_err());
        }
    }

    #[tokio::test]
    async fn the_input_has_a_limit() {
        let (mut one, mut other) = UnixStream::pair().unwrap();
        let sent = vec![7; TASK_INPUT_BYTES_MAX];
        let copy = sent.clone();
        let sender = tokio::spawn(async move { one.write_all(&copy).await });
        let too_long = receive_input(&mut other, TASK_INPUT_BYTES_MAX + 1).await;
        assert!(too_long.is_err());
        let read = receive_input(&mut other, TASK_INPUT_BYTES_MAX).await;
        assert!(read.unwrap() == sent);
        sender.await.unwrap().unwrap();
    }
}
