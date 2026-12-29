//! A Space that a host has as a local copy, because it cannot mount it.

use super::{
    map_space_ipc_error, resolve_runtime_paths, send_local_space_ipc, send_remote_space_ipc, utc,
    AttachHost,
};
use crate::{caller::Kleya, output};
use kleya_core::{Error, ParsedConfig, Result};
use kleya_ipc::spaces_state_dir_beside;
use space_core::{
    limits::IPC_VERSION_V1,
    local_copy::CopyProblem,
    model::{
        LocalCopyRecord, LocalCopyState, LocalCopyStatus, SpaceIpcRequest, SpaceIpcResponse,
        SpaceName, WorkspaceName,
    },
};
use std::{io, time::Duration};
use tokio::time::{sleep, Instant};
use tokio_util::sync::CancellationToken;

/// How often a daemon is asked how far it is.
const POLL: Duration = Duration::from_millis(250);
/// How often the user is told.
const REPORT_GAP: Duration = Duration::from_secs(10);
const _: () = assert!(POLL.as_millis() < REPORT_GAP.as_millis());

const STATUS: SpaceIpcRequest = SpaceIpcRequest::Status {
    ipc_version: IPC_VERSION_V1,
};

/// How the wait for a workspace has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Followed {
    /// Programs can work in it.
    There,
    /// The user does not wait any longer. The daemon goes on.
    Interrupted,
}

/// What one status means for a workspace that is to be copied in.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Wait,
    There,
    Failed(String),
}

fn step(copy: Option<&LocalCopyStatus>, workspace: &WorkspaceName) -> Step {
    use LocalCopyState::{Copying, Ending, Failed, Failing, Kept, Left, Ready};
    let Some(copy) = copy else {
        return Step::Failed("the local copy has ended".into());
    };
    if copy.failed.contains(workspace) {
        let why = copy.last_error.as_deref();
        return Step::Failed(why.unwrap_or("the daemon does not say why").to_owned());
    }
    if copy.copying.contains(workspace) {
        return Step::Wait;
    }
    match copy.state {
        Ready | Failing => Step::There,
        Copying | Failed | Ending | Kept | Left => {
            Step::Failed(format!("the local copy is {}", copy.state))
        }
    }
}

/// A number with a comma after every third digit.
fn grouped(number: u64) -> String {
    let digits = number.to_string();
    let mut text = String::with_capacity(digits.len() * 2);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            text.push(',');
        }
        text.push(digit);
    }
    text
}

/// Bytes in the largest unit of which there is at least one, with one decimal that is cut off.
fn size(bytes: u64) -> String {
    const STEP: u64 = 1_024;
    let mut unit = 1;
    let mut name = "bytes";
    for next in ["KiB", "MiB", "GiB", "TiB"] {
        if bytes / unit < STEP {
            break;
        }
        unit *= STEP;
        name = next;
    }
    if unit == 1 {
        return format!("{bytes} {name}");
    }
    let tenths = (bytes % unit) * 10 / unit;
    format!("{}.{tenths} {name}", bytes / unit)
}

fn progress_line(copy: &LocalCopyStatus, workspace: &WorkspaceName) -> String {
    if let Some(why) = &copy.last_error {
        return format!("workspace '{workspace}' is not copied in yet: {why}");
    }
    format!(
        "copying in workspace '{workspace}': {} of {} files, {} of {}",
        grouped(copy.files),
        grouped(copy.files_total),
        size(copy.bytes),
        size(copy.bytes_total)
    )
}

/// Where to ask for the status of a Space.
#[derive(Clone, Copy)]
pub(super) struct Asked<'a> {
    pub(super) cfg: &'a ParsedConfig,
    pub(super) host: AttachHost<'a>,
    pub(super) space: &'a SpaceName,
    pub(super) cancel: &'a CancellationToken,
}

impl Asked<'_> {
    async fn copy(&self) -> Result<Option<Box<LocalCopyStatus>>> {
        let (space, cancel) = (self.space.as_str(), self.cancel);
        let answer = match self.host {
            AttachHost::Local { .. } => send_local_space_ipc(space, &STATUS).await?,
            AttachHost::Node(binding) => {
                send_remote_space_ipc(self.cfg, binding, space, &STATUS, cancel).await?
            }
        };
        match answer {
            SpaceIpcResponse::Status { copy, .. } => Ok(copy),
            SpaceIpcResponse::Error { code, reason } => {
                Err(map_space_ipc_error(code, space, None, reason))
            }
            _ => Err(Error::Io(io::Error::other("unexpected status reply"))),
        }
    }

    /// Wait until `workspace` is in the local copy, if the host has one, and say how far it is. An
    /// interrupt ends only the wait.
    pub(super) async fn follow(&self, workspace: &WorkspaceName) -> Result<Followed> {
        let mut told_at = Instant::now();
        loop {
            let copy = tokio::select! {
                biased;
                () = self.cancel.cancelled() => return Ok(self.interrupted(workspace)),
                copy = self.copy() => copy?,
            };
            match step(copy.as_deref(), workspace) {
                Step::Wait => {}
                Step::There => {
                    if let Some(copy) = &copy {
                        self.say_what_it_means(copy);
                    }
                    return Ok(Followed::There);
                }
                Step::Failed(why) => {
                    return Err(Error::Io(io::Error::other(format!(
                        "workspace '{workspace}' of space '{}' was not copied in: {why}",
                        self.space
                    ))));
                }
            }
            if let Some(copy) = copy.filter(|_| told_at.elapsed() >= REPORT_GAP) {
                output::hint(progress_line(&copy, workspace));
                told_at = Instant::now();
            }
            tokio::select! {
                () = self.cancel.cancelled() => return Ok(self.interrupted(workspace)),
                () = sleep(POLL) => {}
            }
        }
    }

    /// The same on this host after a command that has succeeded, if the Space is a copy here. If
    /// the daemon does not say it, the record does.
    pub(super) async fn follow_if_copied(&self, workspace: &WorkspaceName) -> Result<Followed> {
        let copy = match self.copy().await {
            Ok(copy) => copy,
            Err(_) if left_copy(self.space)?.is_none() => None,
            Err(err) => return Err(err),
        };
        match copy {
            Some(copy) if copy.state.is_in_use() || copy.failed.contains(workspace) => {
                self.follow(workspace).await
            }
            _ => Ok(Followed::There),
        }
    }

    fn interrupted(&self, workspace: &WorkspaceName) -> Followed {
        let space = self.space;
        let look = match self.host {
            AttachHost::Local { .. } => format!("`{Kleya} space status {space}`"),
            AttachHost::Node(_) => format!("`kleya space status {space}` on that host"),
        };
        output::hint(format_args!(
            "interrupted; workspace '{workspace}' is still being copied in, and {look} says how \
             far it is"
        ));
        Followed::Interrupted
    }

    fn say_what_it_means(&self, copy: &LocalCopyStatus) {
        output::hint(format_args!(
            "space '{}': copied to {}, {} in {} files",
            self.space,
            copy.path,
            size(copy.bytes),
            grouped(copy.files)
        ));
        output::hint(
            "files there are not encrypted; root and whoever has the disk can read them until \
             the Space is unmounted",
        );
    }
}

/// The lines of the status for a copy.
pub(super) fn lines(copy: &LocalCopyStatus) -> Vec<String> {
    let or_dash = |value: Option<String>| value.unwrap_or_else(|| "-".into());
    let names = |names: &std::collections::BTreeSet<WorkspaceName>| {
        let names: Vec<&str> = names.iter().map(WorkspaceName::as_str).collect();
        or_dash((!names.is_empty()).then(|| names.join(",")))
    };
    let mut line = format!(
        "copy path={} state={} copying={} failed={} files={} bytes={} last_pass={} pass_ms={} \
         problems={}",
        copy.path,
        copy.state,
        names(&copy.copying),
        names(&copy.failed),
        copy.files,
        copy.bytes,
        or_dash(copy.last_pass_at.map(utc)),
        or_dash(copy.last_pass_ms.map(|ms| ms.to_string())),
        copy.problem_count
    );
    if let Some(error) = &copy.last_error {
        line.push_str(" last_error=");
        line.push_str(error);
    }
    let problem = |problem: &CopyProblem| {
        format!(
            "copy-problem reason={} path={}",
            problem.reason, problem.path
        )
    };
    let mut lines = vec![line];
    lines.extend(copy.problems.iter().map(problem));
    lines
}

/// Name what a flush has left out because it is no content of the workspace, for example a socket.
/// That the daemon does not answer any more is no reason to fail, because the flush is done.
pub(super) async fn warn_of_left_out(space: &SpaceName, workspace: &WorkspaceName) {
    let answer = send_local_space_ipc(space.as_str(), &STATUS).await;
    let Ok(SpaceIpcResponse::Status {
        copy: Some(copy), ..
    }) = answer
    else {
        return;
    };
    let root = format!("ws/{workspace}/");
    let left_out = copy.problems.iter();
    for problem in left_out.filter(|problem| problem.path.starts_with(&root)) {
        output::hint(format_args!(
            "'{}' is not stored: {}",
            problem.path, problem.reason
        ));
    }
}

/// The record of files that this host has left from a copy, also while no daemon runs.
pub(crate) fn left_copy(space: &SpaceName) -> Result<Option<LocalCopyRecord>> {
    let state_dir = spaces_state_dir_beside(&resolve_runtime_paths()?.runtime_dir)?;
    let record = LocalCopyRecord::read(&LocalCopyRecord::space_dir(&state_dir, space));
    record.map_err(super::map_space_err)
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::local_copy::CopyProblemReason;
    use std::collections::BTreeSet;

    fn status(state: LocalCopyState) -> LocalCopyStatus {
        LocalCopyStatus {
            path: "/home/dev/space/work".into(),
            state,
            copying: BTreeSet::new(),
            failed: BTreeSet::new(),
            files: 48_210,
            bytes: 2_300_000_000,
            files_total: 48_210,
            bytes_total: 2_300_000_000,
            last_pass_at: None,
            last_pass_ms: None,
            problem_count: 0,
            problems: Vec::new(),
            last_error: None,
        }
    }

    fn main() -> WorkspaceName {
        WorkspaceName::new("main").unwrap()
    }

    #[test]
    fn a_workspace_is_there_once_a_copy_in_use_has_it() {
        use LocalCopyState::{Copying, Ending, Failed, Failing, Kept, Left, Ready};
        for state in [Copying, Ready, Failing, Ending, Kept, Left, Failed] {
            let mut copy = status(state);
            let is_there = matches!(state, Ready | Failing);
            assert_eq!(step(Some(&copy), &main()) == Step::There, is_there);
            copy.copying.insert(WorkspaceName::new("other").unwrap());
            assert_eq!(step(Some(&copy), &main()) == Step::There, is_there);
            copy.copying.insert(main());
            assert_eq!(step(Some(&copy), &main()), Step::Wait);
            copy.copying.clear();
            copy.failed.insert(main());
            copy.last_error = Some("no room".into());
            assert_eq!(step(Some(&copy), &main()), Step::Failed("no room".into()));
        }
        assert!(matches!(step(None, &main()), Step::Failed(_)));
    }

    #[test]
    fn numbers_are_shown_with_units() {
        for (number, text) in [
            (0, "0"),
            (999, "999"),
            (1_000, "1,000"),
            (48_210, "48,210"),
            (1_000_000, "1,000,000"),
        ] {
            assert_eq!(grouped(number), text);
        }
        for (bytes, text) in [
            (0, "0 bytes"),
            (1_023, "1023 bytes"),
            (1_024, "1.0 KiB"),
            (1_048_575, "1023.9 KiB"),
            (2_300_000_000, "2.1 GiB"),
            (u64::MAX, "16777215.9 TiB"),
        ] {
            assert_eq!(size(bytes), text);
        }
    }

    #[test]
    fn the_status_has_one_line_for_the_copy_and_one_for_each_problem() {
        let mut copy = status(LocalCopyState::Ready);
        let counts = "files=48210 bytes=2300000000";
        assert_eq!(
            lines(&copy),
            [format!(
                "copy path=/home/dev/space/work state=ready copying=- failed=- {counts} \
                 last_pass=- pass_ms=- problems=0"
            )]
        );
        copy.state = LocalCopyState::Failing;
        copy.copying.insert(main());
        (copy.last_pass_at, copy.last_pass_ms) = (Some(1_760_000_000), Some(12));
        copy.problem_count = 1;
        copy.problems = vec![CopyProblem {
            path: "ws/main/secret".into(),
            reason: CopyProblemReason::Unreadable,
        }];
        copy.last_error = Some("no answer".into());
        assert_eq!(
            lines(&copy),
            [
                format!(
                    "copy path=/home/dev/space/work state=failing copying=main failed=- {counts} \
                     last_pass=2025-10-09T08:53:20Z pass_ms=12 problems=1 last_error=no answer"
                ),
                "copy-problem reason=unreadable path=ws/main/secret".to_owned()
            ]
        );
    }

    #[test]
    fn progress_says_how_much_is_there_or_why_not() {
        let mut copy = status(LocalCopyState::Copying);
        (copy.files, copy.bytes) = (1_200, 1_024);
        assert_eq!(
            progress_line(&copy, &main()),
            "copying in workspace 'main': 1,200 of 48,210 files, 1.0 KiB of 2.1 GiB"
        );
        copy.last_error = Some("no route".into());
        let line = progress_line(&copy, &main());
        assert_eq!(line, "workspace 'main' is not copied in yet: no route");
    }
}
