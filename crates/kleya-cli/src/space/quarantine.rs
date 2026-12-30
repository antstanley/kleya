//! `kleya space quarantine`: edits that a host made to a workspace that another one had taken.

use super::{
    access::INTERRUPTED,
    confirm_on_terminal, map_space_ipc_error, parse_space_name, parse_ws_name,
    place::{self, OLDER_REASON},
    refused, send_local_space_ipc, status, utc,
};
use crate::{
    caller::Kleya,
    clap_args::SpaceQuarantineCommand,
    envelope::{print_json_data, print_json_list},
    output,
};
use kleya_core::{Error, Result};
use space_core::{
    limits::{IPC_VERSION_V1, STORE_MOVE_PROGRESS_SECONDS},
    model::{
        Blake3Digest, QuarantineContent, QuarantineId, QuarantineInfo, QuarantineName,
        RefusedQuarantine, RestoreOutcome, RestoreReport, RestoreState, RestoredFile,
        SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse, SpaceName, UnpublishedArea,
        WorkspaceName,
    },
};
use std::{
    convert::Infallible,
    io,
    time::{Duration, Instant},
};
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;

/// Fewest characters that name a host. That many are in the names of conflict copies.
const HOST_CHARS_MIN: usize = 8;

/// Longest time without a line about a running restore. That of a move of the store.
const PROGRESS: Duration = Duration::from_secs(STORE_MOVE_PROGRESS_SECONDS);

/// How often the daemon is asked how far a restore is. A short one says nothing.
const PROGRESS_POLL: Duration = Duration::from_secs(1);
const _: () = assert!(PROGRESS_POLL.as_millis() < PROGRESS.as_millis());

pub(super) async fn run(action: SpaceQuarantineCommand, cancel: &CancellationToken) -> Result<i32> {
    match action {
        SpaceQuarantineCommand::List { name, json } => {
            let space = parse_space_name(&name)?;
            let Some(found) = list(&space, None, cancel).await? else {
                return Ok(INTERRUPTED);
            };
            show(&found, json)?;
            Ok(0)
        }
        SpaceQuarantineCommand::Restore {
            name,
            quarantine,
            host,
            ws,
            dry_run,
            json,
        } => {
            let space = parse_space_name(&name)?;
            let workspace = ws.as_deref().map(parse_ws_name).transpose()?;
            let restore = Restore {
                workspace: workspace.unwrap_or_else(|| quarantine.workspace.clone()),
                space,
                dry_run,
                json,
            };
            restore.run(&quarantine, host.as_deref(), cancel).await
        }
        SpaceQuarantineCommand::Delete {
            name,
            quarantine,
            host,
            yes,
            discard_commits,
        } => {
            let deletion = Deletion {
                space: parse_space_name(&name)?,
                yes,
                discard_commits,
            };
            deletion.run(&quarantine, host.as_deref(), cancel).await
        }
    }
}

/// Whether a host says that it has quarantines that are not restored.
pub(crate) fn has_unrestored(status: &SpaceIpcResponse) -> bool {
    Unrestored::of(status).is_some()
}

/// What a host says of its own quarantines that are not restored.
#[derive(Debug, Default)]
pub(super) struct Unrestored {
    names: Vec<QuarantineName>,
    /// How many there are. `None` if there is something, and the daemon is of an earlier version,
    /// which cannot say what.
    count: Option<u64>,
    held: Vec<WorkspaceName>,
    /// Whether the host has the Space as a local copy, into which nothing is restored.
    is_copy: bool,
}

impl Unrestored {
    /// `None` if there is nothing to say.
    pub(super) fn of(status: &SpaceIpcResponse) -> Option<Self> {
        let SpaceIpcResponse::Status {
            leased_workspaces: held,
            durability,
            quarantines,
            copy,
            ..
        } = status
        else {
            return None;
        };
        let held = held.clone();
        let is_copy = copy.as_ref().is_some_and(|copy| copy.state.is_in_use());
        if let Some(all) = quarantines {
            return (all.count > 0).then(|| Self {
                names: all.names.clone(),
                count: Some(all.count),
                held,
                is_copy,
            });
        }
        let areas = &durability.as_ref()?.unpublished_areas;
        let has_any = areas.contains(&UnpublishedArea::Quarantine);
        has_any.then(|| Self {
            held,
            is_copy,
            ..Self::default()
        })
    }

    /// Say that the edits are not in their workspace, and how to get them there. `node` is the
    /// one that has them, if that is not this host.
    pub(super) fn hint(&self, space: &SpaceName, node: Option<&str>) {
        for line in self.lines(space, node) {
            output::hint(line);
        }
    }

    fn lines(&self, space: &SpaceName, node: Option<&str>) -> Vec<String> {
        // The options of this host mean nothing on a Node.
        let kleya = node.map_or_else(|| Kleya.to_string(), |_| "kleya".to_owned());
        let list = format!("`{kleya} space quarantine list {space}`");
        let restore = format!("{kleya} space quarantine restore {space}");
        let (on, there) = match node {
            Some(node) => (format!(" on node '{node}'"), " there"),
            None => (String::new(), ""),
        };
        let Some(count) = self.count else {
            return vec![format!(
                "space '{space}'{on} has edits in quarantine, in ws/.quarantine/ and not in their \
                 workspace. {list}{there} shows them, and `{restore} <QUARANTINE>`{there} brings \
                 them back"
            )];
        };
        let named: Vec<String> = self.names.iter().map(|name| format!("'{name}'")).collect();
        let others = count.saturating_sub(u64::try_from(named.len()).unwrap_or(u64::MAX));
        let others = match others {
            0 => String::new(),
            _ => format!(" and {others} more"),
        };
        let first = format!(
            "space '{space}'{on} has edits in quarantine that are not restored: {}{others}. They \
             are in ws/.quarantine/, and not in their workspace. {list}{there} shows them",
            named.join(", ")
        );
        if self.is_copy {
            let elsewhere = format!(
                "a local copy cannot take them back; run `kleya space quarantine list {space}` \
                 and `kleya space quarantine restore {space} <QUARANTINE> --host <ID>` on a host \
                 that mounts the Space"
            );
            return vec![first, elsewhere];
        }
        let ways = self.names.iter().map(|name| {
            let workspace = &name.workspace;
            let before = match node {
                _ if self.held.contains(workspace) => String::new(),
                Some(node) => format!("attach '{workspace}' to node '{node}', then "),
                None => format!("`{Kleya} space ws attach {space} {workspace}`, then "),
            };
            format!("to bring '{name}' back: {before}`{restore} {name}`{there}")
        });
        std::iter::once(first).chain(ways).collect()
    }
}

/// What the daemon knows.
#[derive(Default)]
struct Found {
    quarantines: Vec<QuarantineInfo>,
    refused: Vec<RefusedQuarantine>,
    refused_count: u64,
}

fn unexpected(what: &str) -> Error {
    Error::Io(io::Error::other(format!("unexpected answer to {what}")))
}

/// Ask for all quarantines, or for those with one name. `None` means that an interrupt came first.
async fn list(
    space: &SpaceName,
    name: Option<&QuarantineName>,
    cancel: &CancellationToken,
) -> Result<Option<Found>> {
    let mut found = Found::default();
    loop {
        let after: Option<QuarantineId> = found.quarantines.last().map(|last| last.id.clone());
        let request = SpaceIpcRequest::ListQuarantines {
            ipc_version: IPC_VERSION_V1,
            name: name.cloned(),
            after: after.clone(),
        };
        let answer = tokio::select! {
            answer = send_local_space_ipc(space.as_str(), &request) => answer?,
            () = cancel.cancelled() => return Ok(None),
        };
        let (quarantines, more) = match answer {
            SpaceIpcResponse::Quarantines {
                quarantines,
                more,
                refused,
                refused_count,
            } => {
                (found.refused, found.refused_count) = (refused, refused_count);
                (quarantines, more)
            }
            SpaceIpcResponse::Error { code, reason } => {
                return Err(map_space_ipc_error(code, space.as_str(), None, reason));
            }
            _ => return Err(unexpected("a listing")),
        };
        // Or this would never end.
        let goes_on = quarantines
            .first()
            .is_none_or(|first| Some(&first.id) > after.as_ref());
        if !goes_on {
            return Err(unexpected("a listing"));
        }
        found.quarantines.extend(quarantines);
        if !more {
            return Ok(Some(found));
        }
    }
}

/// Print one row for each quarantine, and on stderr what is wrong with them.
fn show(found: &Found, json: bool) -> Result<()> {
    if json {
        let items: Vec<serde_json::Value> = found.quarantines.iter().map(as_json).collect();
        print_json_list(&items)?;
    } else {
        for one in &found.quarantines {
            let created = one.stored.as_ref().map(|stored| utc(stored.created_at));
            output::row(&[
                &one.id.name,
                &host_of(one),
                &or_dash(created),
                &format_args!("files={}", or_dash(one.files)),
                &format_args!("edited={}", or_dash(one.edited)),
                &format_args!("bytes={}", or_dash(one.bytes)),
                &place_of(one),
                &name_of(one.content),
            ])?;
        }
    }
    for one in &found.quarantines {
        if let Some(problem) = &one.problem {
            output::hint(format_args!("quarantine {}: {problem}", one.id));
        }
    }
    hint_refused(found);
    Ok(())
}

fn hint_refused(found: &Found) {
    for refused in &found.refused {
        output::hint(format_args!(
            "the record {} cannot be accepted, so its quarantine is not listed: {}",
            refused.key, refused.reason
        ));
    }
    let listed = u64::try_from(found.refused.len()).unwrap_or(u64::MAX);
    let others = found.refused_count.saturating_sub(listed);
    if others > 0 {
        output::hint(format_args!("{others} more records cannot be accepted"));
    }
}

fn or_dash(value: Option<impl ToString>) -> String {
    value.map_or_else(|| "-".to_owned(), |value| value.to_string())
}

/// The host as a user names it.
fn host_of(one: &QuarantineInfo) -> String {
    if one.is_own {
        "this-host".to_owned()
    } else {
        one.id.host.short_hex()
    }
}

const fn place_of(one: &QuarantineInfo) -> &'static str {
    match (one.is_local, one.stored.is_some()) {
        (true, true) => "here+bucket",
        (true, false) => "here",
        (false, _) => "bucket",
    }
}

const fn name_of(content: QuarantineContent) -> &'static str {
    match content {
        QuarantineContent::Complete => "complete",
        QuarantineContent::Edits => "edits",
        QuarantineContent::Incomplete => "incomplete",
        QuarantineContent::Unknown => "unknown",
    }
}

fn as_json(one: &QuarantineInfo) -> serde_json::Value {
    serde_json::json!({
        "quarantine": one.id.name,
        "workspace": one.id.name.workspace,
        "epoch": one.id.name.epoch,
        "host": one.id.host,
        "this_host": one.is_own,
        "local": one.is_local,
        "stored": one.stored,
        "files": one.files,
        "bytes": one.bytes,
        "edited": one.edited,
        "has_commits": one.has_contribution,
        "content": one.content,
        "problem": one.problem,
    })
}

/// Check what a user gives for a host, and return it as the beginning of an ID.
fn host_prefix(host: &str) -> Result<String> {
    let host = host.to_ascii_lowercase();
    let is_hex = host.chars().all(|c| c.is_ascii_hexdigit());
    if is_hex && host.len() >= HOST_CHARS_MIN {
        return Ok(host);
    }
    Err(Error::ConfigInvalid {
        reason: format!(
            "'{host}' does not name a host; give {HOST_CHARS_MIN} or more characters of its ID, \
             as `{Kleya} space quarantine list` shows them"
        ),
    })
}

/// Find the quarantine that is meant among those of one name.
///
/// That of another host is never deleted without being told so. Restoring changes no quarantine,
/// so the only one there is will do.
fn select<'a>(
    space: &SpaceName,
    name: &QuarantineName,
    found: &'a Found,
    host: Option<&str>,
    may_be_foreign: bool,
) -> Result<&'a QuarantineInfo> {
    let all = found.quarantines.iter().filter(|one| one.id.name == *name);
    let all: Vec<&QuarantineInfo> = all.collect();
    let prefix = host.map(host_prefix).transpose()?;
    let meant: Vec<&QuarantineInfo> = match &prefix {
        Some(prefix) => {
            let is_meant = |one: &&&QuarantineInfo| one.id.host.to_hex().starts_with(prefix);
            all.iter().filter(is_meant).copied().collect()
        }
        None => match all.iter().find(|one| one.is_own) {
            Some(own) => vec![*own],
            None if may_be_foreign => all.clone(),
            None => Vec::new(),
        },
    };
    if let [one] = meant.as_slice() {
        return Ok(*one);
    }
    let candidates = if meant.is_empty() { &all } else { &meant };
    if candidates.is_empty() {
        return Err(Error::InstanceNotFound {
            name: format!("quarantine '{name}'"),
            region: format!("space:{space}"),
        });
    }
    let hosts: Vec<String> = candidates.iter().map(|one| one.id.host.to_hex()).collect();
    Err(Error::ConfigInvalid {
        reason: format!(
            "say with --host which quarantine '{name}' is meant; it is there of: {}",
            hosts.join(", ")
        ),
    })
}

/// Look for one quarantine. `None` means that an interrupt came first.
async fn find(
    space: &SpaceName,
    name: &QuarantineName,
    host: Option<&str>,
    may_be_foreign: bool,
    cancel: &CancellationToken,
) -> Result<Option<QuarantineInfo>> {
    // Before anything is asked for.
    host.map(host_prefix).transpose()?;
    let Some(found) = list(space, Some(name), cancel).await? else {
        return Ok(None);
    };
    let selected = select(space, name, &found, host, may_be_foreign);
    if selected.is_err() {
        // It may be one of these.
        hint_refused(&found);
    }
    selected.map(|one| Some(one.clone()))
}

/// Decides which of the answers about a running restore the user sees, and when.
struct Reporter {
    /// The quarantine and the workspace, for the first line.
    what: String,
    last_state: RestoreState,
    /// When that state began, as far as the answers show.
    state_since: Instant,
    last_line: Instant,
}

impl Reporter {
    fn new(id: &QuarantineId, workspace: &WorkspaceName, now: Instant) -> Self {
        Self {
            what: format!("quarantine {id} to workspace '{workspace}'"),
            last_state: RestoreState::Reading,
            state_since: now,
            last_line: now,
        }
    }

    /// The line for an answer at `now`, if there is something new or the last one is old.
    fn line(
        &mut self,
        state: RestoreState,
        (done, total): (u64, u64),
        now: Instant,
    ) -> Option<String> {
        let is_new = std::mem::replace(&mut self.last_state, state) != state;
        if !is_new && now.saturating_duration_since(self.last_line) < PROGRESS {
            return None;
        }
        if is_new {
            self.state_since = now;
        }
        self.last_line = now;
        Some(match state {
            RestoreState::Reading => "looking for what the workspace needs".into(),
            RestoreState::Copying if is_new => {
                format!("copying {} of {}", place::size(total), self.what)
            }
            RestoreState::Copying => format!("copied {}", place::part(done, total)),
            RestoreState::Storing if is_new => "storing the workspace in the bucket".into(),
            RestoreState::Storing => {
                let seconds = now.saturating_duration_since(self.state_since).as_secs();
                format!("still storing the workspace, for {seconds} s")
            }
        })
    }
}

struct Restore {
    space: SpaceName,
    workspace: WorkspaceName,
    dry_run: bool,
    json: bool,
}

impl Restore {
    async fn run(
        &self,
        name: &QuarantineName,
        host: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<i32> {
        let Some(one) = find(&self.space, name, host, true, cancel).await? else {
            return Ok(INTERRUPTED);
        };
        let Some(stored) = &one.stored else {
            return Err(Error::ConfigInvalid {
                reason: format!(
                    "the bucket has no record of quarantine {}, so nothing says which of its files \
                     were edited; copy what you need from ws/.quarantine/{name}/",
                    one.id
                ),
            });
        };
        let request = self.request(&one.id, stored.snapshot);
        let answer = tokio::select! {
            biased;
            answer = send_local_space_ipc(self.space.as_str(), &request) => answer?,
            never = self.follow(&one.id) => match never {},
            () = cancel.cancelled() => {
                output::hint("interrupted; the daemon can still finish the restore");
                return Ok(INTERRUPTED);
            }
        };
        match answer {
            SpaceIpcResponse::QuarantineRestored { report } => {
                let shown = self.show(&one.id, &report);
                if let Some(status) = status::after_command(&self.space, cancel).await {
                    refused::hint_others(&self.space, &self.workspace, &status);
                }
                shown
            }
            SpaceIpcResponse::Error { code, reason } => {
                let workspace = Some(self.workspace.as_str());
                Err(map_space_ipc_error(
                    code,
                    self.space.as_str(),
                    workspace,
                    reason,
                ))
            }
            _ => Err(unexpected("a restore")),
        }
    }

    /// Say now and then how far the restore is. Its own answer ends that.
    async fn follow(&self, id: &QuarantineId) -> Infallible {
        let request = SpaceIpcRequest::RestoreProgress {
            ipc_version: IPC_VERSION_V1,
            id: id.clone(),
            workspace: self.workspace.clone(),
        };
        let mut reporter = Reporter::new(id, &self.workspace, Instant::now());
        loop {
            sleep(PROGRESS_POLL).await;
            // A request that fails says nothing about the restore, whose own answer will.
            match send_local_space_ipc(self.space.as_str(), &request).await {
                Ok(SpaceIpcResponse::RestoreProgress {
                    state,
                    done_bytes,
                    total_bytes,
                }) => {
                    let line = reporter.line(state, (done_bytes, total_bytes), Instant::now());
                    line.into_iter().for_each(output::hint);
                }
                Ok(SpaceIpcResponse::Error { code, reason })
                    if code == SpaceIpcErrorCode::Invalid && reason.starts_with(OLDER_REASON) =>
                {
                    // A daemon of an earlier version cannot say it.
                    break;
                }
                _ => {}
            }
        }
        std::future::pending().await
    }

    fn request(&self, id: &QuarantineId, snapshot: Blake3Digest) -> SpaceIpcRequest {
        SpaceIpcRequest::RestoreQuarantine {
            ipc_version: IPC_VERSION_V1,
            id: id.clone(),
            snapshot,
            workspace: self.workspace.clone(),
            dry_run: self.dry_run,
        }
    }

    /// Print what has become of each file, and fail if something is not where it is safe.
    fn show(&self, id: &QuarantineId, report: &RestoreReport) -> Result<i32> {
        if self.json {
            print_json_data(&self.as_json(id, report))?;
        } else {
            for file in &report.files {
                match &file.result {
                    RestoreOutcome::Beside { copy } => {
                        output::row(&[&outcome(file), &file.path, copy])?;
                    }
                    _ => output::row(&[&outcome(file), &file.path])?,
                }
            }
            output::line(self.summary(id, report))?;
        }
        self.hint(report);
        self.check(id, report)?;
        Ok(0)
    }

    fn summary(&self, id: &QuarantineId, report: &RestoreReport) -> String {
        let verb = if self.dry_run {
            "would restore"
        } else {
            "restored"
        };
        format!(
            "{verb} quarantine {id} to workspace '{}': {} written, {} beside another version, {} \
             unchanged, {} deleted there and kept here, {} missing",
            self.workspace,
            report.written,
            report.beside,
            report.unchanged,
            report.kept,
            report.missing
        )
    }

    fn hint(&self, report: &RestoreReport) {
        let listed = u64::try_from(report.files.len()).unwrap_or(u64::MAX);
        let others = report.total().saturating_sub(listed);
        if others > 0 {
            output::hint(format_args!("{others} more files are not listed"));
        }
        if !report.knows_base {
            output::hint(
                "it is not known which files were edited, because the snapshot from which the \
                 host started is gone; every file that differs counts as edited",
            );
        }
        if let Some(commits) = &report.commits {
            let (refs, verb) = (&commits.refs, if self.dry_run { "would be" } else { "are" });
            match &commits.problem {
                None => output::hint(format_args!(
                    "its commits and branches {verb} in repo/ below {refs}"
                )),
                Some(problem) => output::hint(format_args!(
                    "its commits and branches are not all in repo/ below {refs}: {problem}"
                )),
            }
        }
    }

    fn check(&self, id: &QuarantineId, report: &RestoreReport) -> Result<()> {
        let (space, workspace) = (&self.space, &self.workspace);
        if let Some(reason) = &report.not_stored {
            return Err(Error::Io(io::Error::other(format!(
                "the restored files are on this host only: {reason}; keep quarantine {id} until \
                 `{Kleya} space ws flush {space} {workspace}` succeeds"
            ))));
        }
        if report.missing > 0 && !self.dry_run {
            return Err(Error::Io(io::Error::other(format!(
                "the content of {} files of quarantine {id} was not found in the bucket or on a \
                 host that is online; the others are restored",
                report.missing
            ))));
        }
        let problem = report.commits.as_ref().and_then(|of| of.problem.as_ref());
        if let Some(problem) = problem.filter(|_| !self.dry_run) {
            return Err(Error::Io(io::Error::other(format!(
                "the files are restored, but not all commits, branches and artifacts of \
                 quarantine {id} are shown: {problem}; keep it until a restore shows them"
            ))));
        }
        Ok(())
    }

    fn as_json(&self, id: &QuarantineId, report: &RestoreReport) -> serde_json::Value {
        let file = |file: &RestoredFile| {
            let copy = match &file.result {
                RestoreOutcome::Beside { copy } => Some(copy),
                _ => None,
            };
            serde_json::json!({ "path": file.path, "outcome": outcome(file), "copy": copy })
        };
        serde_json::json!({
            "quarantine": id.name,
            "host": id.host,
            "workspace": self.workspace,
            "dry_run": self.dry_run,
            "written": report.written,
            "beside": report.beside,
            "unchanged": report.unchanged,
            "kept": report.kept,
            "missing": report.missing,
            "files": report.files.iter().map(file).collect::<Vec<_>>(),
            "knows_base": report.knows_base,
            "snapshot": report.snapshot,
            "not_stored": report.not_stored,
            "commits": report.commits,
        })
    }
}

const fn outcome(file: &RestoredFile) -> &'static str {
    match file.result {
        RestoreOutcome::Missing => "missing",
        RestoreOutcome::Beside { .. } => "beside",
        RestoreOutcome::Kept => "kept",
        RestoreOutcome::Written => "written",
    }
}

struct Deletion {
    space: SpaceName,
    yes: bool,
    discard_commits: bool,
}

impl Deletion {
    async fn run(
        &self,
        name: &QuarantineName,
        host: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<i32> {
        let space = &self.space;
        let Some(one) = find(space, name, host, false, cancel).await? else {
            return Ok(INTERRUPTED);
        };
        if !self.yes {
            confirm_on_terminal(question(space, &one), cancel).await?;
        }
        let request = SpaceIpcRequest::DeleteQuarantine {
            ipc_version: IPC_VERSION_V1,
            id: one.id.clone(),
            snapshot: one.stored.as_ref().map(|stored| stored.snapshot),
            // Whoever has answered the question was told of the commits.
            discard_commits: self.discard_commits || !self.yes,
        };
        let answer = tokio::select! {
            biased;
            answer = send_local_space_ipc(space.as_str(), &request) => answer?,
            () = cancel.cancelled() => {
                output::hint("interrupted; the daemon can still finish the deletion");
                return Ok(INTERRUPTED);
            }
        };
        super::expect_space_ok(space.as_str(), Some(name.workspace.as_str()), answer)?;
        output::line(format_args!("deleted quarantine {}", one.id))?;
        Ok(0)
    }
}

/// Ask for consent, naming what would be lost.
fn question(space: &SpaceName, one: &QuarantineInfo) -> String {
    let (name, id) = (&one.id.name, one.id.host.short_hex());
    let host = if one.is_own {
        format!("this host ({id})")
    } else {
        format!("host {id}")
    };
    let size = match (one.files, one.bytes) {
        (Some(files), Some(bytes)) => format!("It has {files} files, {bytes} bytes"),
        _ => "What is in it cannot be read".to_owned(),
    };
    let edited = one
        .edited
        .map(|edited| format!(", {edited} of them edited"));
    let commits = if one.has_contribution {
        ", and commits, branches or artifacts"
    } else {
        ""
    };
    let rest = match (&one.stored, one.is_own) {
        (None, _) => "The bucket has no record of it, so this may be the last copy.",
        (Some(_), true) => {
            "It is deleted here and in the bucket, with the ignored files that only this host has."
        }
        (Some(_), false) => {
            "It is deleted in the bucket. The other host may still have a copy, in which files \
             that it did not edit can then become unreadable."
        }
    };
    format!(
        "delete quarantine '{name}' of space '{space}', with the edits that {host} made to \
         workspace '{}' in epoch {}? {size}{}{commits}. {rest} What was not restored, merged or \
         copied elsewhere is lost.",
        name.workspace,
        name.epoch,
        edited.unwrap_or_default(),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
