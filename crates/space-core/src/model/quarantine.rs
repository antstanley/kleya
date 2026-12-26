//! Quarantines as users name them, and what the daemon says about them.

use crate::{
    limits::{
        EPOCH_DIGITS_MAX, QUARANTINE_PAGE_BYTES_MAX, QUARANTINE_REASON_CHARS_MAX,
        RESTORED_PATHS_BYTES_MAX, UNRESTORED_QUARANTINES_MAX,
    },
    model::{Blake3Digest, IrohEndpointId, WorkspaceName},
    Result, SpaceError,
};
use serde::{Deserialize, Deserializer, Serialize};
use std::{collections::BTreeSet, fmt, str::FromStr};

/// What stands between the workspace and the epoch in the name of a quarantine.
const EPOCH_MARK: &str = "@epoch-";

/// `<ws>@epoch-<E>`: the workspace, and the epoch of the lease by which its last holder had it.
///
/// This is also the name of the tree in `ws/.quarantine/` of that host.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct QuarantineName {
    /// The workspace in which the edits were made.
    pub workspace: WorkspaceName,
    /// Epoch of the lease that another host has replaced.
    pub epoch: u64,
}

impl fmt::Display for QuarantineName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{EPOCH_MARK}{}", self.workspace, self.epoch)
    }
}

impl FromStr for QuarantineName {
    type Err = SpaceError;

    /// Read a name in the one form in which it is written.
    fn from_str(text: &str) -> Result<Self> {
        let refused = |reason: &str| SpaceError::InvalidIdentifier {
            kind: "QuarantineName",
            reason: reason.to_owned(),
        };
        let parts = text.split_once(EPOCH_MARK);
        let (workspace, epoch) = parts.ok_or_else(|| refused("must be <ws>@epoch-<E>"))?;
        let is_number = epoch.len() <= EPOCH_DIGITS_MAX
            && epoch.bytes().all(|digit| digit.is_ascii_digit())
            && !epoch.starts_with('0');
        let number = epoch.parse().ok().filter(|_| is_number);
        Ok(Self {
            workspace: WorkspaceName::new(workspace)?,
            epoch: number.ok_or_else(|| refused("the epoch is a number from 1 without zeros"))?,
        })
    }
}

impl Serialize for QuarantineName {
    fn serialize<S: serde::Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for QuarantineName {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// Which quarantine. Two hosts can have held a workspace with the same epoch only if the bucket
/// was damaged and repaired, but a record names its host, and nothing is guessed about that.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuarantineId {
    /// Workspace and epoch.
    pub name: QuarantineName,
    /// The host that made the edits.
    pub host: IrohEndpointId,
}

impl fmt::Display for QuarantineId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} of host {}", self.name, self.host.short_hex())
    }
}

/// Whether the files of a quarantine can be read from the bucket.
///
/// It is certain as long as the record exists: garbage collection keeps what a record names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum QuarantineContent {
    /// Every file.
    Complete,
    /// Every file that was edited. A file that was not edited is gone from the bucket, because
    /// the record was stored late.
    Edits,
    /// The bucket lacks an edited file, or it cannot be told which files were edited.
    Incomplete,
    /// This could not be found out.
    Unknown,
}

/// What the bucket has of a quarantine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredQuarantine {
    /// The snapshot that the record names.
    pub snapshot: Blake3Digest,
    /// Epoch of the lease that has replaced that of the host.
    pub winning_epoch: u64,
    /// When the record was signed (Unix seconds).
    pub created_at: u64,
}

/// One quarantine, as `kleya space quarantine list` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuarantineInfo {
    /// Which one.
    pub id: QuarantineId,
    /// Whether this host made the edits.
    pub is_own: bool,
    /// Whether its tree is in `ws/.quarantine/` of this host.
    pub is_local: bool,
    /// Its record in the bucket. Without one, the edits are in the local tree only.
    pub stored: Option<StoredQuarantine>,
    /// Number of files, if they can be listed.
    pub files: Option<u64>,
    /// Their size in bytes.
    pub bytes: Option<u64>,
    /// How many of them were edited since the last snapshot that the host had confirmed. `None` if
    /// that snapshot cannot be read.
    pub edited: Option<u64>,
    /// Whether it has commits, branches or artifacts of the host.
    pub has_contribution: bool,
    /// Whether the files can be read from the bucket.
    pub content: QuarantineContent,
    /// Why something above is not known.
    pub problem: Option<String>,
}

/// A record of a quarantine that this host does not accept. It is never taken for a deleted one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefusedQuarantine {
    /// Key of the object.
    pub key: String,
    /// Why it is refused.
    pub reason: String,
}

/// Part of the listing of quarantines, in the order of their ids.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QuarantinePage {
    /// Those after the last one of the previous page.
    pub quarantines: Vec<QuarantineInfo>,
    /// Whether there are more after the last one.
    pub more: bool,
    bytes: usize,
}

impl QuarantinePage {
    /// Add the next one. If there is no room for it, the page ends before it, and this returns
    /// `false`.
    pub fn push(&mut self, info: QuarantineInfo) -> bool {
        assert!(!self.more);
        let last = self.quarantines.last();
        assert!(last.is_none_or(|last| last.id < info.id), "in order");
        let bytes = self.bytes + json_bytes(&info);
        self.more = bytes > QUARANTINE_PAGE_BYTES_MAX;
        if self.more {
            return false;
        }
        self.bytes = bytes;
        self.quarantines.push(info);
        true
    }
}

/// Bytes that a value takes in a JSON array.
fn json_bytes(value: &impl Serialize) -> usize {
    // They all consist of strings, numbers and truth values, which have a JSON form.
    serde_json::to_vec(value).map_or(QUARANTINE_PAGE_BYTES_MAX, |json| json.len() + 1)
}

/// `reason`, cut to the length that an answer has room for.
#[must_use]
pub fn short_reason(reason: &str) -> String {
    let short: String = reason.chars().take(QUARANTINE_REASON_CHARS_MAX).collect();
    debug_assert!(short.chars().count() <= QUARANTINE_REASON_CHARS_MAX);
    short
}

/// What becomes of a file that a quarantine has edited or deleted.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "kebab-case", deny_unknown_fields)]
pub enum RestoreOutcome {
    /// Its content is neither in the bucket nor on a host that can be reached.
    Missing,
    /// The workspace has something else at its path, which stays. The file is beside it.
    Beside {
        /// Path of the file in the workspace.
        copy: String,
    },
    /// The host has deleted it. The workspace keeps it.
    Kept,
    /// The file has its path in the workspace.
    Written,
}

/// One file of a restore.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoredFile {
    /// What becomes of it.
    pub result: RestoreOutcome,
    /// Its path in the workspace of the quarantine.
    pub path: String,
}

/// Quarantines of one host whose edits no restore there has brought back completely.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnrestoredQuarantines {
    /// The first of them, in order. There is room for only so many.
    pub names: Vec<QuarantineName>,
    /// How many there are.
    pub count: u64,
}

impl UnrestoredQuarantines {
    /// Count `all`, and name as many as there is room for.
    #[must_use]
    pub fn of(all: BTreeSet<QuarantineName>) -> Self {
        let count = u64::try_from(all.len()).unwrap_or(u64::MAX);
        let names: Vec<_> = all.into_iter().take(UNRESTORED_QUARANTINES_MAX).collect();
        assert_eq!(names.is_empty(), count == 0);
        Self { names, count }
    }

    /// Check what another program says.
    pub fn validate(&self) -> Result<()> {
        let named = u64::try_from(self.names.len()).unwrap_or(u64::MAX);
        let is_too_long = self.names.len() > UNRESTORED_QUARANTINES_MAX;
        if is_too_long || named > self.count || (named == 0 && self.count > 0) {
            return Err(SpaceError::Validation {
                reason: "quarantines that are not restored are counted wrongly".into(),
            });
        }
        Ok(())
    }
}

/// What a restore has done, or would do.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreReport {
    /// Files whose content is gone.
    pub missing: u64,
    /// Files that have their path.
    pub written: u64,
    /// Files beside another one.
    pub beside: u64,
    /// Files that the host has deleted and the workspace keeps.
    pub kept: u64,
    /// Files that the workspace has already, at their path or beside it.
    pub unchanged: u64,
    /// The files, those that need a look first. There is room for only so many.
    pub files: Vec<RestoredFile>,
    /// Whether the snapshot is known from which the host started. Without it, each file that the
    /// workspace has in another version counts as edited on both sides.
    pub knows_base: bool,
    /// The snapshot of the workspace that has the files. `None` if nothing was to be stored, or
    /// that has failed.
    pub snapshot: Option<Blake3Digest>,
    /// Why the files are in the workspace of this host only.
    pub not_stored: Option<String>,
    /// Where the commits of the quarantine are shown in `repo/`. `None` if it has none.
    pub commits: Option<ShownCommits>,
    #[serde(skip)]
    bytes: usize,
}

/// Commits and branches of a quarantine in the repository of this host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ShownCommits {
    /// Beginning of the names of their refs.
    pub refs: String,
    /// Why some or all of them are not there.
    pub problem: Option<String>,
}

impl RestoreReport {
    /// Count `file`, and list it if there is room.
    pub fn add(&mut self, file: RestoredFile) {
        assert_ne!(file.path, "");
        let count = match file.result {
            RestoreOutcome::Written => &mut self.written,
            RestoreOutcome::Beside { .. } => &mut self.beside,
            RestoreOutcome::Kept => &mut self.kept,
            RestoreOutcome::Missing => &mut self.missing,
        };
        *count += 1;
        let bytes = self.bytes + json_bytes(&file);
        if bytes <= RESTORED_PATHS_BYTES_MAX {
            self.bytes = bytes;
            self.files.push(file);
        }
    }

    /// Correct the result of a file that was written, because it has the path `copy` instead.
    pub fn put_beside(&mut self, path: &str, copy: String) {
        assert!(self.written > 0);
        self.written -= 1;
        let written = RestoreOutcome::Written;
        let is_it = |file: &RestoredFile| file.path == path && file.result == written;
        if let Some(at) = self.files.iter().position(is_it) {
            self.bytes -= json_bytes(&self.files.remove(at));
        }
        self.add(RestoredFile {
            result: RestoreOutcome::Beside { copy },
            path: path.to_owned(),
        });
        self.files.sort_unstable();
    }

    /// Files that have a result, listed or not.
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.written + self.beside + self.kept + self.missing
    }

    /// Whether the workspace gets nothing.
    #[must_use]
    pub const fn changes_nothing(&self) -> bool {
        self.written == 0 && self.beside == 0
    }

    /// Whether the workspace has all that the quarantine has, and the bucket has it as well.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        let problem = self.commits.as_ref().and_then(|of| of.problem.as_ref());
        self.missing == 0 && self.not_stored.is_none() && problem.is_none()
    }

    /// Check what another program says.
    pub fn validate(&self) -> Result<()> {
        let listed = u64::try_from(self.files.len()).unwrap_or(u64::MAX);
        if listed > self.total() {
            return Err(SpaceError::Validation {
                reason: "a restore report lists more files than it counts".into(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
