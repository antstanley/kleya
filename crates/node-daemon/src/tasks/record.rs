//! What is kept of a task in `tasks/<ID>/`: its record, how much it has written, and its result.
//!
//! The supervisor of a task writes these files, and holds a lock on the record while it lives.
//! `kleya-noded` only reads them, so that a task needs none of its memory.

use crate::failure;
use kleya_core::{
    limits::{TASKS_KEPT_MAX, TASK_KEEP_DAYS, TASK_NOTE_BYTES_MAX},
    Result,
};
use node_core::{MemoryShortage, TaskId, TaskNote, TaskOutput, TaskState, TaskStatus};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read as _, Write as _},
    os::unix::fs::{DirBuilderExt as _, FileExt as _, OpenOptionsExt as _},
    path::{Path, PathBuf},
};

/// Form of the files of a task and of the messages to its supervisor. A task of another one can
/// only be named.
pub(crate) const TASK_FORMAT: u32 = 1;

const RECORD_FILE: &str = "record.json";
/// Name of the record until it is complete.
const RECORD_DRAFT: &str = "record.new";
const RESULT_FILE: &str = "result.json";
/// Holds the space for the result while the program runs.
const RESULT_DRAFT: &str = "result.new";
const PROGRESS_FILE: &str = "progress";
/// Size of the result. A reason has at most 200 characters.
const RESULT_BYTES: usize = 4_096;
/// A record is a note and three numbers.
const RECORD_BYTES_MAX: usize = TASK_NOTE_BYTES_MAX + 1_024;
/// Digits of the largest number in the progress of a task.
const NUMBER_DIGITS: usize = 20;
/// Numbers in the progress of a task: two for each stream, and a time.
const PROGRESS_NUMBERS: usize = 5;
const PROGRESS_BYTES: usize = PROGRESS_NUMBERS * (NUMBER_DIGITS + 1);
const DAY_SECONDS: u64 = 86_400;

/// The command of a task, and when it began.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Record {
    /// [`TASK_FORMAT`].
    pub format: u32,
    /// Process of the supervisor.
    pub supervisor: u32,
    /// Unix time at which the program was started.
    pub started: u64,
    /// What `kleya` left.
    pub note: TaskNote,
}

/// The part of a record that every revision writes.
#[derive(Debug, Deserialize)]
struct RecordHeader {
    format: u32,
    supervisor: u32,
}

/// How a task ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(crate) enum Outcome {
    /// The program ended.
    Ended {
        /// Its status, as a shell gives it.
        status: i32,
        /// What the kernel ended for lack of memory.
        memory: Option<MemoryShortage>,
    },
    /// The supervisor had to end before the program did.
    Lost {
        /// Why.
        reason: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskResult {
    format: u32,
    /// Unix time of the end.
    ended: u64,
    outcome: Outcome,
}

/// How much a program has written, and when it last did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Progress {
    pub stdout: TaskOutput,
    pub stderr: TaskOutput,
    /// Unix time, or 0 if it has written nothing.
    pub last_output: u64,
}

impl Progress {
    /// All numbers with their full width, so that each write replaces the one before it.
    fn encode(&self) -> String {
        let numbers = [
            self.stdout.bytes,
            self.stdout.dropped,
            self.stderr.bytes,
            self.stderr.dropped,
            self.last_output,
        ];
        let text = numbers.map(|n| format!("{n:0NUMBER_DIGITS$}\n")).concat();
        debug_assert_eq!(text.len(), PROGRESS_BYTES);
        text
    }

    fn parse(text: &str) -> Option<Self> {
        let mut numbers = text.lines().map(str::parse::<u64>);
        let mut next = || numbers.next()?.ok();
        let stdout = TaskOutput {
            bytes: next()?,
            dropped: next()?,
        };
        let stderr = TaskOutput {
            bytes: next()?,
            dropped: next()?,
        };
        let last_output = next()?;
        let is_possible = [stdout, stderr].iter().all(|o| o.dropped <= o.bytes);
        is_possible.then_some(Self {
            stdout,
            stderr,
            last_output,
        })
    }
}

/// Make a file that only this user can read, and that did not exist.
pub(crate) fn create_private(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// The files of a task that runs, for its supervisor. The lock on the record goes with it.
#[derive(Debug)]
pub(crate) struct TaskFiles {
    dir: PathBuf,
    /// Locked, which says that the task runs.
    _record: File,
    progress: File,
    result: File,
}

impl TaskFiles {
    /// Write the record of a task that begins now. Everything that its end needs is there then,
    /// so that a full disk cannot turn an ended task into a lost one.
    pub fn create(dir: &Path, record: &Record) -> Result<Self> {
        debug_assert_eq!(record.format, TASK_FORMAT);
        let mut result = create_private(&dir.join(RESULT_DRAFT))?;
        result.write_all(&[b' '; RESULT_BYTES])?;
        let mut progress = create_private(&dir.join(PROGRESS_FILE))?;
        progress.write_all(Progress::default().encode().as_bytes())?;
        let json = serde_json::to_vec(record).map_err(io::Error::from)?;
        assert!(json.len() <= RECORD_BYTES_MAX, "the note was validated");
        let draft = dir.join(RECORD_DRAFT);
        let mut file = create_private(&draft)?;
        file.write_all(&json)?;
        // Before it has its name, so that nobody sees it without its lock.
        file.try_lock().map_err(io::Error::from)?;
        fs::rename(&draft, dir.join(RECORD_FILE))?;
        Ok(Self {
            dir: dir.to_owned(),
            _record: file,
            progress,
            result,
        })
    }

    /// The file with the progress, for whoever reads the output.
    pub fn progress_board(&self) -> Result<ProgressBoard> {
        Ok(ProgressBoard(self.progress.try_clone()?))
    }

    /// Write how the task ended.
    pub fn finish(&self, outcome: Outcome, now: u64) -> Result<()> {
        let result = TaskResult {
            format: TASK_FORMAT,
            ended: now,
            outcome,
        };
        let mut json = serde_json::to_vec(&result).map_err(io::Error::from)?;
        assert!(json.len() <= RESULT_BYTES, "a reason is short");
        json.resize(RESULT_BYTES, b' ');
        self.result.write_all_at(&json, 0)?;
        fs::rename(self.dir.join(RESULT_DRAFT), self.dir.join(RESULT_FILE))?;
        Ok(())
    }
}

/// Where a supervisor says how much its program has written.
#[derive(Debug)]
pub(crate) struct ProgressBoard(File);

impl ProgressBoard {
    pub fn show(&self, progress: &Progress) {
        let written = self.0.write_all_at(progress.encode().as_bytes(), 0);
        if let Err(error) = written {
            tracing::warn!(%error, "the progress of a task was not written");
        }
    }
}

/// What the files of a task say.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Seen {
    pub status: TaskStatus,
    /// Whether its supervisor lives. One of another revision can.
    pub runs: bool,
    /// Unix time of its end, or of the last sign of life if nobody knows it.
    over_since: u64,
    /// Process of the supervisor, if the record names one.
    pub supervisor: Option<u32>,
}

/// Read at most `max` bytes of a file. More is an error.
fn read_small(path: &Path, max: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let limit = max as u64 + 1;
    File::open(path)?.take(limit).read_to_end(&mut bytes)?;
    if bytes.len() > max {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(bytes)
}

/// Whether somebody holds the lock on the record in `dir`.
fn is_locked(dir: &Path) -> io::Result<bool> {
    match File::open(dir.join(RECORD_FILE))?.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn read_result(dir: &Path) -> io::Result<Option<TaskResult>> {
    match read_small(&dir.join(RESULT_FILE), RESULT_BYTES) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// How much a program has written. A machine that lost its power can have lost this.
pub(crate) fn read_progress(dir: &Path) -> Progress {
    let bytes = read_small(&dir.join(PROGRESS_FILE), PROGRESS_BYTES);
    let text = bytes.ok().and_then(|bytes| String::from_utf8(bytes).ok());
    let progress = text.and_then(|text| Progress::parse(&text));
    progress.unwrap_or_default()
}

/// Whether the task in `dir` has ended, is lost, or is gone.
pub(crate) fn is_over(dir: &Path) -> bool {
    dir.join(RESULT_FILE).exists() || !is_locked(dir).unwrap_or(false)
}

/// Seconds since 1970 at which `path` was changed, or 0.
fn changed_at(path: &Path) -> u64 {
    let changed = fs::metadata(path).and_then(|meta| meta.modified()).ok();
    let since = changed.and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
    since.map_or(0, |since| since.as_secs())
}

/// Read the task `id` in `dir` at the time `now`. Returns none if it has no record, because its
/// start has not come that far or has failed.
pub(crate) fn look(dir: &Path, id: &TaskId, now: u64) -> io::Result<Option<Seen>> {
    // Before the lock, because a supervisor lets go of it after it has written the result.
    let early = read_result(dir);
    let runs = match is_locked(dir) {
        Ok(locked) => locked,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let result = match early {
        Ok(None) if !runs => read_result(dir),
        early => early,
    };
    let bytes = read_small(&dir.join(RECORD_FILE), RECORD_BYTES_MAX)?;
    let header: Option<RecordHeader> = serde_json::from_slice(&bytes).ok();
    let supervisor = header.as_ref().map(|header| header.supervisor);
    let changed = changed_at(&dir.join(PROGRESS_FILE)).max(changed_at(dir));
    let known = header.filter(|header| header.format == TASK_FORMAT);
    let record = known.and_then(|_| serde_json::from_slice::<Record>(&bytes).ok());
    let status = match (record, result) {
        (Some(record), Ok(result)) => {
            let over_since = result.as_ref().map_or(changed, |result| result.ended);
            let status = describe(dir, id, record, result.map(|r| r.outcome), runs, now);
            status.validate().is_ok().then_some((status, over_since))
        }
        _ => None,
    };
    let (status, over_since) = status.unwrap_or_else(|| (TaskStatus::unknown(id.clone()), changed));
    // A task with a result is over, although its supervisor may need a moment to end.
    let runs = runs && !matches!(status.state, TaskState::Ended | TaskState::Lost);
    Ok(Some(Seen {
        status,
        runs,
        over_since,
        supervisor,
    }))
}

fn describe(
    dir: &Path,
    id: &TaskId,
    record: Record,
    outcome: Option<Outcome>,
    runs: bool,
    now: u64,
) -> TaskStatus {
    let progress = read_progress(dir);
    let mut task = TaskStatus {
        started_seconds_ago: Some(now.saturating_sub(record.started)),
        output_seconds_ago: (progress.last_output > 0)
            .then(|| now.saturating_sub(progress.last_output)),
        stdout: Some(progress.stdout),
        stderr: Some(progress.stderr),
        note: Some(record.note),
        ..TaskStatus::unknown(id.clone())
    };
    task.state = match outcome {
        Some(Outcome::Ended { status, memory }) => {
            task.status = Some(status);
            task.memory = memory;
            TaskState::Ended
        }
        Some(Outcome::Lost { reason }) => {
            task.reason = Some(reason);
            TaskState::Lost
        }
        None if runs => TaskState::Running,
        None => TaskState::Lost,
    };
    task
}

/// Every task below `root`, the one that began last first. Without a first task, there is no
/// such directory.
pub(crate) fn all(root: &Path, now: u64) -> io::Result<Vec<(TaskId, Seen)>> {
    let mut found = Vec::new();
    let entries = match fs::read_dir(root) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(found),
        entries => entries?,
    };
    for entry in entries {
        let Some(id) = task_name(&entry?) else {
            continue;
        };
        match look(&root.join(id.as_str()), &id, now) {
            Ok(Some(seen)) => found.push((id, seen)),
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(%error, task = %id, "a task cannot be read");
            }
        }
    }
    found.sort_by_key(|(id, seen)| {
        (
            seen.status.started_seconds_ago.unwrap_or(u64::MAX),
            id.clone(),
        )
    });
    Ok(found)
}

/// The ID that `entry` has as its name.
pub(crate) fn task_name(entry: &fs::DirEntry) -> Option<TaskId> {
    TaskId::new(entry.file_name().to_str()?).ok()
}

/// Which of `tasks` are to be deleted at the time `now`: those that have been over for
/// [`TASK_KEEP_DAYS`], and the oldest of more than [`TASKS_KEPT_MAX`].
pub(crate) fn outdated(tasks: &[(TaskId, Seen)], now: u64) -> Vec<TaskId> {
    let mut over: Vec<_> = tasks.iter().filter(|(_, seen)| !seen.runs).collect();
    over.sort_by_key(|(id, seen)| (std::cmp::Reverse(seen.over_since), id));
    let keep_since = now.saturating_sub(TASK_KEEP_DAYS * DAY_SECONDS);
    let is_old = |at: usize, seen: &Seen| at >= TASKS_KEPT_MAX || seen.over_since <= keep_since;
    let old = over
        .iter()
        .enumerate()
        .filter(|(at, (_, seen))| is_old(*at, seen));
    old.map(|(_, (id, _))| id.clone()).collect()
}

/// Make the directory of the task `id` below `root`.
///
/// # Errors
///
/// Returns [`kleya_core::Error::ConfigInvalid`] if there is one.
pub(crate) fn create_dir(root: &Path, id: &TaskId) -> Result<PathBuf> {
    library_store::private_dir(root)?;
    let dir = root.join(id.as_str());
    match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => Ok(dir),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            Err(crate::invalid("this Node has a task with this ID already"))
        }
        Err(_) => Err(failure("the directory of the task cannot be made")),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
pub(crate) mod tests {
    use super::*;
    use node_core::RemoteArgv;
    use std::os::unix::fs::PermissionsExt as _;

    const NOW: u64 = 1_800_000_000;

    pub(crate) fn note() -> TaskNote {
        TaskNote {
            argv: RemoteArgv::new(vec!["true".into()]).unwrap(),
            space: None,
            ws: None,
            memory: None,
            input: false,
            harness: false,
        }
    }

    fn record() -> Record {
        Record {
            format: TASK_FORMAT,
            supervisor: 42,
            started: NOW - 100,
            note: note(),
        }
    }

    fn id(number: usize) -> TaskId {
        TaskId::new(format!("{number:08x}")).unwrap()
    }

    fn seen(dir: &Path) -> Seen {
        look(dir, &id(1), NOW).unwrap().unwrap()
    }

    #[test]
    fn a_task_runs_while_its_record_is_locked_and_ends_with_its_result() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(look(dir.path(), &id(1), NOW).unwrap(), None);
        let files = TaskFiles::create(dir.path(), &record()).unwrap();
        let progress = Progress {
            stdout: TaskOutput {
                bytes: 7,
                dropped: 2,
            },
            stderr: TaskOutput::default(),
            last_output: NOW - 3,
        };
        files.progress_board().unwrap().show(&progress);
        let now = seen(dir.path());
        assert!(now.runs && !is_over(dir.path()));
        assert_eq!(now.status.state, TaskState::Running);
        assert_eq!(now.status.started_seconds_ago, Some(100));
        assert_eq!(now.status.output_seconds_ago, Some(3));
        assert_eq!(now.status.stdout, Some(progress.stdout));

        let ended = Outcome::Ended {
            status: 143,
            memory: None,
        };
        files.finish(ended, NOW - 1).unwrap();
        // The supervisor still has its lock.
        for _ in 0..2 {
            let now = seen(dir.path());
            assert!(!now.runs && is_over(dir.path()));
            assert_eq!(now.status.state, TaskState::Ended);
            assert_eq!((now.status.status, now.over_since), (Some(143), NOW - 1));
        }
        drop(files);
        assert_eq!(seen(dir.path()).status.status, Some(143));
        for entry in fs::read_dir(dir.path()).unwrap() {
            let mode = entry.unwrap().metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_task_without_a_lock_and_a_result_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        let files = TaskFiles::create(dir.path(), &record()).unwrap();
        drop(files);
        let now = seen(dir.path());
        assert!(!now.runs && now.supervisor == Some(42));
        assert_eq!(
            (now.status.state, now.status.reason),
            (TaskState::Lost, None)
        );

        let dir = tempfile::tempdir().unwrap();
        let files = TaskFiles::create(dir.path(), &record()).unwrap();
        let reason = "it was told to end".to_owned();
        let lost = Outcome::Lost {
            reason: reason.clone(),
        };
        files.finish(lost, NOW).unwrap();
        let now = seen(dir.path());
        assert_eq!(now.status.state, TaskState::Lost);
        assert_eq!(now.status.reason, Some(reason));
    }

    #[test]
    fn a_record_of_another_form_is_unknown_and_names_its_supervisor() {
        for (text, supervisor) in [
            (r#"{"format":2,"supervisor":77,"more":[]}"#, Some(77)),
            (r#"{"format":1,"supervisor":77}"#, Some(77)),
            ("{", None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join(RECORD_FILE);
            fs::write(&file, text).unwrap();
            let held = File::open(&file).unwrap();
            for runs in [false, true] {
                if runs {
                    held.try_lock().unwrap();
                }
                let now = seen(dir.path());
                assert_eq!(now.status, TaskStatus::unknown(id(1)), "{text}");
                assert_eq!((now.runs, now.supervisor), (runs, supervisor));
            }
        }
    }

    #[test]
    fn progress_that_makes_no_sense_counts_as_none() {
        let full = Progress {
            stdout: TaskOutput {
                bytes: u64::MAX,
                dropped: u64::MAX,
            },
            stderr: TaskOutput {
                bytes: 1,
                dropped: 0,
            },
            last_output: 9,
        };
        assert_eq!(Progress::parse(&full.encode()), Some(full));
        assert_eq!(full.encode().len(), PROGRESS_BYTES);
        for bad in [
            "",
            "1\n1\n1\n1\n",
            "1\n2\n1\n1\n1\n",
            "1\n1\n1\n2\n1\n",
            "a\n",
        ] {
            assert_eq!(Progress::parse(bad), None, "{bad:?}");
        }
    }

    fn over(number: usize, over_since: u64) -> (TaskId, Seen) {
        let seen = Seen {
            status: TaskStatus::unknown(id(number)),
            runs: false,
            over_since,
            supervisor: None,
        };
        (id(number), seen)
    }

    #[test]
    fn a_task_is_kept_for_seven_days() {
        assert_eq!(TASK_KEEP_DAYS, 7);
        for (seconds, kept) in [
            (7 * DAY_SECONDS - 1, true),
            (7 * DAY_SECONDS, false),
            (7 * DAY_SECONDS + 1, false),
        ] {
            let mut tasks = [over(1, NOW - seconds)];
            assert_eq!(outdated(&tasks, NOW).is_empty(), kept, "{seconds}");
            tasks[0].1.runs = true;
            assert_eq!(outdated(&tasks, NOW), []);
        }
    }

    #[test]
    fn the_oldest_of_too_many_tasks_are_deleted() {
        for (count, gone) in [
            (TASKS_KEPT_MAX - 1, vec![]),
            (TASKS_KEPT_MAX, vec![]),
            (TASKS_KEPT_MAX + 1, vec![id(0)]),
            (TASKS_KEPT_MAX + 2, vec![id(1), id(0)]),
        ] {
            let mut tasks: Vec<_> = (0..count)
                .map(|n| over(n, NOW - 1_000 + n as u64))
                .collect();
            assert_eq!(outdated(&tasks, NOW), gone, "{count}");
            // One that runs takes no place.
            tasks[count - 1].1.runs = true;
            let fewer = outdated(&tasks, NOW).len();
            assert_eq!(fewer, gone.len().saturating_sub(1), "{count}");
        }
    }

    #[test]
    fn an_id_has_one_directory() {
        let state = tempfile::tempdir().unwrap();
        let root = state.path().join("tasks");
        let dir = create_dir(&root, &id(1)).unwrap();
        for made in [&root, &dir] {
            let mode = fs::metadata(made).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        let refused = create_dir(&root, &id(1)).unwrap_err();
        assert!(refused.to_string().contains("already"), "{refused}");
        assert_eq!(all(&root, NOW).unwrap(), []);
    }
}
