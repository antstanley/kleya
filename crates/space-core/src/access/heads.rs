//! The access records that a machine with the root key has to deal with.

use super::{
    state::{conflict, open_older},
    AccessOrder, AccessRecovery, AccessState, KnownAccess, Revocations, StoredAccess,
    VerifiedAccess,
};
use crate::{
    crypto::SpaceDomainKeys,
    error::Result,
    limits::ACCESS_BRANCHES_MAX,
    model::{AccessLease, KeyId, LeaseMark, SpaceGrant, WorkspaceName},
    ports::PutCondition,
};
use std::collections::BTreeMap;

/// The records left when each one that another replaces is set aside.
///
/// None in the first generation, one normally, and several while records are in conflict: the
/// stored one first, then the local copy, then the held ones by their ID.
#[derive(Debug, Clone)]
pub struct AccessHeads {
    records: Vec<VerifiedAccess>,
    left_out: usize,
    /// Of every record that is left, including those beyond the limit.
    revocations: Revocations,
}

impl AccessHeads {
    /// Join the local copy, the stored record and the held ones.
    #[must_use]
    pub fn join(
        local: Option<&VerifiedAccess>,
        stored: Option<&VerifiedAccess>,
        held: &[VerifiedAccess],
        keys: &SpaceDomainKeys,
    ) -> Self {
        let mut others: Vec<&VerifiedAccess> = held.iter().collect();
        others.sort_by_key(|record| *record.key_id().as_bytes());
        let mut candidates: Vec<&VerifiedAccess> = Vec::new();
        for record in stored.into_iter().chain(local).chain(others) {
            if !candidates.iter().any(|c| c.key_id() == record.key_id()) {
                candidates.push(record);
            }
        }
        let is_replaced = |record: &VerifiedAccess| {
            candidates.iter().any(|other| {
                VerifiedAccess::compare(Some(other), Some(record)) == AccessOrder::Newer
            })
        };
        let mut records: Vec<VerifiedAccess> = candidates
            .iter()
            .filter(|record| !is_replaced(record))
            .map(|record| (*record).clone())
            .collect();
        assert_eq!(records.is_empty(), candidates.is_empty());
        let revocations = Revocations::of_all(&records, keys);
        let left_out = records.len().saturating_sub(ACCESS_BRANCHES_MAX);
        records.truncate(ACCESS_BRANCHES_MAX);
        Self {
            records,
            left_out,
            revocations,
        }
    }

    /// The records, at most `ACCESS_BRANCHES_MAX`.
    #[must_use]
    pub fn records(&self) -> &[VerifiedAccess] {
        &self.records
    }

    /// Number of further records in conflict that one command cannot replace.
    #[must_use]
    pub const fn left_out(&self) -> usize {
        self.left_out
    }

    /// Whether more than one record is left.
    #[must_use]
    pub fn in_conflict(&self) -> bool {
        self.records.len() > 1
    }

    /// Whether `key_ids` are the generations of exactly these records.
    #[must_use]
    pub fn are_exactly(&self, key_ids: &[KeyId]) -> bool {
        key_ids.len() == self.records.len()
            && self.records.iter().all(|r| key_ids.contains(&r.key_id()))
    }

    /// Whether one of the records is of the generation `key_id` or replaces it.
    #[must_use]
    pub fn includes(&self, key_id: &KeyId) -> bool {
        *key_id == KeyId::FIRST || self.records.iter().any(|r| r.includes(key_id))
    }

    /// Every generation that the records start or replace, each once and after those that its own
    /// record replaces.
    #[must_use]
    pub fn generations(&self) -> Vec<KeyId> {
        let mut listed = vec![KeyId::FIRST];
        for key_id in self.records.iter().flat_map(|r| &r.record().replaces) {
            if !listed.contains(key_id) {
                listed.push(*key_id);
            }
        }
        listed.extend(self.records.iter().map(VerifiedAccess::key_id));
        listed
    }

    /// The revocations of all the records together.
    #[must_use]
    pub const fn revocations(&self) -> &Revocations {
        &self.revocations
    }

    /// Bind the revocations to the object that `access.signed` is now.
    #[must_use]
    pub fn known(&self, etag: Option<String>) -> KnownAccess {
        KnownAccess::new(self.revocations.clone(), etag)
    }

    /// The same records, judged as if one that carries out `recovery` had replaced them: every
    /// grant that exists has ended, and what was stored until `ended_at` counts.
    ///
    /// `key_id` is an ID that no grant can list.
    #[must_use]
    pub fn after(
        &self,
        recovery: &AccessRecovery<'_>,
        key_id: KeyId,
        ended_at: u64,
        keys: &SpaceDomainKeys,
    ) -> Self {
        assert!(!self.includes(&key_id));
        let entries = recovery.entries(keys, key_id, ended_at);
        Self {
            records: self.records.clone(),
            left_out: self.left_out,
            revocations: self.revocations.with(entries),
        }
    }

    /// The only record, as the state to follow. Fails while records are in conflict.
    pub fn single(&self, keys: &SpaceDomainKeys) -> Result<AccessState> {
        if self.in_conflict() {
            return Err(conflict());
        }
        let state = AccessState::of_single(self.records.first().cloned(), keys);
        assert_eq!(state.record(), self.records.first());
        Ok(state)
    }

    /// Open the details of every record. `keys` hold the generation of each.
    ///
    /// Returns keys that also hold every generation that the records replace, and the last good
    /// leases that they keep, of which the newest counts for each workspace.
    pub fn open_details(
        &self,
        mut keys: SpaceDomainKeys,
    ) -> Result<(SpaceDomainKeys, Vec<AccessLease>)> {
        let mut newest: BTreeMap<WorkspaceName, LeaseMark> = BTreeMap::new();
        for record in &self.records {
            let (older, leases) = open_older(&keys, record.record())?;
            keys.add_generations(older);
            for AccessLease { workspace, mark } in leases {
                let kept = newest.entry(workspace).or_insert(mark);
                if mark.is_newer_than(kept) {
                    *kept = mark;
                }
            }
        }
        assert!(self.records.iter().all(|r| keys.holds(&r.key_id())));
        let leases = newest.into_iter();
        let leases = leases.map(|(workspace, mark)| AccessLease { workspace, mark });
        Ok((keys, leases.collect()))
    }

    /// The revocations of each record by itself, while several are in conflict.
    #[must_use]
    pub fn each(&self, keys: &SpaceDomainKeys) -> Vec<Self> {
        let records = self.records.iter();
        records
            .map(|record| Self::join(None, Some(record), &[], keys))
            .collect()
    }

    /// The only record and the condition for storing it, if the store has another one or none.
    #[must_use]
    pub fn put_back(&self, stored: &StoredAccess) -> Option<(&VerifiedAccess, PutCondition)> {
        let [record] = self.records.as_slice() else {
            return None;
        };
        let has_it = stored
            .record()
            .is_some_and(|s| s.key_id() == record.key_id());
        (!has_it).then(|| (record, stored.replace_condition()))
    }

    /// Whether a grant is live at the store's time `now`.
    #[must_use]
    pub fn is_live(&self, grant: &SpaceGrant, now: u64) -> bool {
        now < grant.expires_at && self.revocations.ended_at(grant).is_none()
    }
}
