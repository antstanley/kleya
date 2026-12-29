//! What a new record says when every copy of an older one is lost.
//!
//! The lost record's revocations are lost with it. The new record therefore ends every grant
//! that was given before it, whoever has it, and nobody gets the new keys without a new grant.

use crate::{
    crypto::SpaceDomainKeys,
    error::{Result, SpaceError},
    limits::{ACCESS_REMOVED_MAX, ACCESS_REVOCATIONS_MAX, KEY_GENERATIONS_MAX},
    model::{KeyId, MemberRevocation, RemovedMember},
};

const _: () = assert!(ACCESS_REMOVED_MAX < ACCESS_REVOCATIONS_MAX);

/// Generations whose records are lost, and lost revocations that the owner remembers.
#[derive(Debug, Clone, Copy, Default)]
pub struct AccessRecovery<'a> {
    /// Generations that no known record lists and that something stored opens under, in the order
    /// in which they came into use.
    pub found: &'a [KeyId],
    /// Members that had lost access, with the time when they did.
    pub removed: &'a [RemovedMember],
}

impl AccessRecovery<'_> {
    /// The entries that the record `key_id` adds. Everybody's grants end at `ended_at`.
    pub(super) fn entries(
        &self,
        keys: &SpaceDomainKeys,
        key_id: KeyId,
        ended_at: u64,
    ) -> Vec<MemberRevocation> {
        assert_ne!(key_id, KeyId::FIRST);
        let everyone = MemberRevocation {
            member: None,
            key_id,
            revoked_at: ended_at,
        };
        let removed = self.removed.iter().map(|removed| MemberRevocation {
            member: Some(keys.endpoint_token(&removed.endpoint_id)),
            key_id,
            revoked_at: removed.revoked_at,
        });
        let entries: Vec<_> = std::iter::once(everyone).chain(removed).collect();
        assert_eq!(entries.len(), self.removed.len() + 1);
        entries
    }

    /// Check what the owner restates against the store's time `now`.
    pub fn check_removed(&self, now: u64) -> Result<()> {
        RemovedMember::validate_all(self.removed)?;
        let later = self.removed.iter().find(|removed| removed.revoked_at > now);
        later.map_or(Ok(()), |removed| {
            Err(SpaceError::Validation {
                reason: format!(
                    "the revocation of {} is given a time that is not before the start of the search",
                    removed.endpoint_id
                ),
            })
        })
    }

    /// Fail unless a record with `replaces` generations before it and `known` revocations has
    /// room for the new entries and, afterwards, for one entry of each generation still to come.
    pub(super) fn check_room(&self, replaces: usize, known: usize) -> Result<()> {
        assert!(replaces < KEY_GENERATIONS_MAX);
        let to_come = KEY_GENERATIONS_MAX - 1 - replaces;
        if known + self.removed.len() + 1 + to_come > ACCESS_REVOCATIONS_MAX {
            return Err(SpaceError::Validation {
                reason: format!(
                    "the access record has no room for {} more revocations; name fewer removed \
                     members, or copy the files of this Space to a new one",
                    self.removed.len() + 1
                ),
            });
        }
        Ok(())
    }
}
