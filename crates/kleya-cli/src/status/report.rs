//! What `kleya status` says of one host, also as an item of its JSON document.

use super::hosts::{Machine, THIS_HOST};
use kleya_core::{limits::REMOTE_REASON_CHARS_MAX, util::abridged};
use node_core::health::NodeHealth;
use serde::Serialize;
use space_core::model::{DurabilityStatus, SpaceName};

/// What needs attention.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum ProblemKind {
    /// A volume is nearly full.
    Disk,
    /// The memory is nearly full.
    Memory,
    /// Access to a Space ends soon, or has ended.
    AccessEnds,
    /// The credentials for the MCP servers of a Library end soon, or have ended.
    CredentialsEnd,
    /// A Space has taken in nothing complete from its bucket for a while, or the bucket lacks
    /// commits.
    Bucket,
    /// Edits are not stored, or need a decision.
    Edits,
    /// A Space is not mounted where it should be.
    Mount,
    /// A daemon is of another build, and refuses commands.
    Revision,
    /// A Node refuses programs, for example because its first boot has failed.
    NotReady,
    /// A Node cannot run programs, because `kleya-noded` is not there.
    NodesStopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct Problem {
    pub(super) kind: ProblemKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) space: Option<SpaceName>,
    pub(super) text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum HostState {
    Ok,
    Problem,
    Unknown,
}

impl HostState {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Problem => "problem",
            Self::Unknown => "unknown",
        }
    }
}

/// One Space on a host. An absent value is not known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(super) struct SpaceReport {
    pub(super) space: SpaceName,
    /// Build of its daemon.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) revision: Option<String>,
    /// Whether its daemon runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) running: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) mounted: Option<bool>,
    /// End of the grant, in Unix seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) expires_at: Option<u64>,
    /// Whether the host has no access and keeps a local store.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) store_retained: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) durability: Option<DurabilityStatus>,
}

impl SpaceReport {
    pub(super) const fn new(space: SpaceName, revision: Option<String>) -> Self {
        Self {
            space,
            revision,
            running: None,
            mounted: None,
            expires_at: None,
            store_retained: None,
            durability: None,
        }
    }
}

/// One item of `kleya status --json`, apart from `state`, which follows from the rest.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct HostStatus {
    pub(super) host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) host_id: Option<String>,
    /// Other names under which this host has paired the same machine.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) other_names: Vec<String>,
    pub(super) is_this_host: bool,
    pub(super) problems: Vec<Problem>,
    /// What could not be asked, and why.
    pub(super) unknown: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) kleyad_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) health: Option<NodeHealth>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) noded_revision: Option<String>,
    pub(super) spaces: Vec<SpaceReport>,
}

impl HostStatus {
    fn named(host: String, host_id: Option<String>) -> Self {
        assert_ne!(host, "");
        Self {
            is_this_host: host_id.is_none(),
            host,
            host_id,
            other_names: Vec::new(),
            problems: Vec::new(),
            unknown: Vec::new(),
            kleyad_revision: None,
            health: None,
            noded_revision: None,
            spaces: Vec::new(),
        }
    }

    pub(super) fn of_this_host() -> Self {
        Self::named(THIS_HOST.to_owned(), None)
    }

    /// The report of `machine` under its name number `index`.
    pub(super) fn of_node(machine: &Machine, index: usize) -> Self {
        let paired = &machine.names()[index];
        let host_id = paired.binding.host_id.clone();
        let mut host = Self::named(paired.name.clone(), Some(host_id));
        host.other_names = machine.names_beside(&paired.name);
        host
    }

    /// The report of a Node whose binding cannot be read.
    pub(super) fn unreadable(host_id: &str) -> Self {
        let mut host = Self::named(host_id.to_owned(), Some(host_id.to_owned()));
        host.unknown(
            "was not asked, because the record of its pairing on this host cannot be read. \
             'kleya node enroll --help' says how to pair it again"
                .to_owned(),
        );
        host
    }

    pub(super) fn state(&self) -> HostState {
        if !self.problems.is_empty() {
            HostState::Problem
        } else if !self.unknown.is_empty() {
            HostState::Unknown
        } else {
            HostState::Ok
        }
    }

    pub(super) fn problem(&mut self, kind: ProblemKind, text: String) {
        assert_ne!(text, "");
        self.problems.push(Problem {
            kind,
            space: None,
            text,
        });
    }

    pub(super) fn space_problem(&mut self, kind: ProblemKind, space: &SpaceName, text: &str) {
        assert_ne!(text, "");
        self.problems.push(Problem {
            kind,
            space: Some(space.clone()),
            text: format!("space '{space}': {text}"),
        });
    }

    pub(super) fn unknown(&mut self, text: String) {
        assert_ne!(text, "");
        self.unknown.push(text);
    }

    pub(super) fn space_unknown(&mut self, space: &SpaceName, text: &str) {
        self.unknown(format!("space '{space}': {text}"));
    }
}

/// At most [`REMOTE_REASON_CHARS_MAX`] characters of a text that a daemon has written. One that says
/// nothing is called that, so that a line never ends in the middle.
pub(super) fn cut(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return "no reason given".to_owned();
    }
    abridged(text, REMOTE_REASON_CHARS_MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_of_another_host_is_cut_after_200_characters() {
        assert_eq!(REMOTE_REASON_CHARS_MAX, 200);
        for (length, kept) in [(1, 1), (199, 199), (200, 200), (201, 200), (9_000, 200)] {
            assert_eq!(cut(&"é".repeat(length)).chars().count(), kept);
        }
        for blank in ["", " \t\n"] {
            assert_eq!(cut(blank), "no reason given");
        }
    }

    #[test]
    fn a_problem_wins_over_what_is_unknown() {
        let mut host = HostStatus::of_this_host();
        assert_eq!(host.state(), HostState::Ok);
        host.unknown("x".into());
        assert_eq!(host.state(), HostState::Unknown);
        host.problem(ProblemKind::Disk, "full".into());
        assert_eq!(host.state(), HostState::Problem);
    }
}
