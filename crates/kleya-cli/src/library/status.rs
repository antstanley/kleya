//! What a Node says about its Library: whether that can be true, and what it means here.

use crate::{caller::Kleya, creds::utc_minutes, exit_code, launch_rest::operand, output};
use kleya_core::{
    limits::REMOTE_REASON_CHARS_MAX, util::shell_word, Blake3Digest, Error, LibraryName, Result,
};
use node_core::library::{
    Library, LibraryCause, LibraryItemState, LibraryOutcome, LibraryReport, LibraryServerName,
    LibraryVariable,
};
use serde::Serialize;
use std::path::Path;

/// Something is left to do.
pub(super) const INCOMPLETE: i32 = 1;
/// The request was refused, or is not valid.
pub(super) const REFUSED: i32 = 2;
/// A Node did not answer, or could not do what it was asked.
pub(super) const FAILED: i32 = 74;

/// How the Library of a Node compares with the one on this machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum State {
    Current,
    Outdated,
    Drifted,
    Unknown,
    None,
    Unreachable,
}

impl State {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Current => "current",
            Self::Outdated => "outdated",
            Self::Drifted => "drifted",
            Self::Unknown => "unknown",
            Self::None => "none",
            Self::Unreachable => "unreachable",
        }
    }
}

/// What an item of `--json` describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Place {
    Machine,
    Project,
    Node,
}

/// Where a Library is.
#[derive(Debug, Clone, Copy)]
pub(super) enum At<'a> {
    /// On this machine, with its home directory.
    Machine(&'a Path),
    /// In the project with this root.
    Project(&'a Path),
    /// On the Node with this handle.
    Node(&'a str),
}

/// This machine, a project or one Node in the JSON of `kleya library use`, `attach`, `detach` and
/// `status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct LibraryNodeStatus {
    pub place: Place,
    /// The handle of a Node.
    pub node: Option<String>,
    /// The home directory of this machine, or the root of a project.
    pub path: Option<String>,
    /// None for a change that was not made.
    pub state: Option<State>,
    pub report: Option<LibraryReport>,
    /// Why there is no report.
    pub reason: Option<String>,
}

/// What a Node was asked, as far as its answer depends on it.
#[derive(Debug, Clone, Copy)]
pub(super) enum Asked<'a> {
    Attach { library: &'a Library, dry_run: bool },
    Detach { dry_run: bool },
    Status,
}

impl Asked<'_> {
    /// Whether `report` can be the answer. A Node can say anything, and what it says is shown as
    /// the result of the command.
    pub fn is_answered_by(self, report: &LibraryReport) -> bool {
        let dry_run = match self {
            Self::Status => return report.outcome == LibraryOutcome::Status,
            Self::Attach { dry_run, .. } | Self::Detach { dry_run } => dry_run,
        };
        let has_problem = report.items.iter().any(|item| {
            use LibraryItemState::{Conflict, Missing, Modified};
            matches!(item.state, Conflict | Modified | Missing)
        });
        match report.outcome {
            LibraryOutcome::Status => false,
            LibraryOutcome::Refused => has_problem,
            _ if has_problem => false,
            LibraryOutcome::Planned => dry_run,
            LibraryOutcome::Unchanged | LibraryOutcome::Changed if dry_run => false,
            LibraryOutcome::Unchanged if report.items_total > 0 => false,
            LibraryOutcome::Unchanged | LibraryOutcome::Changed => match self {
                Self::Attach { library, .. } => is_in_force(library, report),
                _ => report.digest.is_none() && !is_incomplete(report),
            },
        }
    }
}

/// Whether `report` says that `library` is attached, and names only what it has.
fn is_in_force(library: &Library, report: &LibraryReport) -> bool {
    let index = library.index();
    let has_server = |name: &LibraryServerName| index.servers.contains_key(name);
    let has_variable = |variable: &LibraryVariable| {
        index.servers.iter().any(|(name, entry)| {
            let credentials = entry.server.credentials(name).unwrap_or_default();
            credentials.iter().any(|one| one.variable == *variable)
        })
    };
    report.name.as_ref() == Some(&index.name)
        && report.digest.as_ref() == Some(library.digest())
        && report.missing_commands.iter().all(has_server)
        && report.credentials_needed.iter().all(has_variable)
}

/// The Library that the operator compares a Node with.
#[derive(Debug, Clone, Copy)]
pub(super) enum Here<'a> {
    /// The one with this name and digest.
    Is(&'a LibraryName, &'a Blake3Digest),
    /// None that can be read.
    Unknown,
}

/// The first state that applies.
pub(super) fn state_of(report: &LibraryReport, here: Here<'_>) -> State {
    let Some(digest) = &report.digest else {
        return State::None;
    };
    if report.items_total > 0 {
        return State::Drifted;
    }
    let is_other = match here {
        Here::Is(name, here) => report.name.as_ref() != Some(name) || digest != here,
        Here::Unknown => false,
    };
    if report.stale || is_other {
        return State::Outdated;
    }
    match here {
        Here::Is(..) => State::Current,
        Here::Unknown => State::Unknown,
    }
}

impl LibraryNodeStatus {
    fn new(
        at: At<'_>,
        state: Option<State>,
        report: std::result::Result<LibraryReport, &Error>,
    ) -> Self {
        let (place, node, path) = match at {
            At::Machine(home) => (Place::Machine, None, Some(home.display().to_string())),
            At::Project(root) => (Place::Project, None, Some(root.display().to_string())),
            At::Node(handle) => (Place::Node, Some(handle.to_owned()), None),
        };
        let reason = report.as_ref().err().map(|error| reason(error));
        Self {
            place,
            node,
            path,
            state,
            report: report.ok(),
            reason,
        }
    }

    /// A place whose Library was changed, or was asked what would change.
    pub fn changed(at: At<'_>, report: LibraryReport) -> Self {
        let state = match (report.outcome, &report.digest) {
            (LibraryOutcome::Changed | LibraryOutcome::Unchanged, None) => Some(State::None),
            (LibraryOutcome::Changed | LibraryOutcome::Unchanged, Some(_)) => Some(State::Current),
            _ => None,
        };
        Self::new(at, state, Ok(report))
    }

    pub fn reported(at: At<'_>, report: LibraryReport, here: Here<'_>) -> Self {
        Self::new(at, Some(state_of(&report, here)), Ok(report))
    }

    /// A place that gave no report, with the state that this means for the command.
    pub fn failed(at: At<'_>, state: Option<State>, error: &Error) -> Self {
        Self::new(at, state, Err(error))
    }

    /// Its name in the first column. No handle has a space or a slash.
    fn name(&self) -> &str {
        let name = match self.place {
            Place::Machine => None,
            Place::Project => self.path.as_deref(),
            Place::Node => self.node.as_deref(),
        };
        name.unwrap_or("this machine")
    }

    /// Why an item is in conflict, in words for its place.
    fn cause(&self, cause: LibraryCause) -> &'static str {
        match (self.place, cause) {
            (Place::Machine, LibraryCause::Path) => {
                "leads through a symlink, is no regular file, has a second hard link or cannot be \
                 written"
            }
            (Place::Machine, LibraryCause::Machine) => {
                "moves the files of a harness to where Kleya cannot follow"
            }
            (Place::Project, LibraryCause::Path) => {
                "leads through a symlink, is no regular file or cannot be written"
            }
            (Place::Project, LibraryCause::Size) => "is too large for Kleya to add lines to it",
            _ => cause.reason(),
        }
    }

    /// The exit code after a change of this Node.
    pub fn code_of_change(&self) -> i32 {
        let Some(report) = &self.report else {
            return FAILED;
        };
        match report.outcome {
            LibraryOutcome::Refused => REFUSED,
            LibraryOutcome::Planned => 0,
            _ if is_incomplete(report) => INCOMPLETE,
            _ => 0,
        }
    }

    /// The exit code after a look at this place, which the operator may have named.
    pub fn code_of_status(&self, is_named: bool) -> i32 {
        match (self.state, &self.report) {
            (_, None) | (Some(State::Unreachable), _) => FAILED,
            (Some(State::Current), Some(report)) if !is_incomplete(report) => 0,
            (Some(State::None), _) if !is_named => 0,
            _ => INCOMPLETE,
        }
    }

    /// Print the Node as rows, the first of which begins with `what`.
    fn print(&self, what: &str) -> Result<()> {
        let node = &self.name();
        let Some(report) = &self.report else {
            let reason = self.reason.as_deref().unwrap_or_default();
            return output::row(&[node, &what, &reason]);
        };
        match (&report.name, &report.digest) {
            (Some(name), Some(digest)) => output::row(&[node, &what, name, digest])?,
            _ => output::row(&[node, &what])?,
        }
        for item in &report.items {
            let state = item_state(item.state);
            match item.cause {
                Some(cause) => output::row(&[node, &state, &item.item, &self.cause(cause)])?,
                None => output::row(&[node, &state, &item.item])?,
            }
        }
        if let Some(count) = left_out(report) {
            output::row(&[node, &"more", &format!("{count} more items")])?;
        }
        for server in &report.missing_commands {
            output::row(&[node, &"missing-command", server])?;
        }
        for variable in &report.credentials_needed {
            output::row(&[node, &"missing-credential", variable])?;
        }
        if let Some(expire) = report.credentials_expire {
            output::row(&[node, &"credentials-until", &utc_minutes(expire)])?;
        }
        Ok(())
    }

    pub fn print_status(&self) -> Result<()> {
        self.print(self.state.map_or("failed", State::as_str))
    }

    pub fn print_change(&self) -> Result<()> {
        self.print(
            self.report
                .as_ref()
                .map_or("failed", |report| match report.outcome {
                    LibraryOutcome::Status => "status",
                    LibraryOutcome::Planned => "planned",
                    LibraryOutcome::Unchanged => "unchanged",
                    LibraryOutcome::Changed => "changed",
                    LibraryOutcome::Refused => "refused",
                }),
        )
    }

    /// Say on stderr what a launch, whose stdout is for scripts, has to tell about the Library.
    pub fn tell_at_launch(&self, library: &str) {
        let Some(report) = &self.report else {
            return;
        };
        if report.outcome == LibraryOutcome::Refused {
            for item in &report.items {
                let state = item_state(item.state);
                let cause = item.cause.map(|cause| format!(": {}", cause.reason()));
                let cause = cause.unwrap_or_default();
                output::hint(format_args!("  {state}: {}{cause}", item.item));
            }
            if let Some(count) = left_out(report) {
                output::hint(format_args!("  {count} more items"));
            }
        }
        for server in &report.missing_commands {
            output::hint(format_args!(
                "the command of the server '{server}' is not on the Node, so no harness can start \
                 it"
            ));
        }
        self.advise(Some(library));
    }

    /// Warn on stderr of configuration files that are in place, but that a harness ignores.
    pub fn warn_of_loose_files(&self) {
        let files = self.report.iter().flat_map(|report| &report.loose_files);
        for file in files {
            let file = match (self.place, &self.path) {
                (Place::Project, Some(root)) => format!("{root}/{file}"),
                _ if file.starts_with('/') => file.clone(),
                _ => format!("~/{file}"),
            };
            let place = self.node.as_ref();
            let place = place.map_or_default(|node| format!(" on node '{node}'"));
            output::hint(format_args!(
                "warning: {file}{place} has a comment, a trailing comma or a byte order \
                 mark, so Kiro CLI ignores all of it with its engine V2, which it uses for \
                 --no-interactive, and starts none of the servers in it. Remove them from the \
                 file, or run Kiro with --v3"
            ));
        }
    }

    /// Say on stderr what the operator, who calls the Library `library`, can do about this Node.
    pub fn advise(&self, library: Option<&str>) {
        let Some(report) = &self.report else {
            return;
        };
        self.warn_of_loose_files();
        let node = self.name();
        let has = |state| report.items.iter().any(|item| item.state == state);
        if report.outcome == LibraryOutcome::Refused {
            output::hint(format_args!("nothing was changed on node '{node}'"));
            if has(LibraryItemState::Conflict) {
                output::hint("  Kleya never replaces what it did not write: resolve each conflict");
            }
            if has(LibraryItemState::Modified) || has(LibraryItemState::Missing) {
                output::hint("  --force gives up what was modified or is missing on the Node");
            }
        }
        let advice = library.and_then(|library| advice_on_credentials(report, node, library));
        if let Some(advice) = advice {
            output::hint(advice);
        }
    }
}

/// What gives the servers of `library` on `node` their credentials. None if they need none, or the
/// Library is not attached.
fn advice_on_credentials(report: &LibraryReport, node: &str, library: &str) -> Option<String> {
    let when = match report.outcome {
        LibraryOutcome::Planned => "once the Library is attached",
        LibraryOutcome::Changed | LibraryOutcome::Unchanged => "to send them",
        LibraryOutcome::Refused | LibraryOutcome::Status => return None,
    };
    let count = report.credentials_needed.len();
    let credentials = if count == 1 {
        "credential"
    } else {
        "credentials"
    };
    (count > 0).then(|| {
        format!(
            "servers of node '{node}' start without {count} {credentials}; {when}, run: {Kleya} \
             library creds sync {} --node {}",
            operand(library),
            shell_word(node)
        )
    })
}

/// How many items the report counts but does not name.
fn left_out(report: &LibraryReport) -> Option<u64> {
    let shown = u64::try_from(report.items.len()).unwrap_or(u64::MAX);
    let count = report.items_total.saturating_sub(shown);
    (count > 0).then_some(count)
}

const fn item_state(state: LibraryItemState) -> &'static str {
    match state {
        LibraryItemState::Create => "create",
        LibraryItemState::Update => "update",
        LibraryItemState::Remove => "remove",
        LibraryItemState::Modified => "modified",
        LibraryItemState::Missing => "missing",
        LibraryItemState::Conflict => "conflict",
    }
}

fn is_incomplete(report: &LibraryReport) -> bool {
    !report.missing_commands.is_empty() || !report.credentials_needed.is_empty()
}

/// The exit code of the command: the first of these that occurred.
pub(super) fn combined(codes: &[i32]) -> i32 {
    let mut order = [FAILED, REFUSED, INCOMPLETE].into_iter();
    order.find(|code| codes.contains(code)).unwrap_or(0)
}

/// The exit code for a Node that gave no report.
pub(super) fn code_of_error(error: &Error) -> i32 {
    if exit_code::code_for(error) == REFUSED {
        REFUSED
    } else {
        FAILED
    }
}

/// The text of an error within the bounds of `RemoteReason`.
fn reason(error: &Error) -> String {
    let text = error.to_string();
    let visible = text.chars().filter(|c| !c.is_control());
    visible.take(REMOTE_REASON_CHARS_MAX).collect()
}

#[cfg(test)]
mod tests;
