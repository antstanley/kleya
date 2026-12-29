//! What `kleya space recover --shared` finds and proposes.

use super::{
    root_mark::{RootMark, SharedSlice},
    worker::{PlanSource, RecordFailureReason},
    Blake3Digest, IrohEndpointId,
};
use crate::{crypto::canonical_cbor, error::Result, limits::RECOVER_LOST_FILES_MAX};
use serde::{Deserialize, Serialize};

/// Why the root of a shared slice is replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RootFailureReason {
    /// No root is stored.
    Missing,
    /// Only the storage time disagrees with the root's own time.
    Time,
    /// The object was written by a multipart upload.
    Multipart,
    /// The grant was not live at the root's time, or is limited to workspaces.
    Grant,
    /// The object cannot be opened or verified.
    Invalid,
    /// The root does not pass a mark.
    RolledBack,
    /// The snapshot that the root names, or a part of it, is not completely stored.
    Incomplete,
    /// The root was stored after its writer's access was revoked.
    Revoked,
    /// The root passes, but `union-cas` goes back behind it, and with it the objects that the
    /// refs of this root need.
    OlderObjects,
}

impl RootFailureReason {
    /// Written form used in messages and on the wire.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Time => RecordFailureReason::Time.as_str(),
            Self::Multipart => RecordFailureReason::Multipart.as_str(),
            Self::Grant => RecordFailureReason::Grant.as_str(),
            Self::Invalid => RecordFailureReason::Invalid.as_str(),
            Self::RolledBack => RecordFailureReason::RolledBack.as_str(),
            Self::Incomplete => RecordFailureReason::Incomplete.as_str(),
            Self::Revoked => RecordFailureReason::Revoked.as_str(),
            Self::OlderObjects => "older-objects",
        }
    }
}

impl From<RecordFailureReason> for RootFailureReason {
    fn from(reason: RecordFailureReason) -> Self {
        match reason {
            RecordFailureReason::Time => Self::Time,
            RecordFailureReason::Multipart => Self::Multipart,
            RecordFailureReason::Grant => Self::Grant,
            RecordFailureReason::Invalid => Self::Invalid,
            RecordFailureReason::RolledBack => Self::RolledBack,
            RecordFailureReason::Incomplete => Self::Incomplete,
            RecordFailureReason::Revoked => Self::Revoked,
        }
    }
}

/// Complete snapshot of a shared slice that is newer than the one a plan restores.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewerRoot {
    /// Creation time in its header.
    pub created_at: u64,
    /// Host that wrote it.
    pub author: IrohEndpointId,
    /// The mark that selects it, given with `--mark` after the name of the slice.
    pub mark: RootMark,
}

/// What `recover --shared` would do with one root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootPlan {
    /// Slice of the root.
    pub slice: SharedSlice,
    /// Why the stored root is replaced.
    pub reason: RootFailureReason,
    /// Where `base_snapshot` comes from.
    pub source: PlanSource,
    /// Newest mark by which the root was judged. `None` if neither this host nor the operator
    /// has one, so that a newer root may have existed that nothing here tells of.
    #[serde(deserialize_with = "Option::deserialize")]
    pub mark: Option<RootMark>,
    /// Snapshot to restore. `None` if there is none, or if the slice becomes empty.
    #[serde(deserialize_with = "Option::deserialize")]
    pub base_snapshot: Option<Blake3Digest>,
    /// `seq` in its header.
    #[serde(deserialize_with = "Option::deserialize")]
    pub base_seq: Option<u64>,
    /// Creation time in the same header.
    #[serde(deserialize_with = "Option::deserialize")]
    pub base_created_at: Option<u64>,
    /// Host that wrote `base_snapshot`.
    #[serde(deserialize_with = "Option::deserialize")]
    pub base_author: Option<IrohEndpointId>,
    /// Newest complete snapshot, if it is newer than `base_snapshot`.
    #[serde(deserialize_with = "Option::deserialize")]
    pub newer: Option<NewerRoot>,
    /// Snapshot that has lost files.
    #[serde(deserialize_with = "Option::deserialize")]
    pub lost_from: Option<Blake3Digest>,
    /// Files lost from it by their path in the mount, up to `RECOVER_LOST_FILES_MAX` and
    /// `RECOVER_LOST_BYTES_MAX`.
    pub lost_files: Vec<String>,
    /// Number of lost files, including those not listed.
    pub lost_files_total: u64,
    /// Parts of its listing that are gone. The files that they listed are not known.
    pub lost_parts: u64,
    /// Digest over the paths of all lost files.
    #[serde(deserialize_with = "Option::deserialize")]
    pub lost_digest: Option<Blake3Digest>,
    /// `ETag` of the stored object.
    #[serde(deserialize_with = "Option::deserialize")]
    pub root_etag: Option<String>,
}

impl RootPlan {
    /// Whether the plan keeps to its limits and says nothing that contradicts itself.
    #[must_use]
    pub fn is_plausible(&self) -> bool {
        let listed = self.lost_files.len();
        let counted = u64::try_from(listed).is_ok_and(|listed| listed <= self.lost_files_total);
        let restores = matches!(
            self.source,
            PlanSource::Mark | PlanSource::Store | PlanSource::Other
        );
        listed <= RECOVER_LOST_FILES_MAX && counted && restores == self.base_snapshot.is_some()
    }

    /// Whether carrying the plan out leaves something behind.
    #[must_use]
    pub const fn loses(&self) -> bool {
        self.lost_files_total > 0 || self.lost_parts > 0
    }
}

/// Digest of the plans that the operator confirms. The worker writes only if the plans that it
/// makes under the lock have the same one.
pub fn root_plans_digest(plans: &[RootPlan]) -> Result<Blake3Digest> {
    assert!(plans.len() <= SharedSlice::ALL.len());
    Ok(Blake3Digest::hash(&canonical_cbor(&plans)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan() -> RootPlan {
        let digest = Blake3Digest::hash(b"snapshot");
        RootPlan {
            slice: SharedSlice::UnionCas,
            reason: RootFailureReason::Missing,
            source: PlanSource::Other,
            mark: None,
            base_snapshot: Some(digest),
            base_seq: Some(4),
            base_created_at: Some(1_760_000_000),
            base_author: Some(IrohEndpointId::from_bytes([7; 32])),
            newer: None,
            lost_from: None,
            lost_files: Vec::new(),
            lost_files_total: 0,
            lost_parts: 0,
            lost_digest: None,
            root_etag: None,
        }
    }

    #[test]
    fn a_plan_has_a_base_exactly_if_it_restores_one() {
        assert!(plan().is_plausible());
        for source in [PlanSource::Empty, PlanSource::None] {
            let mut plan = plan();
            plan.source = source;
            assert!(!plan.is_plausible());
            plan.base_snapshot = None;
            assert!(plan.is_plausible());
        }
    }

    #[test]
    fn a_plan_lists_at_most_its_limit_and_counts_the_rest() {
        for (listed, total, plausible) in [
            (RECOVER_LOST_FILES_MAX - 1, RECOVER_LOST_FILES_MAX - 1, true),
            (RECOVER_LOST_FILES_MAX, RECOVER_LOST_FILES_MAX + 5, true),
            (
                RECOVER_LOST_FILES_MAX + 1,
                RECOVER_LOST_FILES_MAX + 1,
                false,
            ),
            (2, 1, false),
        ] {
            let mut plan = plan();
            plan.lost_files = vec!["shared/a".into(); listed];
            plan.lost_files_total = total as u64;
            assert_eq!(plan.is_plausible(), plausible, "{listed} of {total}");
        }
    }

    #[test]
    fn a_reason_is_written_as_on_the_wire() {
        for reason in [
            RootFailureReason::Missing,
            RootFailureReason::Time,
            RootFailureReason::Multipart,
            RootFailureReason::Grant,
            RootFailureReason::Invalid,
            RootFailureReason::RolledBack,
            RootFailureReason::Incomplete,
            RootFailureReason::Revoked,
            RootFailureReason::OlderObjects,
        ] {
            let sent = serde_json::to_value(reason).unwrap();
            assert_eq!(sent, reason.as_str());
        }
    }

    #[test]
    fn everything_in_a_plan_is_confirmed() {
        let first = root_plans_digest(&[plan()]).unwrap();
        assert_eq!(root_plans_digest(&[plan()]).unwrap(), first);
        let mut other = plan();
        other.lost_parts = 1;
        assert!(other.loses() && !plan().loses());
        let mut files_only = plan();
        files_only.lost_files_total = 1;
        assert!(files_only.loses());
        assert_ne!(root_plans_digest(&[other]).unwrap(), first);
        assert_ne!(root_plans_digest(&[plan(), plan()]).unwrap(), first);
    }
}
