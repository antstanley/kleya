//! What `kleya-noded` does with tasks: it starts their supervisors, and reads what these leave.
//!
//! It keeps nothing about a task in memory but its start, so a task does not notice whether
//! `kleya-noded` runs.

pub mod launch;
pub(crate) mod message;
pub(crate) mod output;
pub(crate) mod record;

use crate::{failure, invalid, library_credentials::LibrarySecrets, now_unix, process::Settings};
use kleya_core::{
    limits::{TASKS_RUNNING_MAX, TASK_START_SECONDS, TASK_STOP_GRACE_SECONDS},
    Error, Result,
};
use kleya_ipc::{connect_verified, ensure_private_dir};
use launch::TaskStarter;
use message::{Reply, Request, StartTask};
use node_core::{RemoteArgv, TaskId, TaskNote, TaskState, TaskStatus, NO_SUCH_TASK};
use output::Reader;
use record::Seen;
use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};
use tokio::{io::AsyncWriteExt as _, net::UnixStream};

/// Directory of all tasks, below the state directory.
const TASKS_DIR: &str = "tasks";
const START_LIMIT: Duration = Duration::from_secs(TASK_START_SECONDS);
/// Time for the answer to a request to stop. After the grace period, the supervisor reads the
/// rest of the output and waits for the last process.
const STOP_LIMIT: Duration = Duration::from_secs(TASK_STOP_GRACE_SECONDS + 10);
/// Time between two looks whether the supervisor listens.
const CONNECT_POLL: Duration = Duration::from_millis(20);

const _: () = assert!(CONNECT_POLL.as_millis() * 10 < START_LIMIT.as_millis());
const _: () =
    assert!(START_LIMIT.as_secs() + STOP_LIMIT.as_secs() < kleya_core::limits::TASK_ANSWER_SECONDS);

/// How often a controller has revoked this Node since `kleya-noded` runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pairing(u64);

/// A task that is to start.
pub(crate) struct NewTask {
    pub op_id: String,
    pub argv: RemoteArgv,
    /// With the memory limit of the task.
    pub settings: Settings,
    pub library: LibrarySecrets,
    pub input: Vec<u8>,
    pub note: TaskNote,
}

/// What a `task-log` sends.
pub(crate) struct Log {
    pub task: TaskStatus,
    pub stdout: Reader,
    pub stderr: Reader,
}

#[derive(Debug, Default)]
struct State {
    /// Tasks whose start has no end yet. Nobody else knows them.
    starting: HashSet<TaskId>,
    revocations: u64,
}

/// The tasks of this Node.
#[derive(Debug)]
pub struct Tasks {
    root: PathBuf,
    run_dir: PathBuf,
    starter: TaskStarter,
    state: Mutex<State>,
    /// Held while the tasks are counted and one is added.
    count: tokio::sync::Mutex<()>,
}

/// Marks a task as starting until it is dropped.
struct Starting<'a> {
    tasks: &'a Tasks,
    id: TaskId,
}

impl Drop for Starting<'_> {
    fn drop(&mut self) {
        self.tasks.state().starting.remove(&self.id);
    }
}

fn no_such_task() -> Error {
    invalid(NO_SUCH_TASK)
}

/// Run `f`, which waits for the disk.
async fn on_disk<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    let done = tokio::task::spawn_blocking(f).await;
    done.map_err(|_| failure("a look at the tasks was interrupted"))?
}

impl Tasks {
    /// The tasks below `state_dir`, whose supervisors listen below `run_dir`.
    #[must_use]
    pub fn new(state_dir: &Path, run_dir: &Path, starter: TaskStarter) -> Self {
        Self {
            root: state_dir.join(TASKS_DIR),
            run_dir: run_dir.to_owned(),
            starter,
            state: Mutex::default(),
            count: tokio::sync::Mutex::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn dir(&self, id: &TaskId) -> PathBuf {
        self.root.join(id.as_str())
    }

    /// The pairing that a session belongs to which is opened now.
    #[must_use]
    pub fn pairing(&self) -> Pairing {
        Pairing(self.state().revocations)
    }

    /// Delete what is too old, and what starts and supervisors have left behind.
    pub async fn tidy(&self) {
        let _counting = self.count.lock().await;
        if let Err(error) = self.tidy_and_count().await {
            tracing::warn!(%error, "old tasks were not deleted");
        }
    }

    /// Delete what is too old, and return how many tasks run.
    async fn tidy_and_count(&self) -> Result<usize> {
        let starting = self.state().starting.clone();
        let (root, sockets) = (self.root.clone(), message::sockets_dir(&self.run_dir));
        let now = now_unix()?;
        on_disk(move || tidy(&root, &sockets, &starting, now)).await
    }

    /// Start a task, and return once its program runs.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ConfigInvalid`] if the task is refused, and another error if it could not
    /// be started. Nothing of it is left then.
    pub(crate) async fn start(&self, new: NewTask, pairing: Pairing) -> Result<()> {
        let id = TaskId::of_operation(&new.op_id)?;
        let (dir, starting) = self.admit(&id, pairing).await?;
        let handed_over = self.hand_over(&id, dir, new);
        let started = tokio::time::timeout(START_LIMIT, handed_over).await;
        let started = started
            .unwrap_or_else(|_| Err(failure("the task took too long to start and was given up")));
        if let Err(error) = started {
            self.undo(&id).await;
            return Err(error);
        }
        // A revocation ends the tasks that it finds, and leaves this one to its start.
        let is_paired = {
            let mut state = self.state();
            state.starting.remove(&id);
            state.revocations == pairing.0
        };
        drop(starting);
        if !is_paired {
            self.end(&id).await?;
            return Err(revoked());
        }
        Ok(())
    }

    /// Make the directory of a task, if there is room for one more.
    async fn admit(&self, id: &TaskId, pairing: Pairing) -> Result<(PathBuf, Starting<'_>)> {
        let _counting = self.count.lock().await;
        let running = self.tidy_and_count().await? + self.state().starting.len();
        if running >= TASKS_RUNNING_MAX {
            return Err(invalid(&format!(
                "{running} tasks run on this Node, which is the most; kleya task stop ends one"
            )));
        }
        let (root, name) = (self.root.clone(), id.clone());
        let dir = on_disk(move || record::create_dir(&root, &name)).await?;
        let mut state = self.state();
        state.starting.insert(id.clone());
        let is_paired = state.revocations == pairing.0;
        drop(state);
        let starting = Starting {
            tasks: self,
            id: id.clone(),
        };
        if !is_paired {
            let _ = fs::remove_dir(&dir);
            return Err(revoked());
        }
        Ok((dir, starting))
    }

    /// Start the supervisor and give it the task.
    async fn hand_over(&self, id: &TaskId, dir: PathBuf, new: NewTask) -> Result<()> {
        ensure_private_dir(&self.run_dir)?;
        ensure_private_dir(&message::sockets_dir(&self.run_dir))?;
        // A supervisor without it ends at once.
        ensure_private_dir(&message::socket_dir(&self.run_dir, id))?;
        self.starter.start(&self.run_dir, id).await?;
        let mut stream = self.connect_first(id).await;
        let start = StartTask {
            dir,
            op_id: new.op_id,
            argv: new.argv,
            cwd: new.settings.cwd,
            env: new.settings.env,
            memory: new.settings.memory,
            library: new.library,
            input_bytes: new.input.len(),
            note: new.note,
        };
        message::send(&mut stream, &Request::Start(Box::new(start))).await?;
        let sent = stream.write_all(&new.input).await;
        // A supervisor that has refused the start has said why.
        let reply = message::receive(&mut stream).await;
        match reply {
            Ok(Reply::Started {}) => Ok(sent?),
            Ok(Reply::Invalid { reason }) => Err(invalid(&reason)),
            Ok(Reply::Failed { reason }) => Err(failure(&reason)),
            Ok(Reply::Stopped {}) => Err(crate::protocol()),
            Err(_) => Err(failure("the supervisor of the task ended before it ran")),
        }
    }

    /// Connect to a supervisor that begins to listen. The caller limits the time.
    async fn connect_first(&self, id: &TaskId) -> UnixStream {
        let socket = message::socket(&self.run_dir, id);
        loop {
            match connect_verified(&socket).await {
                Ok(stream) => return stream,
                Err(_) => tokio::time::sleep(CONNECT_POLL).await,
            }
        }
    }

    /// Leave nothing of a task that did not start.
    async fn undo(&self, id: &TaskId) {
        // The supervisor has lost its connection and ends the program, but it can have been late.
        if let Err(error) = self.end(id).await {
            tracing::debug!(%error, task = %id, "a start is undone");
        }
        for dir in [self.dir(id), message::socket_dir(&self.run_dir, id)] {
            remove(&dir);
        }
    }

    async fn look(&self, id: &TaskId) -> Result<Seen> {
        let (dir, name, now) = (self.dir(id), id.clone(), now_unix()?);
        let seen = on_disk(move || Ok(record::look(&dir, &name, now)?)).await?;
        seen.ok_or_else(no_such_task)
    }

    /// The same for a request, which does not see a task that is starting.
    async fn find(&self, id: &TaskId) -> Result<Seen> {
        if self.state().starting.contains(id) {
            return Err(no_such_task());
        }
        self.look(id).await
    }

    async fn all(&self) -> Result<Vec<(TaskId, Seen)>> {
        let (root, now) = (self.root.clone(), now_unix()?);
        let mut tasks = on_disk(move || Ok(record::all(&root, now)?)).await?;
        let state = self.state();
        tasks.retain(|(id, _)| !state.starting.contains(id));
        Ok(tasks)
    }

    /// How all tasks are, the one that began last first.
    pub(crate) async fn list(&self) -> Result<Vec<TaskStatus>> {
        let tasks = self.all().await?;
        Ok(tasks.into_iter().map(|(_, seen)| seen.status).collect())
    }

    /// Open what is kept of the output of a task.
    pub(crate) async fn log(&self, id: &TaskId) -> Result<Log> {
        let seen = self.find(id).await?;
        if seen.status.state == TaskState::Unknown {
            return Err(self.of_another_revision("read", id, &seen));
        }
        let dir = self.dir(id);
        on_disk(move || {
            Ok(Log {
                task: seen.status,
                stdout: Reader::new(&dir, output::STDOUT)?,
                stderr: Reader::new(&dir, output::STDERR)?,
            })
        })
        .await
    }

    /// How a task is.
    pub(crate) async fn status(&self, id: &TaskId) -> Result<TaskStatus> {
        Ok(self.find(id).await?.status)
    }

    /// Whether a task has ended, is lost or is gone.
    pub(crate) async fn is_over(&self, id: &TaskId) -> Result<bool> {
        let dir = self.dir(id);
        on_disk(move || Ok(record::is_over(&dir))).await
    }

    /// End a task and everything that it has started. One that is over is left as it is.
    pub(crate) async fn stop(&self, id: &TaskId) -> Result<()> {
        self.find(id).await?;
        self.end(id).await
    }

    async fn end(&self, id: &TaskId) -> Result<()> {
        let seen = self.look(id).await?;
        if !seen.runs {
            return Ok(());
        }
        if seen.status.state == TaskState::Unknown {
            return Err(self.of_another_revision("ended", id, &seen));
        }
        let asked = tokio::time::timeout(STOP_LIMIT, self.ask_to_stop(id)).await;
        if matches!(asked, Ok(Ok(Reply::Stopped {}))) {
            return Ok(());
        }
        // It can have ended by itself before it was asked.
        if !self.look(id).await?.runs {
            return Ok(());
        }
        let by_hand = self.starter.by_hand(id, seen.supervisor);
        Err(failure(&format!(
            "the supervisor of the task does not answer; to end it, run on the Node: {by_hand}"
        )))
    }

    async fn ask_to_stop(&self, id: &TaskId) -> Result<Reply> {
        let mut stream = connect_verified(&message::socket(&self.run_dir, id)).await?;
        message::send(&mut stream, &Request::Stop {}).await?;
        message::receive(&mut stream).await
    }

    fn of_another_revision(&self, what: &str, id: &TaskId, seen: &Seen) -> Error {
        let begin =
            format!("another revision of kleya-noded began the task, so it cannot be {what}");
        failure(&if seen.runs {
            let by_hand = self.starter.by_hand(id, seen.supervisor);
            format!("{begin}; to end it, run on the Node: {by_hand}")
        } else {
            format!("{begin}; its files are in {}", self.dir(id).display())
        })
    }

    /// Delete the output and the record of a task that is over.
    pub(crate) async fn remove(&self, id: &TaskId) -> Result<()> {
        if self.find(id).await?.runs {
            return Err(invalid("the task runs; kleya task stop ends it"));
        }
        let dirs = [self.dir(id), message::socket_dir(&self.run_dir, id)];
        on_disk(move || {
            for dir in &dirs {
                remove(dir);
            }
            Ok(())
        })
        .await
    }

    /// End all tasks, because the controller has revoked this Node. Sessions that are open can
    /// start no further one. Nothing is deleted.
    pub fn controller_revoked(self: &Arc<Self>) {
        self.state().revocations += 1;
        let tasks = Arc::clone(self);
        tokio::spawn(async move {
            let running = match tasks.all().await {
                Ok(all) => all.into_iter().filter(|(_, seen)| seen.runs),
                Err(error) => {
                    tracing::error!(%error, "the tasks of a revoked Node cannot be found");
                    return;
                }
            };
            let mut ends = tokio::task::JoinSet::new();
            for (id, _) in running {
                let tasks = Arc::clone(&tasks);
                ends.spawn(async move {
                    match tasks.end(&id).await {
                        Ok(()) => tracing::info!(task = %id, "ended after the revocation"),
                        Err(error) => tracing::error!(%error, task = %id, "a task goes on"),
                    }
                });
            }
            while ends.join_next().await.is_some() {}
        });
    }
}

fn revoked() -> Error {
    failure("the controller of this Node has revoked it")
}

/// Delete a directory with everything in it. One that is not there is no error.
fn remove(dir: &Path) {
    match fs::remove_dir_all(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => tracing::warn!(%error, dir = %dir.display(), "a task was not deleted"),
    }
}

/// Delete tasks that are too old, directories without a record, and those of sockets on which
/// nobody listens. Returns how many tasks run.
fn tidy(root: &Path, sockets: &Path, starting: &HashSet<TaskId>, now: u64) -> Result<usize> {
    let mut tasks = record::all(root, now)?;
    tasks.retain(|(id, _)| !starting.contains(id));
    let old = record::outdated(&tasks, now);
    for id in &old {
        remove(&root.join(id.as_str()));
    }
    tasks.retain(|(id, _)| !old.contains(id));
    for entry in fs::read_dir(root).into_iter().flatten().flatten() {
        let Some(id) = record::task_name(&entry).filter(|id| !starting.contains(id)) else {
            continue;
        };
        if matches!(record::look(&entry.path(), &id, now), Ok(None)) {
            remove(&entry.path());
        }
    }
    let running = tasks.into_iter().filter(|(_, seen)| seen.runs);
    let running: HashSet<_> = running.map(|(id, _)| id).collect();
    for entry in fs::read_dir(sockets).into_iter().flatten().flatten() {
        let Some(id) = record::task_name(&entry) else {
            continue;
        };
        if !running.contains(&id) && !starting.contains(&id) {
            remove(&entry.path());
        }
    }
    Ok(running.len())
}
