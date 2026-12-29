//! Files of a local copy that are not in the store, and why.

use crate::limits::{COPY_PROBLEMS_BYTES_MAX, COPY_PROBLEMS_MAX};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Files that a message names.
const LOST_NAMED_MAX: usize = 3;

/// Why a file of a copy is not in the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CopyProblemReason {
    /// A socket, a pipe or a device.
    NoContent,
    /// Its name is not UTF-8.
    UnsupportedName,
    /// It is larger than `FILE_BYTES_MAX`.
    TooLarge,
    /// The user of the daemon cannot read it.
    Unreadable,
    /// Another file system is mounted there.
    OtherMount,
    /// A program has made a `.jj/` in the copy.
    Jj,
    /// It does not keep still.
    Changing,
    /// It has appeared where nothing is stored.
    NotStoredHere,
    /// It is left of a copy that has ended.
    Kept,
}

impl CopyProblemReason {
    /// Whether a flush, or the end of the copy, fails because of it: content would be lost that
    /// the command promises to store.
    #[must_use]
    pub const fn loses_content(self) -> bool {
        match self {
            Self::NoContent | Self::NotStoredHere => false,
            Self::UnsupportedName
            | Self::TooLarge
            | Self::Unreadable
            | Self::OtherMount
            | Self::Jj
            | Self::Changing
            | Self::Kept => true,
        }
    }
}

impl fmt::Display for CopyProblemReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoContent => "no-content",
            Self::UnsupportedName => "unsupported-name",
            Self::TooLarge => "too-large",
            Self::Unreadable => "unreadable",
            Self::OtherMount => "other-mount",
            Self::Jj => "jj",
            Self::Changing => "changing",
            Self::NotStoredHere => "not-stored-here",
            Self::Kept => "kept",
        })
    }
}

/// One file of a copy that is not in the store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CopyProblem {
    /// Its path. Bytes that are not UTF-8 are replaced.
    pub path: String,
    /// Why it is not stored.
    pub reason: CopyProblemReason,
}

/// The first problems by name, and the number of all. Files whose content would be lost are named
/// before others.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CopyProblems {
    named: Vec<CopyProblem>,
    named_bytes: usize,
    count: u64,
    loses_content: bool,
}

impl CopyProblems {
    /// Count `problem`, and keep its name if there is room for it.
    pub fn add(&mut self, problem: CopyProblem) {
        self.count = self.count.saturating_add(1);
        self.loses_content |= problem.reason.loses_content();
        if problem.reason.loses_content() {
            self.make_room(problem.path.len());
        }
        if self.has_room(problem.path.len()) {
            self.named_bytes += problem.path.len();
            self.named.push(problem);
        }
        assert!(self.named.len() as u64 <= self.count);
        assert!(self.named_bytes <= COPY_PROBLEMS_BYTES_MAX);
    }

    fn has_room(&self, bytes: usize) -> bool {
        let bytes = self.named_bytes.saturating_add(bytes);
        self.named.len() < COPY_PROBLEMS_MAX && bytes <= COPY_PROBLEMS_BYTES_MAX
    }

    /// Give up names of files without content, the last ones first, if that makes room.
    fn make_room(&mut self, bytes: usize) {
        let losing = self.named.iter().filter(|p| p.reason.loses_content());
        let (count, taken) = losing.fold((0, 0), |(n, sum), p| (n + 1, sum + p.path.len()));
        if count >= COPY_PROBLEMS_MAX || bytes > COPY_PROBLEMS_BYTES_MAX - taken {
            return;
        }
        while !self.has_room(bytes) {
            let last = self.named.iter().rposition(|p| !p.reason.loses_content());
            let Some(last) = last else { return };
            self.named_bytes -= self.named.remove(last).path.len();
        }
    }

    /// Those that there was room for.
    #[must_use]
    pub fn named(&self) -> &[CopyProblem] {
        &self.named
    }

    /// How many there are.
    #[must_use]
    pub const fn count(&self) -> u64 {
        self.count
    }

    /// The first ones whose content would be lost, for a message of one line. `None` if there are
    /// none.
    #[must_use]
    pub fn lost(&self) -> Option<String> {
        if !self.loses_content {
            return None;
        }
        let lost = self.named.iter().filter(|p| p.reason.loses_content());
        let first = lost.take(LOST_NAMED_MAX);
        let names = first.map(|problem| format!("'{}' ({})", problem.path, problem.reason));
        let names: Vec<String> = names.collect();
        if names.is_empty() {
            return Some("a file whose name is too long to be shown".into());
        }
        let others = self.count.saturating_sub(names.len() as u64);
        let more = match others {
            0 => String::new(),
            _ => format!(" and up to {others} more"),
        };
        Some(format!("{}{more}", names.join(", ")))
    }

    /// Whether one of them, named or not, makes a flush fail.
    #[must_use]
    pub const fn loses_content(&self) -> bool {
        self.loses_content
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problem(bytes: usize, reason: CopyProblemReason) -> CopyProblem {
        let path = "p".repeat(bytes);
        CopyProblem { path, reason }
    }

    #[test]
    fn every_problem_is_counted_and_the_first_are_named() {
        for (count, named) in [
            (COPY_PROBLEMS_MAX - 1, COPY_PROBLEMS_MAX - 1),
            (COPY_PROBLEMS_MAX, COPY_PROBLEMS_MAX),
            (COPY_PROBLEMS_MAX + 1, COPY_PROBLEMS_MAX),
        ] {
            let mut problems = CopyProblems::default();
            for _ in 0..count {
                problems.add(problem(1, CopyProblemReason::NoContent));
            }
            assert_eq!(problems.named().len(), named);
            assert_eq!(problems.count(), count as u64);
            assert!(!problems.loses_content());
        }
    }

    #[test]
    fn names_have_a_common_limit() {
        for (last, named) in [(0, 2), (1, 2), (2, 1)] {
            let mut problems = CopyProblems::default();
            problems.add(problem(
                COPY_PROBLEMS_BYTES_MAX - 1,
                CopyProblemReason::NoContent,
            ));
            problems.add(problem(last, CopyProblemReason::Unreadable));
            assert_eq!((problems.named().len(), problems.count()), (named, 2));
            // Also if there was no room for its name.
            assert!(problems.loses_content());
        }
    }

    #[test]
    fn a_message_names_the_first_files_whose_content_would_be_lost() {
        let mut problems = CopyProblems::default();
        problems.add(problem(2, CopyProblemReason::NoContent));
        assert_eq!(problems.lost(), None);
        problems.add(problem(1, CopyProblemReason::TooLarge));
        let text = "'p' (too-large) and up to 1 more";
        assert_eq!(problems.lost().as_deref(), Some(text));
        for (count, ending) in [
            (LOST_NAMED_MAX - 1, "(jj)"),
            (LOST_NAMED_MAX, "(jj)"),
            (LOST_NAMED_MAX + 1, "(jj) and up to 1 more"),
        ] {
            let mut problems = CopyProblems::default();
            for _ in 0..count {
                problems.add(problem(1, CopyProblemReason::Jj));
            }
            let text = problems.lost().unwrap();
            assert!(text.ends_with(ending), "{text}");
        }
        let mut hidden = CopyProblems::default();
        hidden.add(problem(COPY_PROBLEMS_BYTES_MAX + 1, CopyProblemReason::Jj));
        assert!(hidden.lost().unwrap().contains("too long"));
    }

    #[test]
    fn a_reason_is_shown_as_it_is_encoded() {
        for reason in [
            CopyProblemReason::NoContent,
            CopyProblemReason::UnsupportedName,
            CopyProblemReason::TooLarge,
            CopyProblemReason::Unreadable,
            CopyProblemReason::OtherMount,
            CopyProblemReason::Jj,
            CopyProblemReason::Changing,
            CopyProblemReason::NotStoredHere,
            CopyProblemReason::Kept,
        ] {
            assert_eq!(serde_json::to_value(reason).unwrap(), reason.to_string());
        }
    }

    #[test]
    fn a_file_whose_content_is_lost_is_named_before_a_socket() {
        let mut problems = CopyProblems::default();
        for _ in 0..COPY_PROBLEMS_MAX {
            problems.add(problem(100, CopyProblemReason::NoContent));
        }
        problems.add(problem(1, CopyProblemReason::Unreadable));
        assert_eq!(problems.named().len(), COPY_PROBLEMS_MAX);
        let last = problems.named().last().map(|problem| problem.reason);
        assert_eq!(last, Some(CopyProblemReason::Unreadable));
        // A long name takes the room of several, and only of those.
        problems.add(problem(
            COPY_PROBLEMS_BYTES_MAX - 1,
            CopyProblemReason::TooLarge,
        ));
        assert_eq!(problems.named().len(), 2);
        problems.add(problem(2, CopyProblemReason::Changing));
        assert_eq!(problems.named().len(), 2);
        assert_eq!(problems.count(), COPY_PROBLEMS_MAX as u64 + 3);
    }

    #[test]
    fn only_what_has_no_content_or_no_place_lets_a_flush_succeed() {
        let all = [
            ("no-content", false),
            ("unsupported-name", true),
            ("too-large", true),
            ("unreadable", true),
            ("other-mount", true),
            ("jj", true),
            ("changing", true),
            ("not-stored-here", false),
            ("kept", true),
        ];
        for (name, loses_content) in all {
            let json = format!(r#"{{"path":"a","reason":"{name}"}}"#);
            let problem: CopyProblem = serde_json::from_str(&json).unwrap();
            assert_eq!(serde_json::to_string(&problem).unwrap(), json);
            assert_eq!(problem.reason.loses_content(), loses_content, "{name}");
        }
        assert!(serde_json::from_str::<CopyProblem>(r#"{"path":"a","reason":"x"}"#).is_err());
    }
}
