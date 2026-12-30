//! The supervisor of one task: `kleya-noded task <ID>`.
//!
//! It starts the program, keeps its output, waits for its end and writes down the result. It
//! needs neither `kleyad` nor `kleya-noded` for that, so both can restart.

use crate::{
    failure,
    groups::SESSION_END_LIMIT,
    now_unix,
    process::Settings,
    programs::{Program, Programs, Session},
    session::sanitize_reason,
    tasks::{
        message::{self, receive, receive_input, send, Reply, Request, StartTask},
        output::{Keeper, STDERR, STDOUT},
        record::{Outcome, Progress, Record, TaskFiles, TASK_FORMAT},
    },
};
use kleya_core::{
    limits::{TASK_START_SECONDS, TASK_STOP_GRACE_SECONDS},
    Error, Result,
};
use kleya_ipc::PrivateUnixListener;
use nix::{
    sys::signal::{killpg, Signal},
    unistd::Pid,
};
use node_core::{NodeFrame, TaskId, TaskOutput};
use std::{
    io::{Seek as _, Write as _},
    os::unix::process::ExitStatusExt as _,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Mutex, PoisonError},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _},
    net::UnixStream,
    process::Child,
    sync::mpsc,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const START_LIMIT: Duration = Duration::from_secs(TASK_START_SECONDS);
const STOP_GRACE: Duration = Duration::from_secs(TASK_STOP_GRACE_SECONDS);
/// Time between two looks whether the program has begun.
const BEGIN_POLL: Duration = Duration::from_millis(5);
/// Time for the rest of the output after the program has ended. Without control groups, a process
/// that has left the group of the program can keep it open.
const DRAIN_LIMIT: Duration = Duration::from_secs(2);
/// Time for one message of `kleya-noded`, which is on the same host.
const MESSAGE_LIMIT: Duration = Duration::from_secs(5);
const READ_BYTES: usize = 64 * 1024;
/// Requests to stop that wait at the same time.
const STOPS_MAX: usize = 16;

const TOLD_TO_END: &str =
    "its supervisor was told to end before the program did, as when the Node shuts down";

// systemd kills what is left after its limit, and the result has to be written by then.
const _: () = assert!(
    STOP_GRACE.as_secs() + DRAIN_LIMIT.as_secs() < kleya_core::limits::TASK_UNIT_STOP_SECONDS
);

/// What [`supervise`] needs.
#[derive(Debug, Clone)]
pub struct SupervisorOptions {
    /// The task, for which `kleya-noded` has a start.
    pub id: TaskId,
    /// Runtime directory of `kleya-noded`.
    pub run_dir: PathBuf,
    /// Executable through which programs are started, as for `kleya-noded`.
    pub helper: Option<PathBuf>,
}

/// Removes the directory of the socket at the end of the supervisor.
struct SocketDir(PathBuf);

impl Drop for SocketDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run one task to its end. `told_to_end` says that this process has to end before that.
///
/// # Errors
///
/// Returns why no program was started. Nothing is left of the task then.
pub async fn supervise(options: SupervisorOptions, told_to_end: CancellationToken) -> Result<()> {
    // It leaves the session of `kleya-noded`, unless it leads one already.
    if let Err(error) = rustix::process::setsid() {
        tracing::debug!(%error, "the supervisor stays in its session");
    }
    let dir = message::socket_dir(&options.run_dir, &options.id);
    if !dir.is_dir() {
        return Err(failure("no start waits for this task"));
    }
    let _dir = SocketDir(dir);
    let listener = PrivateUnixListener::bind(message::socket(&options.run_dir, &options.id))?;
    let task = tokio::select! {
        () = told_to_end.cancelled() => return Err(failure(TOLD_TO_END)),
        begun = begin(&listener, options.helper) => begun?,
    };
    tracing::info!(task = %options.id, "the program runs");
    attend(task, listener, told_to_end).await
}

/// Wait for the start, and return the task once its program runs and `kleya-noded` knows it.
async fn begin(listener: &PrivateUnixListener, helper: Option<PathBuf>) -> Result<Task> {
    let deadline = Instant::now() + START_LIMIT;
    let late = |_| failure("no start came in time");
    let request = async {
        let mut stream = listener.accept().await;
        match receive(&mut stream).await? {
            Request::Start(start) => {
                let input = receive_input(&mut stream, start.input_bytes).await?;
                Ok((stream, start, input))
            }
            Request::Stop {} => Err(failure("the task was stopped before its start")),
        }
    };
    let received = tokio::time::timeout_at(deadline, request).await;
    let (mut stream, start, input) = received.map_err(late)??;
    let dir = start.dir.clone();
    // Dropping a task that is not known yet ends its program and deletes its files.
    let started = async {
        let mut task = Undo(Some(Task::start(*start, &input, helper)?));
        drop(input);
        task.begun().await?;
        Ok(task)
    };
    let mut nothing = [0];
    let started = tokio::select! {
        started = tokio::time::timeout_at(deadline, started) => {
            started.unwrap_or_else(|_| Err(failure("the program took too long to start")))
        }
        _ = stream.read(&mut nothing) => Err(failure("kleya-noded gave the start up")),
    };
    let reply = match &started {
        Ok(_) => Reply::Started {},
        Err(error) => {
            // Before the answer, after which the same ID may come again.
            let _ = std::fs::remove_dir_all(&dir);
            let reason = sanitize_reason(error);
            if matches!(error, Error::ConfigInvalid { .. }) {
                Reply::Invalid { reason }
            } else {
                Reply::Failed { reason }
            }
        }
    };
    let told = tokio::time::timeout(MESSAGE_LIMIT, send(&mut stream, &reply)).await;
    let mut task = started?;
    // Without the answer, nobody knows that the task runs.
    told.map_err(|_| failure("kleya-noded does not listen"))??;
    task.0.take().ok_or_else(crate::protocol)
}

/// A program that runs, and everything that its end needs.
struct Task {
    dir: PathBuf,
    files: TaskFiles,
    session: Session,
    program: Program,
    settings: Settings,
    child: Child,
    group: Pid,
}

/// A task that is ended and deleted unless it is taken out.
struct Undo(Option<Task>);

impl Undo {
    async fn begun(&mut self) -> Result<()> {
        match &mut self.0 {
            Some(task) => task.begun().await,
            None => Err(crate::protocol()),
        }
    }
}

impl Drop for Undo {
    fn drop(&mut self) {
        if let Some(task) = &self.0 {
            task.kill();
            let _ = std::fs::remove_dir_all(&task.dir);
        }
    }
}

/// A file without a name that has the input, at its beginning.
fn input_file(dir: &Path, input: &[u8]) -> Result<std::fs::File> {
    let mut file = tempfile::tempfile_in(dir)?;
    file.write_all(input)?;
    file.rewind()?;
    Ok(file)
}

impl Task {
    /// Start the program. It may still turn out that this failed.
    fn start(start: StartTask, input: &[u8], helper: Option<PathBuf>) -> Result<Self> {
        let (dir, op_id, argv) = (start.dir.clone(), start.op_id.clone(), start.argv.clone());
        let note = start.note.clone();
        let (settings, library) = start.into_settings();
        let programs = Programs::prepare(helper, &dir);
        let session = programs.begin(&op_id, settings.memory)?;
        let program = session.program(argv.as_slice(), None)?;
        let mut program = program.with_library(library);
        let input = input_file(&dir, input)?;
        let record = Record {
            format: TASK_FORMAT,
            supervisor: std::process::id(),
            started: now_unix()?,
            note,
        };
        let files = TaskFiles::create(&dir, &record)?;
        let spawned = settings
            .command(&program)
            .process_group(0)
            .stdin(Stdio::from(input))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        program.forget_secrets();
        let child = spawned.map_err(|error| program.start_error(error, &settings))?;
        let id = child.id().and_then(|id| i32::try_from(id).ok());
        let group = id.filter(|id| *id > 1).ok_or_else(crate::protocol)?;
        Ok(Self {
            dir,
            files,
            session,
            program,
            settings,
            child,
            group: Pid::from_raw(group),
        })
    }

    /// Wait until the program itself runs, and not only the helper that starts it.
    async fn begun(&mut self) -> Result<()> {
        loop {
            if self.program.has_begun()? {
                return Ok(());
            }
            if let Some(status) = self.child.try_wait()? {
                let outcome = self.program.outcome(status_of(status), &self.settings);
                return outcome.map(drop).map_err(|e| self.session.failed(e));
            }
            tokio::time::sleep(BEGIN_POLL).await;
        }
    }

    /// End everything of the task at once.
    fn kill(&self) {
        let _ = killpg(self.group, Signal::SIGKILL);
        self.session.kill();
    }

    /// Wait for the end of the program, and end it if somebody asks for that. Returns its status,
    /// and whether this process had to end first.
    async fn ended(
        &mut self,
        stops: &mut mpsc::Receiver<UnixStream>,
        waiting: &mut Vec<UnixStream>,
        told_to_end: &CancellationToken,
    ) -> Result<(i32, bool)> {
        let mut kill_at: Option<Instant> = None;
        let mut is_cut_off = false;
        let mut is_killed = false;
        loop {
            let begin_end = kill_at.is_none();
            tokio::select! {
                status = self.child.wait() => return Ok((status_of(status?), is_cut_off)),
                Some(stream) = stops.recv() => waiting.push(stream),
                () = told_to_end.cancelled(), if begin_end => is_cut_off = true,
                () = until(kill_at), if !is_killed => {
                    is_killed = true;
                    self.kill();
                }
            }
            if begin_end {
                let _ = killpg(self.group, Signal::SIGTERM);
                kill_at = Some(Instant::now() + STOP_GRACE);
            }
        }
    }

    /// Write down how the program ended.
    fn finish(&self, status: i32, is_cut_off: bool) -> Result<()> {
        let outcome = if is_cut_off {
            Outcome::Lost {
                reason: TOLD_TO_END.into(),
            }
        } else {
            let memory = match self.session.end(Ok(status))? {
                NodeFrame::Finished { memory, .. } => memory,
                _ => None,
            };
            Outcome::Ended { status, memory }
        };
        self.files.finish(outcome, now_unix()?)
    }
}

/// The status of a program as a shell gives it.
fn status_of(status: std::process::ExitStatus) -> i32 {
    let by_signal = || 128 + status.signal().unwrap_or(0);
    status.code().unwrap_or_else(by_signal)
}

async fn until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Keep the output of a program that runs until it has ended, and then end what it has left.
async fn attend(
    mut task: Task,
    listener: PrivateUnixListener,
    told_to_end: CancellationToken,
) -> Result<()> {
    let (stops_tx, mut stops) = mpsc::channel(STOPS_MAX);
    let server = tokio::spawn(take_stops(listener, stops_tx));
    let mut waiting = Vec::new();
    let stdout = task.child.stdout.take().ok_or_else(crate::protocol)?;
    let stderr = task.child.stderr.take().ok_or_else(crate::protocol)?;
    let kept = [STDOUT, STDERR].map(|stream| Keeper::new(&task.dir, stream));
    let progress = Mutex::new(Progress::default());
    let board = task.files.progress_board()?;
    let show = |change: &dyn Fn(&mut Progress)| {
        let mut progress = progress.lock().unwrap_or_else(PoisonError::into_inner);
        change(&mut progress);
        progress.last_output = now_unix().unwrap_or(progress.last_output);
        board.show(&progress);
    };
    let [out, err] = kept;
    let output = async {
        tokio::join!(
            keep(stdout, out, |now| show(&|p| p.stdout = now)),
            keep(stderr, err, |now| show(&|p| p.stderr = now)),
        )
    };
    tokio::pin!(output);
    let mut is_drained = false;
    let ended = {
        let ended = task.ended(&mut stops, &mut waiting, &told_to_end);
        tokio::pin!(ended);
        loop {
            tokio::select! {
                ended = &mut ended => break ended?,
                _ = &mut output, if !is_drained => is_drained = true,
            }
        }
    };
    task.kill();
    if !is_drained {
        let _ = tokio::time::timeout(DRAIN_LIMIT, &mut output).await;
    }
    let (status, is_cut_off) = ended;
    task.finish(status, is_cut_off)?;
    task.session.settle(SESSION_END_LIMIT).await;
    tracing::info!(status, is_cut_off, "the task is over");
    server.abort();
    // Those that came too late to be heard are answered too.
    while let Ok(stream) = stops.try_recv() {
        waiting.push(stream);
    }
    for mut stream in waiting {
        let answer = send(&mut stream, &Reply::Stopped {});
        let _ = tokio::time::timeout(MESSAGE_LIMIT, answer).await;
    }
    Ok(())
}

/// Copy one stream of the program into its files until it is closed.
async fn keep(mut stream: impl AsyncRead + Unpin, mut keeper: Keeper, show: impl Fn(TaskOutput)) {
    let mut buffer = vec![0; READ_BYTES];
    while let Ok(read @ 1..) = stream.read(&mut buffer).await {
        show(keeper.keep(&buffer[..read]));
    }
}

/// Take requests to stop, and pass on the connections that wait for the end.
async fn take_stops(listener: PrivateUnixListener, stops: mpsc::Sender<UnixStream>) {
    loop {
        let mut stream = listener.accept().await;
        let stops = stops.clone();
        tokio::spawn(async move {
            let request = tokio::time::timeout(MESSAGE_LIMIT, receive(&mut stream)).await;
            if matches!(request, Ok(Ok(Request::Stop {}))) {
                let _ = stops.send(stream).await;
            }
        });
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use node_core::{RemoteArgv, TaskNote};

    /// `kleya-noded` can be gone before it knows that the program runs. Then nobody knows the task.
    #[tokio::test]
    async fn a_start_that_is_given_up_leaves_no_program_and_no_files() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("3fa91c02");
        std::fs::create_dir(&dir).unwrap();
        let argv = RemoteArgv::new(vec!["sleep".into(), "300".into()]).unwrap();
        let note = serde_json::json!({ "argv": ["sleep", "300"] });
        let note: TaskNote = serde_json::from_value(note).unwrap();
        let start = StartTask {
            dir: dir.clone(),
            op_id: "3fa91c02".repeat(8),
            argv,
            cwd: root.path().into(),
            env: [("PATH".into(), "/usr/bin:/bin".into())].into(),
            memory: None,
            library: None,
            input_bytes: 0,
            note,
        };
        let mut task = Undo(Some(Task::start(start, b"", None).unwrap()));
        task.begun().await.unwrap();
        let group = task.0.as_ref().unwrap().group;
        assert!(killpg(group, None).is_ok() && dir.join("record.json").exists());
        drop(task);
        assert!(!dir.exists());
        let gone = async {
            while killpg(group, None).is_ok() {
                tokio::time::sleep(BEGIN_POLL).await;
            }
        };
        tokio::time::timeout(STOP_GRACE, gone).await.unwrap();
    }
}
