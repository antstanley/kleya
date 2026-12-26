//! How the programs of sessions are started: through this executable, which first enters the
//! control group of the session and then replaces itself by the program.
//!
//! A program that was moved after its start could have started others by then, which would stay
//! outside. `unsafe` code is forbidden, so nothing can run between `fork` and `exec` either.

use crate::{
    failure,
    groups::{self, Groups, SessionGroup},
};
use kleya_core::{limits::SESSION_OOM_SCORE_ADJ, Error, Result};
use node_core::{MemoryShortage, NodeFrame};
use std::{
    ffi::{OsStr, OsString},
    fs, io,
    os::unix::{fs::FileExt as _, process::CommandExt as _},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::Arc,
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
/// Beginning of the name of a report, which a daemon that is killed leaves behind.
const REPORT_PREFIX: &str = "start-";
/// A report has the name of a step and an error number.
const REPORT_BYTES_MAX: usize = 64;

/// How this daemon starts programs.
#[derive(Debug)]
pub struct Programs {
    helper: Option<PathBuf>,
    groups: Option<Arc<Groups>>,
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
            Some(_) => Groups::prepare(),
            None => Err("programs are started directly".into()),
        };
        let groups = groups
            .inspect(|_| tracing::info!("each session gets a control group of its own"))
            .inspect_err(|reason| tracing::warn!(%reason, "sessions have no memory limit"));
        Self {
            helper,
            groups: groups.ok(),
            reports: state_dir.to_owned(),
        }
    }

    /// Begin the session `id`, in a control group if there are any.
    ///
    /// # Errors
    ///
    /// Returns an error if another session with this `id` has not ended.
    pub fn begin(&self, id: &str) -> Result<Session> {
        let group = match &self.groups {
            None => None,
            Some(groups) => match groups.begin(id, groups.usual_limit()) {
                Ok(group) => Some(group),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(failure("another session has the same operation ID"));
                }
                // Nobody could repair a Node on which no program starts any more.
                Err(error) => {
                    tracing::warn!(%error, "a session has no control group");
                    None
                }
            },
        };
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
        failure(&format!(
            "{cause} (the kernel had ended {ended} {processes} of this session for lack of memory)"
        ))
    }

    fn shortage(&self) -> Option<MemoryShortage> {
        let memory = self.group.as_ref().and_then(SessionGroup::shortage);
        if let Some(memory) = &memory {
            tracing::warn!(?memory, "the kernel ended processes of a session");
        }
        memory
    }

    /// The command line that starts `argv` in this session.
    ///
    /// # Errors
    ///
    /// Returns [`Error::ConfigInvalid`] if `argv` names no program.
    pub fn program(&self, argv: &[String]) -> Result<Program> {
        if argv.first().is_none_or(String::is_empty) {
            return Err(crate::invalid("expected a program"));
        }
        let literal = argv.iter().map(OsString::from);
        let Some(helper) = &self.helper else {
            let argv = literal.collect();
            return Ok(Program { argv, report: None });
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
        Ok(Program { argv: line, report })
    }
}

/// A program that is about to run.
#[derive(Debug)]
pub struct Program {
    argv: Vec<OsString>,
    report: Option<NamedTempFile>,
}

impl Program {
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

    /// Tell the end of the program, with `status`, from a start that failed.
    ///
    /// # Errors
    ///
    /// Returns why the program was not started.
    pub fn outcome(&self, status: i32) -> Result<i32> {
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
            start_error(error)
        } else {
            failure("the program could not enter the control group of its session")
        })
    }
}

/// Say what the controller is told about a program that cannot be started.
pub(crate) fn start_error(error: io::Error) -> Error {
    match error.kind() {
        io::ErrorKind::NotFound => failure("program not found"),
        io::ErrorKind::PermissionDenied => failure("program is not executable"),
        _ => error.into(),
    }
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
    let written = report.is_some_and(|file| groups::put(file, &line).is_ok());
    if !written {
        tell(&error);
    }
    ExitCode::from(if error.kind() == io::ErrorKind::NotFound {
        STATUS_NOT_FOUND
    } else {
        STATUS_NOT_STARTED
    })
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
