//! Who is live in a Space, and which leases there are: every presence and every lease, judged
//! at one time of the store.

use crate::{
    packlets::{all_done, lock, Reader},
    worker::list_records,
};
use space_core::{
    access::{
        read_lease, read_presence, AccessHeads, FoundLease, LiveMembers, MemberFinding,
        StoredAccess,
    },
    authority::RecordAuthority,
    crypto::s3_keys,
    limits::RECOVER_READS_MAX,
    model::{EndpointToken, UndeliveredMember, UndeliveredReason},
    ports::{ObjectStore, StoredRecord},
    record_time::StoreTime,
    Result, SpaceError,
};
use std::sync::{Mutex, PoisonError};
use tracing::warn;

/// A record as it was read, or why the store's reply is not one.
pub(super) type ReadRecord = (String, Result<StoredRecord>);

/// One stored lease, and the object that it was read from.
pub(super) struct SurveyedLease {
    pub(super) found: FoundLease,
    pub(super) stored: Option<StoredRecord>,
}

/// Everything that a new access record depends on.
pub(super) struct Survey {
    pub(super) live: LiveMembers,
    pub(super) leases: Vec<SurveyedLease>,
    /// The store's time, read after everything else.
    pub(super) store_time: u64,
}

/// Read all presences and leases, and judge them by the revocations of `heads`.
///
/// `authority` holds the same revocations. Fails with `AccessChanged` if `access.signed` was
/// replaced before everything was read, and with the error of the store if a read fails.
/// `revoked` is about to lose access and does not count as a member.
pub(super) async fn survey(
    store: &dyn ObjectStore,
    authority: &RecordAuthority<'_>,
    heads: &AccessHeads,
    revoked: Option<EndpointToken>,
) -> Result<Survey> {
    let presences = read_all(store, s3_keys::PEERS_PREFIX).await?;
    let leases = read_all(store, "leases/").await?;
    let now = StoreTime::sample(store, authority.access).await?.unix();
    let mut findings = Vec::new();
    for (key, read) in &presences {
        match read {
            Ok(stored) => findings.extend(read_presence(authority, heads, key, stored, now)),
            Err(_) => findings.push(unreadable(key)),
        }
    }
    let mut surveyed = Vec::with_capacity(leases.len());
    for (key, read) in leases {
        let (found, stored) = match read {
            Ok(stored) => {
                let found = read_lease(authority, heads, &key, &stored, now);
                (found, Some(stored))
            }
            Err(err) => {
                let member = Some(unreadable(&key));
                let found = FoundLease {
                    key,
                    opened: None,
                    accepted: Err(err),
                    member,
                };
                (found, None)
            }
        };
        findings.extend(found.member.clone());
        surveyed.push(SurveyedLease { found, stored });
    }
    if heads.in_conflict() {
        name_ended_by_conflict(authority, heads, &presences, now);
    }
    Ok(Survey {
        live: LiveMembers::collect(authority, findings, revoked),
        leases: surveyed,
        store_time: now,
    })
}

fn unreadable(key: &str) -> MemberFinding {
    MemberFinding::Unusable(UndeliveredMember {
        key: key.to_owned(),
        endpoint_id: None,
        reason: UndeliveredReason::Unreadable,
    })
}

/// Say on stderr which members lose access because the records in conflict are joined: one of
/// them revokes the member, and another one, which lacks that, gave it the grant that it has.
fn name_ended_by_conflict(
    authority: &RecordAuthority<'_>,
    heads: &AccessHeads,
    presences: &[ReadRecord],
    now: u64,
) {
    assert!(heads.in_conflict());
    let branches = heads.each(authority.keys);
    for (key, read) in presences {
        let Ok(stored) = read else {
            continue;
        };
        if read_presence(authority, heads, key, stored, now).is_some() {
            continue;
        }
        let live_in = |branch: &AccessHeads| {
            let known = branch.known(None);
            let authority = authority.with_access(&known);
            match read_presence(&authority, branch, key, stored, now) {
                Some(MemberFinding::Presence { member, .. }) => Some(member.endpoint_id),
                _ => None,
            }
        };
        if let Some(endpoint) = branches.iter().find_map(live_in) {
            warn!(
                member = %endpoint,
                "one of the access records in conflict revokes this member; attach it again if \
                 it should have access"
            );
        }
    }
}

/// Read every record below `prefix`. One that is gone since it was listed is left out.
///
/// A record that the store has but that cannot be one is returned with the reason. Every other
/// failure ends the read, because a member could be missed.
pub(super) async fn read_all(store: &dyn ObjectStore, prefix: &str) -> Result<Vec<ReadRecord>> {
    let unread = Mutex::new(list_records(store, prefix).await?);
    let read = Mutex::new(Vec::new());
    let read_next = || async {
        loop {
            let next = lock(&unread).pop();
            let Some(key) = next else {
                return Ok(());
            };
            if let Some(record) = read_one(store, &key).await? {
                lock(&read).push((key, record));
            }
        }
    };
    let readers = (0..RECOVER_READS_MAX).map(|_| -> Reader<'_> { Box::pin(read_next()) });
    all_done(readers.collect()).await?;
    assert!(lock(&unread).is_empty());
    let mut read = read.into_inner().unwrap_or_else(PoisonError::into_inner);
    read.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(read)
}

/// Read one record. `None` if it is gone, and the reason if the object cannot be one.
pub(super) async fn read_one(
    store: &dyn ObjectStore,
    key: &str,
) -> Result<Option<Result<StoredRecord>>> {
    match store.get_record(key).await {
        Ok(stored) => Ok(stored.map(Ok)),
        Err(
            err @ (SpaceError::RecordTimeRejected { .. }
            | SpaceError::Serialization { .. }
            | SpaceError::PayloadTooLarge { .. }
            | SpaceError::Validation { .. }),
        ) => Ok(Some(Err(err))),
        Err(err) => Err(err),
    }
}

/// `ETag` of `access.signed`, as the store returned it.
pub(super) fn etag_of(stored: &StoredAccess) -> Option<String> {
    stored.etag().map(str::to_owned)
}
