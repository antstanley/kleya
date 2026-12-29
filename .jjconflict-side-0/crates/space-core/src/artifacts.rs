//! Names in `artifacts/`, and the listing of what is there.

use crate::{
    limits::{ARTIFACT_KEY_BYTES_MAX, ARTIFACT_PAGE_BYTES_MAX, FILE_NAME_BYTES_MAX},
    Result, SpaceError,
};
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

/// Directory of the artifacts at the top of the mount.
pub const ARTIFACTS_DIR: &str = "artifacts";
/// Directory in it that belongs to `kleya-spaced`, so that nobody can publish there.
pub const RESERVED_ARTIFACTS_DIR: &str = ".ws";
/// Beginning of the name that a file has in `artifacts/` until `kleya space artifact publish` has
/// written it.
pub const STAGED_ARTIFACT_PREFIX: &str = ".kleya-publish-";

/// Beginning of the name that an NFS client gives to an open file instead of removing it.
const REMOVED_PREFIX: &str = ".nfs";
/// Fewest characters that follow it. Linux uses 24, and macOS some less.
const REMOVED_SUFFIX_CHARS_MIN: usize = 12;

/// Whether an NFS client gives this name to a file that is removed or replaced while a program
/// has it open.
#[must_use]
pub fn is_removed(name: &str) -> bool {
    name.strip_prefix(REMOVED_PREFIX).is_some_and(|rest| {
        rest.len() >= REMOVED_SUFFIX_CHARS_MIN
            && rest.chars().all(|c| c == '.' || c.is_ascii_hexdigit())
    })
}

/// Whether a file with this name, or in a directory with it, is not to be shown to anybody: it is
/// not complete yet, or a program has deleted it that still has it open.
#[must_use]
pub fn is_transient(name: &str) -> bool {
    is_removed(name) || name.starts_with(STAGED_ARTIFACT_PREFIX)
}

/// Key of the artifact at a path relative to the Space. `None` if a file does not become an
/// artifact by getting this path.
#[must_use]
pub fn artifact_key(rel_path: &str) -> Option<&str> {
    let key = rel_path.strip_prefix(ARTIFACTS_DIR)?.strip_prefix('/')?;
    let is_artifact = |name: &str| !name.is_empty() && !is_transient(name);
    key.split('/').all(is_artifact).then_some(key)
}

/// Check a key that a user gives: a path in `artifacts/`, written in the one way that a listing
/// shows it.
pub fn validate_artifact_key(key: &str) -> Result<()> {
    let refused = |reason: String| Err(SpaceError::Validation { reason });
    if key.len() > ARTIFACT_KEY_BYTES_MAX {
        return refused(format!(
            "an artifact key has at most {ARTIFACT_KEY_BYTES_MAX} bytes, not {}",
            key.len()
        ));
    }
    let is_name = |name: &str| !matches!(name, "" | "." | "..") && !name.contains('\0');
    if !key.split('/').all(is_name) {
        return refused(format!(
            "invalid artifact key '{key}': it is a relative path without '.', '..' or empty names"
        ));
    }
    Ok(())
}

/// Check a key that something is to be published at.
pub fn validate_new_artifact_key(key: &str) -> Result<()> {
    validate_artifact_key(key)?;
    if let Some(name) = key.split('/').find(|name| name.len() > FILE_NAME_BYTES_MAX) {
        return Err(SpaceError::Validation {
            reason: format!(
                "a name in an artifact key has at most {FILE_NAME_BYTES_MAX} bytes, not {}",
                name.len()
            ),
        });
    }
    let is_reserved = key.split('/').next() == Some(RESERVED_ARTIFACTS_DIR);
    if is_reserved || key.split('/').any(is_transient) {
        return Err(SpaceError::Validation {
            reason: format!("the artifact key '{key}' is reserved"),
        });
    }
    Ok(())
}

/// A file in `artifacts/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactEntry {
    /// Path in `artifacts/`.
    pub key: String,
    /// Whether it was renamed into place. A file that was written there is not an artifact.
    pub published: bool,
}

/// Part of the listing of `artifacts/`, in the order of [`compare_keys`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtifactPage {
    /// Files after those of the previous page.
    pub artifacts: Vec<ArtifactEntry>,
    /// Whether there are more after the last one.
    pub more: bool,
    bytes: usize,
}

impl ArtifactPage {
    /// Add the next file. If there is no room for it, the page ends before it, and this returns
    /// `false`.
    pub fn push(&mut self, entry: ArtifactEntry) -> bool {
        assert!(!self.more && entry.key.len() <= ARTIFACT_KEY_BYTES_MAX);
        let is_next = self
            .artifacts
            .last()
            .is_none_or(|last| compare_keys(&last.key, &entry.key) == Ordering::Less);
        assert!(is_next, "a listing is in order");
        let bytes = self.bytes + entry_bytes(&entry);
        self.more = bytes > ARTIFACT_PAGE_BYTES_MAX;
        if self.more {
            return false;
        }
        self.bytes = bytes;
        self.artifacts.push(entry);
        true
    }
}

/// Bytes that an entry takes in a JSON array.
fn entry_bytes(entry: &ArtifactEntry) -> usize {
    // It has a string and a truth value, which always have a JSON form.
    serde_json::to_vec(entry).map_or(ARTIFACT_PAGE_BYTES_MAX, |json| json.len() + 1)
}

/// Order of a listing: name by name, so that all files of a directory are together.
#[must_use]
pub fn compare_keys(a: &str, b: &str) -> Ordering {
    a.split('/').cmp(b.split('/'))
}

#[cfg(test)]
mod tests;
