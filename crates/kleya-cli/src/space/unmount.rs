//! `kleya space unmount`, and what an unmounted Space has left on its host.

use super::{
    ask_local_space, builds, confirm_on_terminal,
    host_files::left_note,
    local_copy::left_copy,
    map_space_err, map_space_ipc_error,
    place::{explain, hint_counting, may_have_store, missing_place},
    refused, send_local_space_ipc,
    start::start_local_space,
    unless_interrupted,
};
use crate::{
    bus::{ask_space, is_invalid_reply},
    caller::Kleya,
    output,
};
use kleya_core::{Error, ParsedConfig, Result};
use kleya_ipc::store_place::quoted;
use space_core::{
    limits::IPC_VERSION_V1,
    model::{
        DurabilityStatus, LocalCopyRecord, RefusedWrites, SpaceIpcRequest, SpaceIpcResponse,
        SpaceName, UnpublishedArea, WorkspaceDurability,
    },
};
use std::{fmt, io, path::Path};
use tokio_util::sync::CancellationToken;

/// How to unmount. Neither option changes what is kept.
#[derive(Debug, Clone, Copy)]
pub(super) struct Options {
    /// Go on although the mountpoint is busy or edits cannot be stored.
    pub(super) force: bool,
    /// Store and release nothing.
    pub(super) offline: bool,
}

impl Options {
    const fn request(self, discard: bool) -> SpaceIpcRequest {
        SpaceIpcRequest::Unmount {
            ipc_version: IPC_VERSION_V1,
            force: self.force,
            offline: self.offline,
            discard,
        }
    }
}

const STATUS: SpaceIpcRequest = SpaceIpcRequest::Status {
    ipc_version: IPC_VERSION_V1,
};

/// A local store that is kept after an unmount.
///
/// It displays as a clause that says what is in it, for example `it has edits of 'main' (2 files,
/// 9 bytes) that only this host can show`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Kept {
    /// What is in it. `None` if the daemon had no key, and so could not look.
    durability: Option<DurabilityStatus>,
}

impl Kept {
    pub(super) fn new(store_retained: bool, durability: Option<DurabilityStatus>) -> Option<Self> {
        store_retained.then_some(Self { durability })
    }

    /// Whether only data that is never uploaded is in it, given that a plain unmount succeeded.
    /// Edits in quarantine are more than that: they were meant for the bucket.
    ///
    /// A daemon without a key refuses that unmount if there may be more.
    pub(super) fn has_every_edit_stored(&self) -> bool {
        self.durability.as_ref().is_none_or(|status| {
            let areas = &status.unpublished_areas;
            status.unflushed().next().is_none()
                && !status.shared.is_pending()
                && !areas.is_empty()
                && !areas.contains(&UnpublishedArea::Quarantine)
        })
    }
}

impl fmt::Display for Kept {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(status) = &self.durability else {
            return f.write_str(
                "it may have data that was never uploaded, which cannot be listed without its key",
            );
        };
        match describe_unstored(status) {
            Some(what) => write!(f, "it has {what} that only this host can show"),
            // Commit attestations, or nothing at all if it could not be deleted.
            None => f.write_str("it may have records that are not stored in the bucket"),
        }
    }
}

/// Name the edits and areas that can be read on this host only.
pub(super) fn describe_unstored(status: &DurabilityStatus) -> Option<String> {
    let mut parts: Vec<String> = status.unflushed().map(describe_edits).collect();
    let areas = status.unpublished_areas.iter();
    parts.extend(areas.map(|area| match area {
        UnpublishedArea::Quarantine => format!("quarantined edits in {}", area.dir()),
        _ => format!("local changes in {}", area.dir()),
    }));
    (!parts.is_empty()).then(|| parts.join(", "))
}

fn describe_edits(workspace: &WorkspaceDurability) -> String {
    let (name, files) = (&workspace.workspace, workspace.unflushed_files);
    match files {
        // Only names, modes or deletions have changed.
        0 => format!("edits of '{name}'"),
        1 => format!(
            "edits of '{name}' (1 file, {} bytes)",
            workspace.unflushed_bytes
        ),
        _ => format!(
            "edits of '{name}' ({files} files, {} bytes)",
            workspace.unflushed_bytes
        ),
    }
}

/// Read the answer to an unmount.
fn read_answer(space: &str, answer: SpaceIpcResponse) -> Result<Option<Kept>> {
    match answer {
        SpaceIpcResponse::Unmounted {
            store_retained,
            durability,
            stuck_mount,
            lost_writes,
            refused_writes,
            refused_writes_left_out,
            host_files_left,
        } => {
            let refused = RefusedWrites {
                writes: refused_writes,
                left_out: refused_writes_left_out,
            };
            hint_each([
                stuck_mount,
                lost_writes,
                refused::note(space, &refused),
                left_note(host_files_left),
            ]);
            Ok(Kept::new(store_retained, durability))
        }
        SpaceIpcResponse::Error { code, reason } => {
            Err(map_space_ipc_error(code, space, None, reason))
        }
        _ => Err(Error::Io(io::Error::other(
            "unexpected SpaceIpcResponse to Unmount",
        ))),
    }
}

/// Say what the daemon has noted about mounts that have ended.
pub(super) fn hint_each<const N: usize>(notes: [Option<String>; N]) {
    for note in notes.into_iter().flatten() {
        output::hint(&note);
    }
}

/// Say that files of a local copy are left. An unmount that is forced, or that stores nothing, does
/// not touch those of an earlier daemon or an earlier grant.
fn hint_left_copy(space: &SpaceName, copy: &LocalCopyRecord) {
    output::hint(format_args!(
        "files of the local copy at '{}' are left. They are not encrypted, and edits in them may \
         be stored nowhere else",
        copy.path.display()
    ));
    output::hint(format_args!(
        "attach the Space as a local copy again to go on with them, or save what you need of them \
         and delete them and the local store with `{Kleya} space unmount {space} --discard`"
    ));
}

/// Say what is kept on this host, which is no failure.
fn hint_kept(space: &str, kept: Option<&Kept>) {
    let name = SpaceName::new(space).ok();
    let copy = name.and_then(|name| Some((left_copy(&name).ok().flatten()?, name)));
    if let Some((copy, name)) = &copy {
        // Only a local copy can go on with them.
        return hint_left_copy(name, copy);
    }
    if let Some(kept) = kept {
        output::hint(format_args!(
            "the local store of space '{space}' is kept: {kept}"
        ));
        output::hint(format_args!(
            "mount the Space again to go on with it, or delete it with `{Kleya} space unmount \
             {space} --discard`"
        ));
        let areas = kept
            .durability
            .iter()
            .flat_map(|all| &all.unpublished_areas);
        if areas
            .into_iter()
            .any(|area| *area == UnpublishedArea::Quarantine)
        {
            output::hint(format_args!(
                "it is kept for as long as it has a quarantine; while the Space is mounted, \
                 `{Kleya} space quarantine list {space}` shows them"
            ));
        }
    }
}

/// What an interrupted unmount says. The last flush, and the passes of a local copy before it, can
/// take minutes.
fn goes_on(space: &str) -> String {
    format!("space '{space}' is still being unmounted")
}

/// Have the daemon of this host unmount the Space.
async fn ask(
    space: &SpaceName,
    request: &SpaceIpcRequest,
    cancel: &CancellationToken,
) -> Result<SpaceIpcResponse> {
    let answer = send_local_space_ipc(space.as_str(), request);
    unless_interrupted(answer, goes_on(space.as_str()), cancel).await
}

/// Unmount a Space that is served at `socket`.
pub(crate) async fn unmount_at(
    socket: &Path,
    space: &str,
    force: bool,
    cancel: &CancellationToken,
) -> Result<()> {
    let options = Options {
        force,
        offline: false,
    };
    let request = options.request(false);
    let answer = unless_interrupted(ask_space(socket, &request), goes_on(space), cancel).await;
    let name = SpaceName::new(space).map_err(map_space_err)?;
    let answer = builds::explained_answer(&name, None, answer, cancel).await?;
    let kept = read_answer(space, answer)?;
    hint_kept(space, kept.as_ref());
    Ok(())
}

/// Unmount a Space on this host, and say what it has left.
pub(super) async fn unmount(
    space: &SpaceName,
    options: Options,
    cancel: &CancellationToken,
) -> Result<()> {
    let answer = ask(space, &options.request(false), cancel).await?;
    let kept = read_answer(space.as_str(), answer)?;
    hint_kept(space.as_str(), kept.as_ref());
    Ok(())
}

/// Dispatch `kleya space unmount NAME [--force] [--offline]`.
pub(super) async fn run_unmount(
    space: &SpaceName,
    options: Options,
    cancel: &CancellationToken,
) -> Result<i32> {
    unmount(space, options, cancel).await?;
    output::line(format_args!("unmounted space '{space}'"))?;
    Ok(0)
}

/// Dispatch `kleya space unmount NAME --discard`: unmount as usual, and delete the local store
/// even if something in it is stored nowhere else.
///
/// Nothing is changed, and no daemon started, before the operator has agreed.
pub(super) async fn run_discard(
    cfg: &ParsedConfig,
    space: &SpaceName,
    options: Options,
    yes: bool,
    cancel: &CancellationToken,
) -> Result<i32> {
    let status = ask_local_space(space, &STATUS, cancel).await;
    let is_running = match &status {
        Ok(_) => true,
        Err(Error::UserAborted) => return Err(Error::UserAborted),
        Err(err) => is_invalid_reply(err),
    };
    if !is_running && !may_have_left(space)? {
        return Err(Error::InstanceNotFound {
            name: format!("local store of space '{space}'"),
            region: "this host".into(),
        });
    }
    // A daemon that has the store open deletes it, or says why it cannot.
    let is_open = matches!(status, Ok(SpaceIpcResponse::Status { .. }));
    let looked = missing_place(space)?;
    let missing = if is_open { None } else { looked.clone() };
    if !yes {
        let question = match &missing {
            Some(place) => format!(
                "give up the local store of space '{space}'? Its place {} is missing, so nothing \
                 there is deleted, but this host forgets it. Edits that are stored nowhere else \
                 would be lost.",
                quoted(place)
            ),
            None => discard_question(space, status.ok().as_ref(), options),
        };
        let question = question + &what_goes_with_a_copy(space);
        confirm_on_terminal(question, cancel).await?;
        // The disk can have come or gone meanwhile. Then the answer was to another question.
        if missing_place(space)? != looked {
            return Err(Error::ConfigInvalid {
                reason: format!(
                    "the disk with the local store of space '{space}' was connected or removed \
                     since the question. Nothing was changed. Repeat the command"
                ),
            });
        }
    }
    if !is_running {
        start_local_space(cfg, space.as_str(), &STATUS, cancel).await?;
    }
    let answer = ask(space, &options.request(true), cancel).await?;
    if let SpaceIpcResponse::Error { code, reason } = answer {
        return explain(code, space, reason);
    }
    let kept = read_answer(space.as_str(), answer)?;
    if let Some(place) = missing {
        // What is kept now is another store: the old one of a move, or of an earlier version.
        output::line(format_args!(
            "unmounted space '{space}' and gave up its local store at {}",
            quoted(&place)
        ))?;
        return hint_counting(space).map(|()| 0);
    }
    if let Some(kept) = kept {
        return Err(Error::Io(io::Error::other(format!(
            "the local store of space '{space}' was not deleted: {kept}"
        ))));
    }
    output::line(format_args!(
        "unmounted space '{space}' and deleted its local store"
    ))?;
    Ok(0)
}

/// Whether this host can have a local store or files of a local copy. A record of a copy that
/// cannot be read is one.
fn may_have_left(space: &SpaceName) -> Result<bool> {
    let has_copy = !matches!(left_copy(space), Ok(None));
    Ok(has_copy || may_have_store(space)?)
}

/// What the question says of files that this host has from a copy.
fn what_goes_with_a_copy(space: &SpaceName) -> String {
    let copy = left_copy(space).ok().flatten();
    copy.map_or_else(String::new, |copy| {
        format!(
            " The files of the local copy at '{}' are deleted too, also those that are stored \
             nowhere else.",
            copy.path.display()
        )
    })
}

/// Ask for consent, naming what would be lost.
fn discard_question(
    space: &SpaceName,
    status: Option<&SpaceIpcResponse>,
    options: Options,
) -> String {
    let (is_attached, durability) = match status {
        Some(SpaceIpcResponse::Status {
            store_retained,
            durability,
            ..
        }) => (!store_retained, durability.as_ref()),
        _ => (false, None),
    };
    let ask = format!("delete the local store of space '{space}'");
    let Some(durability) = durability else {
        return format!(
            "{ask}? Its contents cannot be listed without its key, and edits that are stored \
             nowhere else would be lost."
        );
    };
    match describe_unstored(durability) {
        None => format!("{ask}? It has no edits that are stored nowhere else."),
        Some(what) if is_attached && !options.offline => {
            format!("{ask}? It has {what}. What cannot be stored before that is lost.")
        }
        Some(what) => format!("{ask}? It has {what}, which would be lost."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::model::{SharedPublicationStatus, SpaceId, WorkspaceFlushState, WorkspaceName};

    fn workspace(state: WorkspaceFlushState, files: u64) -> WorkspaceDurability {
        WorkspaceDurability {
            workspace: WorkspaceName::new("main").unwrap(),
            state,
            unflushed_files: files,
            unflushed_bytes: 9 * files,
            last_flush_at: None,
            last_error: None,
        }
    }

    fn status(
        workspaces: Vec<WorkspaceDurability>,
        unpublished_areas: Vec<UnpublishedArea>,
    ) -> DurabilityStatus {
        DurabilityStatus {
            workspaces,
            unpublished_areas,
            shared: SharedPublicationStatus::default(),
        }
    }

    #[test]
    fn what_is_kept_is_named() {
        use WorkspaceFlushState::{Clean, Fenced, Pending};
        let areas = vec![UnpublishedArea::Repo, UnpublishedArea::Shared];
        for (durability, text, is_stored) in [
            (
                status(vec![workspace(Pending, 2)], areas.clone()),
                "it has edits of 'main' (2 files, 18 bytes), local changes in repo/, local \
                 changes in shared/ that only this host can show",
                false,
            ),
            (
                status(vec![workspace(Pending, 0)], Vec::new()),
                "it has edits of 'main' that only this host can show",
                false,
            ),
            (
                status(vec![workspace(Clean, 0), workspace(Fenced, 0)], areas),
                "it has local changes in repo/, local changes in shared/ that only this host can \
                 show",
                true,
            ),
            (
                status(
                    vec![workspace(Fenced, 0)],
                    vec![UnpublishedArea::Repo, UnpublishedArea::Quarantine],
                ),
                "it has local changes in repo/, quarantined edits in ws/.quarantine/ that only \
                 this host can show",
                false,
            ),
            // For example a commit attestation. Nobody has said that it can be lost.
            (
                status(vec![workspace(Clean, 0)], Vec::new()),
                "it may have records that are not stored in the bucket",
                false,
            ),
        ] {
            let kept = Kept::new(true, Some(durability)).unwrap();
            assert_eq!(kept.to_string(), text);
            assert_eq!(kept.has_every_edit_stored(), is_stored, "{text}");
        }
        let unknown = Kept::new(true, None).unwrap();
        assert!(unknown.to_string().contains("cannot be listed"));
        assert!(unknown.has_every_edit_stored());
        assert_eq!(Kept::new(false, None), None);
    }

    #[test]
    fn the_question_names_the_space_and_what_is_lost() {
        let space = SpaceName::new("demo").unwrap();
        let answer = |store_retained, durability| SpaceIpcResponse::Status {
            space_name: space.clone(),
            space_id: SpaceId::from_raw_pubkeys(&[1; 1952], &[2; 32]),
            mounted: false,
            mountpoint: None,
            leased_workspaces: Vec::new(),
            online_peers: 0,
            store_retained,
            durability,
            hydration: None,
            host_files: Vec::new(),
            grant: None,
            stuck_mount: None,
            lost_writes: None,
            refused_writes: Vec::new(),
            refused_writes_left_out: 0,
            copy: None,
            store_dir: None,
            quarantines: None,
            manifest_missing: false,
        };
        let edited = || {
            Some(status(
                vec![workspace(WorkspaceFlushState::Pending, 1)],
                vec![],
            ))
        };
        let ask = |status: Option<&SpaceIpcResponse>, offline| {
            let force = false;
            discard_question(&space, status, Options { force, offline })
        };
        for (question, says) in [
            (ask(None, false), "cannot be listed"),
            (ask(Some(&answer(true, None)), false), "cannot be listed"),
            (ask(Some(&answer(true, edited())), false), "would be lost"),
            (ask(Some(&answer(false, edited())), true), "would be lost"),
            (
                ask(Some(&answer(false, edited())), false),
                "What cannot be stored before that is lost",
            ),
            (
                ask(Some(&answer(false, Some(status(vec![], vec![])))), false),
                "no edits that are stored nowhere else",
            ),
        ] {
            assert!(question.starts_with("delete the local store of space 'demo'?"));
            assert!(question.contains(says), "{question}");
        }
    }
}
