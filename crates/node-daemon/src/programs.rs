//! How the programs of sessions are started: through this executable, which first enters the
//! control group of the session and then replaces itself by the program.
//!
//! A program that was moved after its start could have started others by then, which would stay
//! outside. `unsafe` code is forbidden, so nothing can run between `fork` and `exec` either.

use crate::{
    credentials::Secrets,
    failure,
    groups::{self, Groups, SessionGroup},
    library_credentials::LibrarySecrets,
    process::{start_failure, Settings},
};
use kleya_core::{
    limits::{REMOTE_REASON_CHARS_MAX, SESSION_OOM_SCORE_ADJ},
    remote::MemorySize,
    secrets::other_logins,
    Error, Result,
};
use node_core::{Environment, MemoryShortage, NodeFrame};
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs, io,
    os::unix::{fs::FileExt as _, process::CommandExt as _},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
    time::Duration,
};
use tempfile::NamedTempFile;

/// Name of the hidden subcommand of `kleya-noded` that starts a program.
pub const ENTER_COMMAND: &str = "enter";
/// Status of a program that was not found or could not be started, as shells use them.
const STATUS_NOT_FOUND: u8 = 127;
const STATUS_NOT_STARTED: u8 = 126;
/// Steps that a report can name.
const STEP_GROUP: &str = "group";
const STEP_PROGRAM: &str = "program";
// A step replaces the whole of it.
const _: () = assert!(BEGUN.len() < STEP_GROUP.len() + 2);
/// Beginning of the name of a report, which a daemon that is killed leaves behind.
const REPORT_PREFIX: &str = "start-";
/// What a report says until the program has replaced its helper. It has no space, so it is not a
/// step.
const BEGUN: &str = "begun";
/// A report has the name of a step and an error number.
const REPORT_BYTES_MAX: usize = 64;
/// Time between two looks whether the processes of a session have ended.
const SETTLE_POLL: Duration = Duration::from_millis(10);

/// How this daemon starts programs.
#[derive(Debug)]
pub struct Programs {
    helper: Option<PathBuf>,
    /// The groups of sessions, or the reason why there are none.
    groups: std::result::Result<Arc<Groups>, String>,
    reports: PathBuf,
}

impl Programs {
    /// Find out what this host allows, and log once if it has no control groups for sessions.
    ///
    /// `helper` is an executable with the subcommand [`ENTER_COMMAND`]. Without one, programs are
    /// started directly. `state_dir` holds a small file while a program starts.
    #[must_use]
    pub fn prepare(helper: Option<PathBuf>, state_dir: &Path) -> Self {
        remove_reports(state_dir);
        let groups = match &helper {
            None if cfg!(target_os = "linux") => Err("programs are started directly".into()),
            _ => Groups::prepare(),
        };
        let groups = groups
            .inspect(|_| tracing::info!("each session gets a control group of its own"))
            .inspect_err(|reason| tracing::warn!(%reason, "sessions have no memory limit"));
        Self {
            helper,
            groups,
            reports: state_dir.to_owned(),
        }
    }

    /// Whether sessions of this host can have `limit`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ConfigInvalid`] with the reason if it cannot limit memory.
    pub fn check_limit(&self, limit: Option<MemorySize>) -> Result<()> {
        match (&self.groups, limit) {
            (Err(reason), Some(_)) => Err(cannot_limit(reason)),
            _ => Ok(()),
        }
    }

    /// Begin the session `id`, in a control group if there are any, with `limit` or the usual one.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ConfigInvalid`] if there is a `limit` that cannot be kept, and another
    /// error if a session with this `id` has not ended.
    pub fn begin(&self, id: &str, limit: Option<MemorySize>) -> Result<Session> {
        self.check_limit(limit)?;
        let group = match &self.groups {
            Err(_) => None,
            Ok(groups) => {
                let bytes = limit.map_or_else(|| groups.usual_limit(), MemorySize::bytes);
                match (groups.begin(id, bytes), limit) {
                    (Ok(group), _) => Some(group),
                    (Err(error), _) if error.kind() == io::ErrorKind::AlreadyExists => {
                        return Err(failure("another session has the same operation ID"));
                    }
                    (Err(error), Some(_)) => {
                        let kind = error.kind();
                        return Err(cannot_limit(&format!("a control group failed ({kind})")));
                    }
                    // Nobody could repair a Node on which no program starts any more.
                    (Err(error), None) => {
                        tracing::warn!(%error, "a session has no control group");
                        None
                    }
                }
            }
        };
        debug_assert!(limit.is_none() || group.is_some());
        Ok(Session {
            group,
            helper: self.helper.clone(),
            reports: self.reports.clone(),
        })
    }
}

/// What the programs of one session share.
#[derive(Debug)]
pub struct Session {
    helper: Option<PathBuf>,
    group: Option<SessionGroup>,
    reports: PathBuf,
}

impl Session {
    /// The last frame of this session, whose program ended with a status or not at all.
    ///
    /// # Errors
    ///
    /// Returns that of `ended`, as [`Self::failed`] tells it.
    pub fn end(&self, ended: Result<i32>) -> Result<NodeFrame> {
        let status = ended.map_err(|error| self.failed(error))?;
        let memory = self.shortage();
        Ok(NodeFrame::Finished { status, memory })
    }

    /// `error`, and what the session had lost for lack of memory, which can be the reason: a step
    /// of a job that lost its compiler leaves no program for the next one.
    #[must_use]
    pub fn failed(&self, error: Error) -> Error {
        let Error::Io(cause) = &error else {
            return error;
        };
        let Some(memory) = self.shortage() else {
            return error;
        };
        let cause = match cause.kind() {
            io::ErrorKind::Other => cause.to_string(),
            kind => kind.to_string(),
        };
        let ended = memory.ended;
        let processes = if ended == 1 { "process" } else { "processes" };
        let loss = format!(
            " (the kernel had ended {ended} {processes} of this session for lack of memory)"
        );
        failure(&with_loss(&cause, &loss))
    }

    /// End every process of the session, if it has a control group.
    pub(crate) fn kill(&self) {
        if let Some(group) = &self.group {
            group.kill();
        }
    }

    /// Wait until no process of the session runs any more, for at most `limit`. Without a control
    /// group, nobody knows that.
    pub(crate) async fn settle(&self, limit: Duration) {
        let Some(group) = &self.group else {
            return;
        };
        let emptied = async {
            while !group.is_empty() {
                tokio::time::sleep(SETTLE_POLL).await;
            }
        };
        if tokio::time::timeout(limit, emptied).await.is_err() {
            tracing::warn!("processes of a session did not end");
        }
    }

    fn shortage(&self) -> Option<MemoryShortage> {
        let memory = self.group.as_ref().and_then(SessionGroup::shortage);
        if let Some(memory) = &memory {
            tracing::warn!(?memory, "the kernel ended processes of a session");
        }
        memory
    }

    /// The command line that starts `argv` in this session, with `secrets` in its environment.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ConfigInvalid`] if `argv` names no program.
    pub fn program(&self, argv: &[String], secrets: Secrets) -> Result<Program> {
        let Some(name) = argv.first().filter(|name| !name.is_empty()).cloned() else {
            return Err(crate::invalid("expected a program"));
        };
        let literal = argv.iter().map(OsString::from);
        let Some(helper) = &self.helper else {
            let argv = literal.collect();
            return Ok(Program {
                name,
                argv,
                report: None,
                library: None,
                secrets,
            });
        };
        // A full disk must not keep anybody from deleting files.
        let report = tempfile::Builder::new()
            .prefix(REPORT_PREFIX)
            .tempfile_in(&self.reports)
            .inspect_err(|error| tracing::warn!(%error, "a program starts without a report"))
            .ok();
        let mut line = vec![helper.into(), ENTER_COMMAND.into()];
        if let Some(group) = &self.group {
            line.extend(["--group".into(), group.path().into()]);
        }
        if let Some(report) = &report {
            line.extend(["--report".into(), report.path().into()]);
        }
        line.push("--".into());
        line.extend(literal);
        debug_assert!(line.len() > argv.len());
        Ok(Program {
            name,
            argv: line,
            report,
            library: None,
            secrets,
        })
    }
}

/// A program that is about to run.
pub struct Program {
    /// The program that the controller asked for, without the helper that starts it.
    name: String,
    argv: Vec<OsString>,
    report: Option<NamedTempFile>,
    /// Credentials for the servers of the Library. Only until the program has started.
    library: LibrarySecrets,
    /// Only until the program has started.
    secrets: Secrets,
}

impl Program {
    /// The same program, with the credentials for the servers of the Library in its environment.
    #[must_use]
    pub fn with_library(self, library: LibrarySecrets) -> Self {
        Self { library, ..self }
    }

    /// The executable to start.
    #[must_use]
    pub fn executable(&self) -> &OsStr {
        &self.argv[0]
    }

    /// The arguments of [`Self::executable`].
    #[must_use]
    pub fn arguments(&self) -> &[OsString] {
        &self.argv[1..]
    }

    /// Every variable of the program: those of `settings`, the credentials for the servers of the
    /// Library, and the secrets of the command, which win. A login of an agent among these is the
    /// only one.
    ///
    /// It borrows all values, so that no copy of a secret is made here.
    #[must_use]
    pub fn environment<'a>(&'a self, settings: &'a Settings) -> BTreeMap<&'a str, &'a str> {
        let borrowed = |env: &'a Environment| env.iter().map(|(k, v)| (k.as_str(), v.as_str()));
        let mut env: BTreeMap<_, _> = borrowed(&settings.env).collect();
        if let Some(library) = &self.library {
            let values = library.values.iter();
            env.extend(values.map(|(name, value)| (name.as_str(), value.as_str())));
        }
        if let Some(secrets) = &self.secrets {
            for name in other_logins(&secrets.values) {
                env.remove(name);
            }
            env.extend(borrowed(&secrets.values));
        }
        env
    }

    /// Whether the program has replaced the helper that starts it. A start without a helper had
    /// failed at once.
    ///
    /// The helper holds a lock on the report, which the kernel lets go of when the program
    /// replaces it, or when it ends.
    pub(crate) fn has_begun(&self) -> io::Result<bool> {
        let Some(report) = &self.report else {
            return Ok(true);
        };
        let mut bytes = [0; REPORT_BYTES_MAX];
        let length = report.as_file().read_at(&mut bytes, 0)?;
        if &bytes[..length] != BEGUN.as_bytes() {
            return Ok(false);
        }
        // Another open file, because this lock must not stay.
        match fs::File::open(report.path()).map(|file| file.try_lock()) {
            Ok(Ok(())) => {}
            Ok(Err(fs::TryLockError::WouldBlock)) => return Ok(false),
            // Only the program can have removed it.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Ok(Err(fs::TryLockError::Error(error))) | Err(error) => return Err(error),
        }
        // A helper that failed has said so before it let go.
        let length = report.as_file().read_at(&mut bytes, 0)?;
        Ok(&bytes[..length] == BEGUN.as_bytes())
    }

    /// Let go of the secrets, which the program has by now.
    pub(crate) fn forget_secrets(&mut self) {
        self.library = None;
        self.secrets = None;
    }

    /// Say what the controller is told about a program that cannot be started with `settings`.
    pub(crate) fn start_error(&self, error: io::Error, settings: &Settings) -> Error {
        match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => {
                start_failure(&self.name, settings.search_path(), &settings.cwd)
            }
            _ => error.into(),
        }
    }

    /// Tell the end of the program, with `status`, from a start that failed.
    ///
    /// # Errors
    ///
    /// Returns why the program was not started.
    pub fn outcome(&self, status: i32, settings: &Settings) -> Result<i32> {
        let not_started = [STATUS_NOT_FOUND, STATUS_NOT_STARTED].map(i32::from);
        let report = self
            .report
            .as_ref()
            .filter(|_| not_started.contains(&status));
        let Some(report) = report else {
            return Ok(status);
        };
        // The open file, because a program can have removed its name.
        let mut bytes = [0; REPORT_BYTES_MAX];
        let length = report.as_file().read_at(&mut bytes, 0)?;
        let text = std::str::from_utf8(&bytes[..length]).map_err(|_| crate::protocol())?;
        let Some((step, number)) = text.split_once(' ') else {
            // The program ran and ended with this status itself.
            return Ok(status);
        };
        let number = number.parse().map_err(|_| crate::protocol())?;
        let error = io::Error::from_raw_os_error(number);
        tracing::debug!(step, %error, "a program was not started");
        Err(if step == STEP_PROGRAM {
            self.start_error(error, settings)
        } else {
            failure("the program could not enter the control group of its session")
        })
    }
}

/// `cause` and `loss` in one reason for the controller, which is cut at its limit. The end of a
/// long `cause` gives way, so that the loss is not cut off.
fn with_loss(cause: &str, loss: &str) -> String {
    let room = REMOTE_REASON_CHARS_MAX.saturating_sub(loss.chars().count());
    debug_assert!(room > 0, "a loss is described in one sentence");
    let mut reason: String = cause.chars().take(room).collect();
    reason.push_str(loss);
    reason
}

/// A limit is never ignored, so nothing is started without it.
fn cannot_limit(reason: &str) -> Error {
    crate::invalid(&format!("this Node cannot limit memory: {reason}"))
}

/// Remove the reports of a daemon that was killed.
fn remove_reports(state_dir: &Path) {
    let Ok(entries) = fs::read_dir(state_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_str().is_some_and(|n| n.starts_with(REPORT_PREFIX)) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Enter `group`, and replace this process by the program `argv`. Returns only if that fails.
///
/// The error is written to `report`, or to stderr if there is none.
pub fn enter(group: Option<&Path>, report: Option<&Path>, argv: &[OsString]) -> ExitCode {
    // Open until the program replaces this process.
    let begun = report.map(announce);
    let entered = group.map_or(Ok(()), groups::enter);
    let (step, error) = match (entered, argv.split_first()) {
        (Err(error), _) => (STEP_GROUP, error),
        (Ok(()), None) => (STEP_PROGRAM, io::ErrorKind::InvalidInput.into()),
        (Ok(()), Some((program, arguments))) => {
            raise_oom_score();
            let mut command = std::process::Command::new(program);
            (STEP_PROGRAM, command.args(arguments).exec())
        }
    };
    let number = error.raw_os_error().unwrap_or_default();
    let line = format!("{step} {number}");
    let written = begun.is_some_and(|file| {
        let written = file.and_then(|file| file.write_all_at(line.as_bytes(), 0));
        written.is_ok()
    });
    if !written {
        tell(&error);
    }
    ExitCode::from(if error.kind() == io::ErrorKind::NotFound {
        STATUS_NOT_FOUND
    } else {
        STATUS_NOT_STARTED
    })
}

/// Lock the report, and say in it that the helper runs. See [`Program::has_begun`].
fn announce(report: &Path) -> io::Result<fs::File> {
    let file = fs::File::options().write(true).open(report)?;
    file.try_lock()?;
    file.write_all_at(BEGUN.as_bytes(), 0)?;
    Ok(file)
}

/// Say on the stderr of the session why its program was not started.
#[allow(clippy::print_stderr)] // The text is that of an error number.
fn tell(error: &io::Error) {
    eprintln!("kleya-noded: the program was not started: {error}");
}

/// Let the kernel end this process, and the programs that it starts, before a daemon of Kleya.
///
/// Raising the value needs no right. It is only a preference, so an error stops nothing.
fn raise_oom_score() {
    let file = Path::new("/proc/self/oom_score_adj");
    let current = fs::read_to_string(file).ok();
    let current = current.and_then(|text| text.trim_end().parse::<i32>().ok());
    if current.is_some_and(|score| score < SESSION_OOM_SCORE_ADJ) {
        let _ = groups::put(file, &SESSION_OOM_SCORE_ADJ.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn programs(state: &Path, groups: std::result::Result<Arc<Groups>, String>) -> Programs {
        Programs {
            helper: None,
            groups,
            reports: state.to_owned(),
        }
    }

    #[test]
    fn only_reports_of_an_earlier_daemon_are_removed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        for name in ["start-abc", "machine.json"] {
            fs::write(dir.path().join(name), "")?;
        }
        drop(Programs::prepare(None, dir.path()));
        assert!(!dir.path().join("start-abc").exists());
        assert!(dir.path().join("machine.json").exists());
        Ok(())
    }

    #[test]
    fn a_long_reason_does_not_cut_off_the_loss() {
        let loss = " (lost)";
        let room = REMOTE_REASON_CHARS_MAX - loss.len();
        for (chars, kept) in [(room - 1, room - 1), (room, room), (room + 1, room)] {
            let reason = with_loss(&"é".repeat(chars), loss);
            assert_eq!(reason, format!("{}{loss}", "é".repeat(kept)), "{chars}");
            assert!(reason.chars().count() <= REMOTE_REASON_CHARS_MAX);
        }
    }

    #[test]
    fn a_limit_that_cannot_be_kept_starts_nothing() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let id = "a".repeat(64);
        let limit = Some("64MiB".parse()?);
        let none = programs(dir.path(), Err("no reason".into()));
        // A directory without the files of the kernel, in which no group can be limited.
        let broken = Groups::new(dir.path().to_owned(), dir.path().to_owned(), 1 << 30);
        let broken = programs(dir.path(), Ok(Arc::new(broken)));
        for (programs, reason) in [(none, "no reason"), (broken, "a control group failed")] {
            let refused = programs.begin(&id, limit).map(drop);
            let expected = format!("this Node cannot limit memory: {reason}");
            let Err(Error::ConfigInvalid { reason }) = refused else {
                return Err(failure("the limit was not refused"));
            };
            assert!(reason.starts_with(&expected), "{reason}");
            // Without a limit, a program starts all the same.
            assert!(programs.begin(&id, None)?.group.is_none());
        }
        assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn a_repeated_operation_is_not_a_limit_that_cannot_be_kept() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let id = "a".repeat(64);
        fs::create_dir(dir.path().join(format!("session-{id}")))?;
        let groups = Groups::new(dir.path().to_owned(), dir.path().to_owned(), 1 << 30);
        let programs = programs(dir.path(), Ok(Arc::new(groups)));
        for limit in [None, Some("64MiB".parse()?)] {
            let refused = programs.begin(&id, limit).map(drop);
            let same = "another session has the same operation ID";
            assert!(matches!(&refused, Err(Error::Io(e)) if e.to_string() == same));
        }
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    }
}
