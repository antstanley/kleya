//! Time at which a signed record is judged: the store's, never the host's.
//!
//! A [`RecordTime`] can be built only from a [`StoredRecord`], from a [`StoreTime`] that a
//! writer has just sampled, or, for a `CommitAttestation` only, from the daemon's estimate of
//! the store's time. A writer that finds a lease it signed itself also knows when it did so.

use crate::{
    access::KnownAccess,
    crypto::s3_keys,
    error::{RecordTimeReason, Result, SpaceError},
    limits::RECORD_TIME_SKEW_SECONDS,
    model::{SpaceGrant, StoreCopyWindow},
    ports::{ConditionalObject, ObjectMeta, ObjectStore, StoredRecord},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Basis {
    /// Modification time of the stored object.
    Stored { at_unix: u64, copied: bool },
    /// Store time sampled by the writer that has just signed the record.
    Sampled { at_unix: u64 },
    /// Estimate of the store's time while the store cannot be reached.
    Estimated,
}

/// Time against which the timestamp inside one signed record is checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordTime {
    key: String,
    basis: Basis,
}

impl RecordTime {
    /// Judge the record at `key` by the store's time for the object.
    ///
    /// `store_copies` are the windows of the verified manifest of this Space.
    #[must_use]
    pub fn stored(key: &str, record: &StoredRecord, store_copies: &[StoreCopyWindow]) -> Self {
        Self::received(key, record.stored_at_unix, store_copies)
    }

    /// Like [`RecordTime::stored`], for a listed object. Only a snapshot is judged so.
    #[must_use]
    pub fn listed(object: &ObjectMeta, store_copies: &[StoreCopyWindow]) -> Self {
        Self::received(&object.key, object.stored_at_unix, store_copies)
    }

    fn received(key: &str, at_unix: u64, store_copies: &[StoreCopyWindow]) -> Self {
        let copied = store_copies.iter().any(|window| window.covers(at_unix));
        Self {
            key: key.to_owned(),
            basis: Basis::Stored { at_unix, copied },
        }
    }

    /// Judge a `CommitAttestation` that this daemon signed from its estimate of the store's
    /// time and has not stored yet. Every other record is refused.
    #[must_use]
    pub fn estimated(key: &str) -> Self {
        Self {
            key: key.to_owned(),
            basis: Basis::Estimated,
        }
    }

    /// Object key of the record.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.key
    }

    /// Check the timestamp of any record except a `CommitAttestation`.
    pub fn check_record(&self, record_time: u64) -> Result<()> {
        let (at_unix, copied) = match self.basis {
            Basis::Stored { at_unix, copied } => (at_unix, copied),
            Basis::Sampled { at_unix } => (at_unix, false),
            Basis::Estimated => {
                return Err(SpaceError::Validation {
                    reason: format!("record '{}' needs the store's time", self.key),
                });
            }
        };
        let too_new = record_time > at_unix.saturating_add(RECORD_TIME_SKEW_SECONDS);
        let too_old = at_unix > record_time.saturating_add(RECORD_TIME_SKEW_SECONDS);
        if too_new || (too_old && !copied) {
            return Err(self.reject(RecordTimeReason::Skew {
                record_time,
                store_time: at_unix,
            }));
        }
        Ok(())
    }

    /// Check that the store had the record by `ended_at`, when the access record ended the grant
    /// behind it. There is no tolerance. Inside a copy window the record's own time counts.
    pub fn check_revocation(&self, record_time: u64, ended_at: Option<u64>) -> Result<()> {
        let Some(revoked_at) = ended_at else {
            return Ok(());
        };
        let time = match self.basis {
            Basis::Stored { copied: true, .. } => record_time,
            Basis::Stored { at_unix, .. } | Basis::Sampled { at_unix } => at_unix,
            // It has not been stored yet, so it never will be in time.
            Basis::Estimated => u64::MAX,
        };
        if time > revoked_at {
            return Err(self.reject(RecordTimeReason::Revoked { time, revoked_at }));
        }
        Ok(())
    }

    /// Check a `CommitAttestation` made at `created_at` under a certificate that is valid from
    /// `issued_at` until `expires_at`. It may wait in a journal before it is stored.
    pub fn check_attestation(
        &self,
        created_at: u64,
        issued_at: u64,
        expires_at: u64,
    ) -> Result<()> {
        if created_at < issued_at || created_at >= expires_at {
            return Err(self.reject(RecordTimeReason::OutsideValidity {
                record_time: created_at,
                issued_at,
                expires_at,
            }));
        }
        let (at_unix, copied) = match self.basis {
            Basis::Stored { at_unix, copied } => (at_unix, copied),
            Basis::Sampled { at_unix } => (at_unix, false),
            Basis::Estimated => return Ok(()),
        };
        if created_at > at_unix.saturating_add(RECORD_TIME_SKEW_SECONDS) {
            return Err(self.reject(RecordTimeReason::Skew {
                record_time: created_at,
                store_time: at_unix,
            }));
        }
        if !copied && attestation_too_late(at_unix, expires_at) {
            return Err(self.reject(RecordTimeReason::StoredTooLate {
                store_time: at_unix,
                expires_at,
            }));
        }
        Ok(())
    }

    fn reject(&self, reason: RecordTimeReason) -> SpaceError {
        SpaceError::RecordTimeRejected {
            key: self.key.clone(),
            reason,
        }
    }
}

/// Whether an attestation stored at `store_time` can no longer verify under a certificate that
/// expires at `expires_at`.
#[must_use]
pub const fn attestation_too_late(store_time: u64, expires_at: u64) -> bool {
    store_time > expires_at.saturating_add(RECORD_TIME_SKEW_SECONDS)
}

/// The store's current time, sampled by a writer immediately before it signs a record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StoreTime {
    at_unix: u64,
}

impl StoreTime {
    /// Ask `store` for its time, and whether `access.signed` is still the object in `access`.
    ///
    /// Fails with `AccessChanged` if it is not, so that no record is signed by a member that has
    /// been revoked or under keys that have been replaced.
    pub async fn sample(store: &dyn ObjectStore, access: &KnownAccess) -> Result<Self> {
        let reply = store
            .get_if_changed(s3_keys::access(), access.etag())
            .await?;
        let same = match reply.object {
            ConditionalObject::Unchanged => true,
            ConditionalObject::Absent => access.etag().is_none(),
            ConditionalObject::Found(found) => access.etag() == Some(found.etag.as_str()),
        };
        if !same {
            return Err(SpaceError::AccessChanged);
        }
        Ok(Self {
            at_unix: reply.store_time_unix,
        })
    }

    /// Ask `store` for its time without looking at the access record.
    ///
    /// Only for the two records that must be stored whatever the access record is: the presence
    /// with which an attach begins, and the end of a Git lock.
    pub async fn sample_only(store: &dyn ObjectStore, etag: Option<&str>) -> Result<Self> {
        let reply = store.get_if_changed(s3_keys::access(), etag).await?;
        Ok(Self::of_reply(reply.store_time_unix))
    }

    /// The store's time in a reply that was read for another purpose.
    #[must_use]
    pub const fn of_reply(store_time_unix: u64) -> Self {
        Self {
            at_unix: store_time_unix,
        }
    }

    /// The time at which this process sampled the store before it signed a record that it has
    /// recognised by its own signing key.
    pub(crate) const fn of_own_record(record_time: u64) -> Self {
        Self {
            at_unix: record_time,
        }
    }

    /// Unix seconds.
    #[must_use]
    pub const fn unix(self) -> u64 {
        self.at_unix
    }

    /// Choose the timestamp of a record that is about to be signed for `key`: the latest of the
    /// store's time, the grant's `issued_at`, and `not_before`.
    ///
    /// `not_before` comes from the record being replaced and is `None` if that record was
    /// refused. Refuses to date a record more than `RECORD_TIME_SKEW_SECONDS` ahead of the
    /// store, or under a grant that has expired by the store's time.
    pub fn date_record(
        self,
        key: &str,
        grant: Option<&SpaceGrant>,
        not_before: Option<u64>,
    ) -> Result<u64> {
        if let Some(expired) = grant.filter(|g| self.at_unix >= g.expires_at) {
            return Err(SpaceError::GrantExpired {
                expires_at: expired.expires_at,
                now: self.at_unix,
            });
        }
        let issued_at = grant.map_or(0, |g| g.issued_at);
        let record_time = self
            .at_unix
            .max(issued_at)
            .max(not_before.unwrap_or_default());
        self.record_time(key).check_record(record_time)?;
        assert!(record_time >= self.at_unix);
        Ok(record_time)
    }

    /// Judge a record that this writer has just signed, or one it still holds in memory.
    #[must_use]
    pub fn record_time(self, key: &str) -> RecordTime {
        RecordTime {
            key: key.to_owned(),
            basis: Basis::Sampled {
                at_unix: self.at_unix,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: u64 = 1_000_000;

    fn stored(stored_at_unix: u64, windows: &[StoreCopyWindow]) -> RecordTime {
        let record = StoredRecord {
            bytes: Vec::new(),
            etag: "\"e\"".into(),
            stored_at_unix,
        };
        RecordTime::stored("k", &record, windows)
    }

    #[test]
    fn skew_is_accepted_up_to_300_seconds_in_both_directions() {
        for (delta, accepted) in [(0, true), (299, true), (300, true), (301, false)] {
            let time = stored(AT, &[]);
            assert_eq!(time.check_record(AT + delta).is_ok(), accepted, "+{delta}");
            assert_eq!(time.check_record(AT - delta).is_ok(), accepted, "-{delta}");
            let sampled = StoreTime { at_unix: AT }.record_time("k");
            assert_eq!(sampled.check_record(AT + delta).is_ok(), accepted);
        }
        assert!(stored(u64::MAX, &[]).check_record(u64::MAX).is_ok());
    }

    #[test]
    fn copy_window_removes_only_the_lower_bound_and_only_inside_it() {
        let window = StoreCopyWindow {
            copied_after: AT,
            copied_before: AT + 10,
        };
        for (at, accepted) in [
            (AT - 1, false),
            (AT, true),
            (AT + 10, true),
            (AT + 11, false),
        ] {
            assert_eq!(stored(at, &[window]).check_record(5).is_ok(), accepted);
        }
        assert!(stored(AT, &[window]).check_record(AT + 300).is_ok());
        assert!(stored(AT, &[window]).check_record(AT + 301).is_err());
    }

    #[test]
    fn attestation_may_wait_until_300_seconds_after_the_certificate() {
        let (issued, expires) = (AT, AT + 1_000);
        let check = |at, created| stored(at, &[]).check_attestation(created, issued, expires);
        assert!(check(expires + 299, issued).is_ok());
        assert!(check(expires + 300, issued).is_ok());
        assert!(check(expires + 301, issued).is_err());
        assert!(check(issued, issued + 300).is_ok());
        assert!(check(issued, issued + 301).is_err());
        assert!(check(issued, issued - 1).is_err());
        assert!(check(expires, expires - 1).is_ok());
        assert!(check(expires, expires).is_err());
        let window = StoreCopyWindow {
            copied_after: expires + 5_000,
            copied_before: expires + 5_000,
        };
        assert!(stored(expires + 5_000, &[window])
            .check_attestation(issued, issued, expires)
            .is_ok());
    }

    #[test]
    fn a_revocation_has_no_tolerance_and_uses_the_record_time_only_in_a_copy() {
        let window = StoreCopyWindow {
            copied_after: AT,
            copied_before: AT + 10,
        };
        for (at, accepted) in [(AT - 1, true), (AT, true), (AT + 1, false)] {
            let sampled = StoreTime { at_unix: at }.record_time("k");
            for time in [stored(at, &[]), sampled] {
                assert_eq!(time.check_revocation(AT - 100, Some(AT)).is_ok(), accepted);
                assert!(time.check_revocation(AT - 100, None).is_ok());
            }
            let copied = stored(AT + 5, &[window]).check_revocation(at, Some(AT));
            assert_eq!(copied.is_ok(), accepted);
        }
        let estimate = RecordTime::estimated("k");
        assert!(estimate.check_revocation(AT, None).is_ok());
        assert!(estimate.check_revocation(AT, Some(u64::MAX - 1)).is_err());
    }

    #[test]
    fn an_estimate_judges_attestations_only() {
        let estimate = RecordTime::estimated("commits/sigs/x.sealed");
        assert!(estimate.check_attestation(AT, AT, AT + 1).is_ok());
        assert!(estimate.check_attestation(AT + 1, AT, AT + 1).is_err());
        assert!(estimate.check_record(AT).is_err());
    }
}
