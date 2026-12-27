//! What a daemon says of the local copy of its Space.

use crate::{
    error::{Result, SpaceError},
    limits::{COPY_ERROR_CHARS_MAX, COPY_PROBLEMS_MAX, MOUNTPOINT_BYTES_MAX},
    local_copy::CopyProblem,
    model::{LocalCopyRecord, WorkspaceName},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, fmt};

/// How a local copy is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LocalCopyState {
    /// No workspace is there yet.
    Copying,
    /// A workspace is there, and the last pass succeeded.
    Ready,
    /// A workspace is there, and the last pass failed. Edits may be on the disk only.
    Failing,
    /// Copying in has failed, and nothing is there.
    Failed,
    /// Files are being deleted.
    Ending,
    /// The copy has ended, and files that are not in the store are left.
    Kept,
    /// A daemon has ended without ending the copy.
    Left,
}

impl LocalCopyState {
    /// Whether a daemon has the copy, so that commands treat the Space like a mounted one.
    #[must_use]
    pub const fn is_in_use(self) -> bool {
        match self {
            Self::Copying | Self::Ready | Self::Failing | Self::Ending | Self::Kept => true,
            Self::Failed | Self::Left => false,
        }
    }
}

impl fmt::Display for LocalCopyState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Copying => "copying",
            Self::Ready => "ready",
            Self::Failing => "failing",
            Self::Failed => "failed",
            Self::Ending => "ending",
            Self::Kept => "kept",
            Self::Left => "left",
        })
    }
}

/// The local copy of a Space on a host that does not mount it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalCopyStatus {
    /// Absolute path of the copy.
    pub path: String,
    /// How it is.
    pub state: LocalCopyState,
    /// Workspaces that are still being copied in.
    pub copying: BTreeSet<WorkspaceName>,
    /// Workspaces that could not be copied in. `last_error` says why.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub failed: BTreeSet<WorkspaceName>,
    /// Files that were copied in so far, objects of Git included.
    pub files: u64,
    /// Bytes of their content.
    pub bytes: u64,
    /// Files to be copied in.
    pub files_total: u64,
    /// Bytes of their content.
    pub bytes_total: u64,
    /// When the last pass ended, in Unix seconds.
    #[serde(default)]
    pub last_pass_at: Option<u64>,
    /// How long it took.
    #[serde(default)]
    pub last_pass_ms: Option<u64>,
    /// How many files are not in the store.
    pub problem_count: u64,
    /// The first of them.
    pub problems: Vec<CopyProblem>,
    /// Why the last pass or the copying in failed.
    #[serde(default)]
    pub last_error: Option<String>,
}

impl LocalCopyStatus {
    /// What is known of files that no daemon keeps in step with the store.
    #[must_use]
    pub fn of_left(record: &LocalCopyRecord) -> Self {
        Self {
            path: record.path.display().to_string(),
            state: LocalCopyState::Left,
            copying: BTreeSet::new(),
            failed: BTreeSet::new(),
            files: 0,
            bytes: 0,
            files_total: 0,
            bytes_total: 0,
            last_pass_at: None,
            last_pass_ms: None,
            problem_count: 0,
            problems: Vec::new(),
            last_error: None,
        }
    }

    /// Fail if a daemon cannot have said this.
    pub fn validate(&self) -> Result<()> {
        let refused = |reason: &str| {
            Err(SpaceError::Validation {
                reason: format!("the status of the local copy {reason}"),
            })
        };
        if !self.path.starts_with('/') || self.path.len() > MOUNTPOINT_BYTES_MAX {
            return refused("has no absolute path");
        }
        if self.copying.intersection(&self.failed).next().is_some() {
            return refused("has a workspace twice");
        }
        if self.problems.len() > COPY_PROBLEMS_MAX {
            return refused("names too many files");
        }
        if self.problem_count < self.problems.len() as u64 {
            return refused("names more files than it counts");
        }
        let error = self.last_error.as_deref().unwrap_or_default();
        if error.chars().count() > COPY_ERROR_CHARS_MAX {
            return refused("has an error that is too long");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_copy::CopyProblemReason;

    fn status() -> LocalCopyStatus {
        LocalCopyStatus {
            path: "/home/dev/space/work".into(),
            state: LocalCopyState::Ready,
            copying: BTreeSet::new(),
            failed: BTreeSet::new(),
            files: 2,
            bytes: 10,
            files_total: 2,
            bytes_total: 10,
            last_pass_at: Some(1_800_000_000),
            last_pass_ms: Some(12),
            problem_count: 0,
            problems: Vec::new(),
            last_error: None,
        }
    }

    #[test]
    fn a_status_is_encoded_as_the_schema_says() {
        let mut status = status();
        status.copying = BTreeSet::from([WorkspaceName::new("dev").unwrap()]);
        status.last_pass_at = None;
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["state"], "ready");
        assert_eq!(json["copying"], serde_json::json!(["dev"]));
        assert_eq!(json["last_pass_at"], serde_json::Value::Null);
        assert_eq!(
            serde_json::from_value::<LocalCopyStatus>(json).unwrap(),
            status
        );
        for state in [
            LocalCopyState::Copying,
            LocalCopyState::Ready,
            LocalCopyState::Failing,
            LocalCopyState::Failed,
            LocalCopyState::Ending,
            LocalCopyState::Kept,
            LocalCopyState::Left,
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), state.to_string());
            let is_gone = matches!(state, LocalCopyState::Failed | LocalCopyState::Left);
            assert_eq!(state.is_in_use(), !is_gone);
        }
    }

    #[test]
    fn a_status_keeps_its_limits() {
        for (named, counted, is_valid) in [
            (COPY_PROBLEMS_MAX - 1, COPY_PROBLEMS_MAX, true),
            (COPY_PROBLEMS_MAX, COPY_PROBLEMS_MAX, true),
            (COPY_PROBLEMS_MAX + 1, COPY_PROBLEMS_MAX + 1, false),
            (1, 0, false),
        ] {
            let mut status = status();
            let path = "ws/dev/pipe".into();
            let reason = CopyProblemReason::NoContent;
            status.problems = vec![CopyProblem { path, reason }; named];
            status.problem_count = counted as u64;
            assert_eq!(status.validate().is_ok(), is_valid, "{named} of {counted}");
        }
        for (chars, is_valid) in [
            (COPY_ERROR_CHARS_MAX - 1, true),
            (COPY_ERROR_CHARS_MAX, true),
            (COPY_ERROR_CHARS_MAX + 1, false),
        ] {
            let mut status = status();
            status.last_error = Some("ä".repeat(chars));
            assert_eq!(status.validate().is_ok(), is_valid, "{chars}");
        }
        for (path, is_valid) in [
            ("ws/dev".to_owned(), false),
            (String::new(), false),
            (format!("/{}", "p".repeat(MOUNTPOINT_BYTES_MAX - 1)), true),
            (format!("/{}", "p".repeat(MOUNTPOINT_BYTES_MAX)), false),
        ] {
            let mut status = status();
            status.path = path;
            assert_eq!(status.validate().is_ok(), is_valid);
        }
    }
}
