//! What becomes of writes that were refused: the paths of their files, and who has to know.

use super::{claims, replaced::NO_NAME, SpaceVfs, WriteResult};
use crate::{
    proto::{NfsStat3, SAttr3, WccData},
    refused::{reason_of, Entry, Refusals, RefusedFiles},
};
use space_core::{
    artifacts::is_removed,
    model::{RefusedWrite, RefusedWriteReason, RefusedWrites, WorkspaceName},
};
use tracing::warn;

const WORKSPACES: &str = "ws/";
const NANOS_PER_SECOND: u64 = 1_000_000_000;

/// Refused writes that no command has reported yet.
#[derive(Debug, Clone, Default)]
pub struct Unreported {
    /// The files, as many of them as an answer has room for.
    pub files: RefusedWrites,
    /// Number of the last refusal of each file that is reported with this.
    seen: Vec<(u64, u64)>,
}

/// The files that somebody can read, with the path that each has now.
struct Readable {
    entries: Vec<(u64, Entry, String)>,
    counted: Vec<(u64, Refusals, String)>,
}

/// The workspace that a path is in, if it is in one.
fn workspace_of(path: &str) -> Option<WorkspaceName> {
    let (name, _) = path.strip_prefix(WORKSPACES)?.split_once('/')?;
    WorkspaceName::new(name).ok()
}

/// Whether a command about `workspace` has to report the file at `path`: it is in the workspace, or
/// outside all of them, where it can be part of the repository of this one.
fn concerns(path: &str, workspace: Option<&WorkspaceName>) -> bool {
    let Some(workspace) = workspace else {
        return true;
    };
    !path.starts_with(WORKSPACES) || workspace_of(path).as_ref() == Some(workspace)
}

/// Whether a request without a size is what Linux sends to empty a file that it knows to be empty
/// already: only the modification time, as the server has it. `touch` sets both times.
fn empties_again(sattr: &SAttr3) -> bool {
    let others = (sattr.mode, sattr.uid, sattr.gid, sattr.atime);
    sattr.mtime == Some(None) && others == (None, None, None, None)
}

impl SpaceVfs {
    /// The files that lack a refused write.
    #[must_use]
    pub const fn refused_files(&self) -> &RefusedFiles {
        &self.refused
    }

    /// First path of a file at which somebody can read it. `None` if it has none: it is deleted or
    /// replaced, or has only a name that a client gives it until the last program closes it.
    fn readable_path(&self, ino: u64) -> Option<String> {
        let is_readable = |path: &String| {
            let name = path
                .rsplit_once('/')
                .map_or(path.as_str(), |(_, name)| name);
            !name.is_empty() && name != NO_NAME && !is_removed(name)
        };
        self.names_of(ino).into_iter().find(is_readable)
    }

    /// The path that stands for a file that a restore has replaced. It gets a name again if a
    /// program has written to it since.
    pub(super) fn replaced_path(&self, ino: u64) -> Option<String> {
        let is_replaced = |path: &String| path.ends_with(NO_NAME);
        self.names_of(ino).into_iter().find(is_replaced)
    }

    /// Note how a write has ended, if its data was refused.
    pub(super) fn note_write(
        &self,
        ino: u64,
        written: &std::result::Result<WriteResult, (NfsStat3, WccData)>,
    ) {
        let stat = match written {
            // The system sends the data again.
            Ok(_) | Err((NfsStat3::Jukebox, _)) => return,
            Err((stat, _)) => *stat,
        };
        let reason = reason_of(stat).filter(|_| !claims::is_claims(ino));
        if reason == Some(RefusedWriteReason::Failed) && self.store.check().is_err() {
            // It is not about this file: the store takes no change of any until it is opened again.
            return;
        }
        let path = || self.readable_path(ino).or_else(|| self.replaced_path(ino));
        let Some((reason, path)) = reason.and_then(|reason| Some((reason, path()?))) else {
            self.refused.note_harmless();
            return;
        };
        let now = self.store.next_monotonic_ns();
        if let Some(count) = self.refused.note(ino, reason, now) {
            let workspace = workspace_of(&path);
            let workspace = workspace.as_ref().map_or("-", WorkspaceName::as_str);
            // As a string literal, so that the name of a file cannot make up a line of the log.
            warn!(?path, workspace, %reason, count, "refused what a program has written to a file");
        }
    }

    /// Note that the attributes of a file were set, which can have emptied it. `size` is what it
    /// had before.
    pub(super) fn note_emptied(&self, ino: u64, size: u64, sattr: &SAttr3) {
        let is_emptied = sattr.size == Some(0);
        if is_emptied || (size == 0 && sattr.size.is_none() && empties_again(sattr)) {
            self.refused.forget([ino]);
        }
    }

    /// The files that lack something, without those that nobody can read. Forgets those that are
    /// gone.
    fn readable_refused(&self) -> Readable {
        let (entries, counted) = self.refused.all();
        let mut gone = Vec::new();
        let mut path = |ino| {
            let path = self.readable_path(ino);
            // While a program has it open, it still has a name.
            if path.is_none() && self.names_of(ino).iter().all(String::is_empty) {
                gone.push(ino);
            }
            path
        };
        let entries = entries.into_iter();
        let entries = entries.filter_map(|(ino, entry)| Some((ino, entry, path(ino)?)));
        let entries = entries.collect();
        let counted = counted.into_iter();
        let counted = counted.filter_map(|(ino, refusals)| Some((ino, refusals, path(ino)?)));
        let counted = counted.collect();
        self.refused.forget(gone);
        Readable { entries, counted }
    }

    /// Every file that may lack something that a program has written to it.
    #[must_use]
    pub fn refused_writes(&self) -> RefusedWrites {
        let Readable { entries, counted } = self.readable_refused();
        let writes = entries
            .into_iter()
            .map(|(_, entry, path)| shown(&entry, path));
        RefusedWrites::fitting(writes.collect(), counted.len() as u64)
    }

    /// Those that no command has reported since the last refusal, and that one about `workspace`
    /// has to report, or one about the whole Space.
    #[must_use]
    pub fn unreported_writes(&self, workspace: Option<&WorkspaceName>) -> Unreported {
        let Readable { entries, counted } = self.readable_refused();
        let (mut writes, mut seen) = (Vec::new(), Vec::new());
        for (ino, entry, path) in entries {
            if entry.refusals.is_unreported() && concerns(&path, workspace) {
                seen.push((ino, entry.refusals.last));
                writes.push(shown(&entry, path));
            }
        }
        let mut uncounted = 0;
        for (ino, refusals, path) in counted {
            if refusals.is_unreported() && concerns(&path, workspace) {
                seen.push((ino, refusals.last));
                uncounted += 1;
            }
        }
        let files = RefusedWrites::fitting(writes, uncounted);
        assert_eq!(files.count(), seen.len() as u64);
        Unreported { files, seen }
    }

    /// Note that a command has reported these.
    pub fn mark_reported(&self, reported: &Unreported) {
        self.refused.mark_reported(&reported.seen);
    }
}

fn shown(entry: &Entry, path: String) -> RefusedWrite {
    assert!(entry.first_ns <= entry.last_ns);
    RefusedWrite {
        workspace: workspace_of(&path),
        path,
        reason: entry.reason,
        count: entry.refusals.count,
        first_at: entry.first_ns / NANOS_PER_SECOND,
        last_at: entry.last_ns / NANOS_PER_SECOND,
    }
}

#[cfg(test)]
mod tests;
