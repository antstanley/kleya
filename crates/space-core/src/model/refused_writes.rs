//! Files that may lack something that a program has written, because the server refused it.

use crate::{
    error::{Result, SpaceError},
    limits::{REFUSED_WRITES_BYTES_MAX, REFUSED_WRITES_MAX, REFUSED_WRITES_NAMED},
    model::identifiers::WorkspaceName,
};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Why a write was refused. It displays as a reason for people.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RefusedWriteReason {
    /// This host may not change the file, or not at the moment.
    ReadOnly,
    /// The disk of the local store has no room.
    NoSpace,
    /// The file would be larger than a file of a Space can be.
    TooLarge,
    /// The local store has failed, or the content of the file could not be fetched.
    Failed,
}

impl fmt::Display for RefusedWriteReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ReadOnly => "read-only here",
            Self::NoSpace => "no room on the disk",
            Self::TooLarge => "larger than a file can be",
            Self::Failed => "its content could not be read or stored",
        })
    }
}

/// A file that may lack something that a program has written to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefusedWrite {
    /// Path from the root of the Space. The first one, if the file has several names.
    pub path: String,
    /// The workspace that the file is in, if it is in one.
    pub workspace: Option<WorkspaceName>,
    /// Reason of the last refusal.
    pub reason: RefusedWriteReason,
    /// How many writes were refused.
    pub count: u64,
    /// When the first one was refused, in Unix seconds.
    pub first_at: u64,
    /// When the last one was refused, in Unix seconds.
    pub last_at: u64,
}

impl RefusedWrite {
    /// Bytes that the path takes in an answer, which escapes some characters.
    fn path_bytes(&self) -> usize {
        serde_json::to_string(&self.path).map_or(usize::MAX, |json| json.len())
    }

    fn validate(&self) -> Result<()> {
        if self.path.is_empty() || self.count == 0 || self.first_at > self.last_at {
            return Err(SpaceError::Validation {
                reason: "a refused write needs a path, a count and times in order".into(),
            });
        }
        Ok(())
    }
}

/// Files with refused writes, as many of them as an answer or a message has room for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RefusedWrites {
    /// The files, the one that was refused last first.
    pub writes: Vec<RefusedWrite>,
    /// Number of files that are not among them.
    pub left_out: u64,
}

impl RefusedWrites {
    /// Those of `writes` that fit into one answer. The others are counted, with `uncounted` more
    /// of which nothing but the number is known.
    #[must_use]
    pub fn fitting(writes: Vec<RefusedWrite>, uncounted: u64) -> Self {
        let (mut fitting, mut bytes) = (Self::default(), 0_usize);
        fitting.left_out = uncounted;
        for write in writes {
            let with_it = bytes.saturating_add(write.path_bytes());
            if fitting.writes.len() < REFUSED_WRITES_MAX && with_it <= REFUSED_WRITES_BYTES_MAX {
                bytes = with_it;
                fitting.writes.push(write);
            } else {
                fitting.left_out += 1;
            }
        }
        assert!(bytes <= REFUSED_WRITES_BYTES_MAX);
        fitting
    }

    /// Number of files.
    #[must_use]
    pub fn count(&self) -> u64 {
        self.left_out.saturating_add(self.writes.len() as u64)
    }

    /// Whether there is nothing to say.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count() == 0
    }

    /// Name up to [`REFUSED_WRITES_NAMED`] files with the reason, and count the others. `shown`
    /// says how to write a path.
    #[must_use]
    pub fn named<'a>(&'a self, shown: impl Fn(&'a RefusedWrite) -> &'a str) -> String {
        let named = self.writes.iter().take(REFUSED_WRITES_NAMED);
        let named: Vec<String> = named
            .map(|write| format!("'{}' ({})", shown(write), write.reason))
            .collect();
        let others = self.count() - named.len() as u64;
        match (named.is_empty(), others) {
            (true, _) => "none of which can be named here".to_owned(),
            (false, 0) => named.join(", "),
            (false, _) => format!("{} and {others} more", named.join(", ")),
        }
    }

    pub(super) fn validate(writes: &[RefusedWrite]) -> Result<()> {
        if writes.len() > REFUSED_WRITES_MAX {
            return Err(SpaceError::Validation {
                reason: format!("an answer names at most {REFUSED_WRITES_MAX} refused writes"),
            });
        }
        writes.iter().try_for_each(RefusedWrite::validate)
    }
}

/// `1 file` or `3 files`.
#[must_use]
pub fn count_files(count: u64) -> String {
    if count == 1 {
        "1 file".to_owned()
    } else {
        format!("{count} files")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::{CONTROL_FRAME_BYTES_MAX, WORKSPACE_NAME_BYTES_MAX};

    fn write(path: &str) -> RefusedWrite {
        RefusedWrite {
            path: path.into(),
            workspace: None,
            reason: RefusedWriteReason::NoSpace,
            count: 1,
            first_at: 1,
            last_at: 2,
        }
    }

    fn numbered(count: usize) -> Vec<RefusedWrite> {
        (0..count).map(|n| write(&format!("shared/{n}"))).collect()
    }

    #[test]
    fn an_answer_has_a_limited_number_of_files_and_counts_the_others() {
        for (count, listed, left_out) in [
            (REFUSED_WRITES_MAX - 1, REFUSED_WRITES_MAX - 1, 0),
            (REFUSED_WRITES_MAX, REFUSED_WRITES_MAX, 0),
            (REFUSED_WRITES_MAX + 1, REFUSED_WRITES_MAX, 1),
        ] {
            let fitting = RefusedWrites::fitting(numbered(count), 0);
            assert_eq!((fitting.writes.len(), fitting.left_out), (listed, left_out));
            assert_eq!(fitting.count(), count as u64);
            assert!(RefusedWrites::validate(&fitting.writes).is_ok());
        }
        assert!(RefusedWrites::validate(&numbered(REFUSED_WRITES_MAX + 1)).is_err());
        assert_eq!(RefusedWrites::fitting(numbered(1), 5).count(), 6);
    }

    /// A `Status` through a Node becomes Base64 in a frame, and says much more than this.
    #[test]
    fn the_longest_list_takes_less_than_half_of_a_frame() {
        let longest = |number: usize| {
            let mut path = format!("ws/{number:02}/");
            path.push_str(&"k".repeat(REFUSED_WRITES_BYTES_MAX / REFUSED_WRITES_MAX - 2 - 6));
            RefusedWrite {
                path,
                workspace: Some(WorkspaceName::new("w".repeat(WORKSPACE_NAME_BYTES_MAX)).unwrap()),
                reason: RefusedWriteReason::ReadOnly,
                count: u64::MAX,
                first_at: u64::MAX,
                last_at: u64::MAX,
            }
        };
        let list = RefusedWrites::fitting((0..REFUSED_WRITES_MAX).map(longest).collect(), 0);
        assert_eq!(
            list.writes.len(),
            REFUSED_WRITES_MAX,
            "each path has its share"
        );
        let bytes = serde_json::to_vec(&list.writes).unwrap().len();
        assert!(
            bytes.div_ceil(3) * 4 < CONTROL_FRAME_BYTES_MAX / 2,
            "{bytes}"
        );
    }

    #[test]
    fn the_length_of_the_paths_is_that_in_the_answer() {
        // Two quotes belong to each path in JSON.
        let room = REFUSED_WRITES_BYTES_MAX - 2;
        for (bytes, listed) in [(room - 1, 1), (room, 1), (room + 1, 0)] {
            let fitting = RefusedWrites::fitting(vec![write(&"k".repeat(bytes))], 0);
            assert_eq!(fitting.writes.len(), listed, "{bytes}");
            assert_eq!(fitting.count(), 1);
        }
        // One such character is six bytes there.
        let escaped = write(&"\u{1}".repeat(room / 6 + 1));
        assert_eq!(RefusedWrites::fitting(vec![escaped], 0).writes.len(), 0);
        // One that does not fit does not keep a shorter one out.
        let long = write(&"k".repeat(REFUSED_WRITES_BYTES_MAX));
        let fitting = RefusedWrites::fitting(vec![long, write("shared/a")], 0);
        assert_eq!((fitting.writes.len(), fitting.left_out), (1, 1));
    }

    #[test]
    fn a_message_names_a_few_files_and_counts_the_others() {
        let named = |count, uncounted| {
            let list = RefusedWrites::fitting(numbered(count), uncounted);
            list.named(|write| write.path.as_str())
        };
        assert_eq!(named(1, 0), "'shared/0' (no room on the disk)");
        assert!(named(REFUSED_WRITES_NAMED, 0).ends_with("'shared/2' (no room on the disk)"));
        let more = named(REFUSED_WRITES_NAMED + 1, 4);
        assert!(!more.contains("shared/3"), "{more}");
        assert!(more.ends_with(" and 5 more"), "{more}");
        assert!(named(0, 2).contains("none of which"));
        assert_eq!(count_files(1), "1 file");
        assert_eq!(count_files(2), "2 files");
    }

    #[test]
    fn a_list_is_empty_only_without_named_and_uncounted_files() {
        assert!(RefusedWrites::fitting(Vec::new(), 0).is_empty());
        assert!(!RefusedWrites::fitting(numbered(1), 0).is_empty());
        assert!(!RefusedWrites::fitting(Vec::new(), 1).is_empty());
    }

    #[test]
    fn an_entry_needs_a_path_a_count_and_times_in_order() {
        let changed = |change: fn(&mut RefusedWrite)| {
            let mut write = write("shared/a");
            change(&mut write);
            write.validate().is_ok()
        };
        assert!(changed(|_| ()));
        assert!(changed(|write| write.first_at = write.last_at));
        assert!(!changed(|write| write.first_at = write.last_at + 1));
        assert!(!changed(|write| write.count = 0));
        assert!(!changed(|write| write.path.clear()));
    }
}
