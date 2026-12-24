//! Which hosts have stored something that will count after a recovery, although nothing shows
//! that they had access then.
//!
//! The lost record may have revoked any of them before. Only the owner can tell, so
//! "Replacing a lost access record" in `06-ipc-and-daemon.md` has the owner decide about each.

use super::{
    generations::{key_id_of, Generations},
    survey::read_one,
};
use crate::packlets::{all_done, is_damage, lock, Reader};
use space_core::{
    authority::RecordAuthority,
    crypto::s3_keys,
    limits::{ACCESS_WRITINGS_MAX, RECOVER_READS_MAX},
    model::{ClaimState, IrohEndpointId, KeyId, SpaceGrant, UnprovenWriter},
    ports::{ObjectStore, StoredRecord},
    Result, SpaceError,
};
use std::{
    collections::BTreeMap,
    sync::{Mutex, PoisonError},
};

/// One accepted record of a host.
struct Written {
    key: String,
    grant: SpaceGrant,
    /// Generation that it was sealed under.
    key_id: KeyId,
    stored_at: u64,
}

/// What the records read so far say about each host.
struct Writers {
    /// The generation whose keys show that a host had access until the end, if there is one.
    newest: Option<KeyId>,
    /// `None` for a host that had access until then.
    hosts: BTreeMap<IrohEndpointId, Option<UnprovenWriter>>,
}

/// List the hosts about which the owner has to decide, by their ID. `authority` judges as the
/// new record will.
///
/// A host still had access under the lost record if it stored something under that record's keys,
/// and its grant does not say that this record had revoked it. If several records are lost, no
/// order between them can be proven, because whoever can write to the bucket can change the
/// store's time of an object by copying it. Then nothing shows that a host had access.
pub(super) async fn unproven(
    store: &dyn ObjectStore,
    authority: &RecordAuthority<'_>,
    generations: &Generations,
    lost: &[KeyId],
) -> Result<Vec<UnprovenWriter>> {
    let newest = match lost {
        [only] => Some(*only),
        _ => None,
    };
    let writers = Mutex::new(Writers {
        newest,
        hosts: BTreeMap::new(),
    });
    let mut keys: Vec<String> = generations.record_keys().cloned().collect();
    keys.push(s3_keys::git_refs_snap().to_owned());
    let unread = Mutex::new(keys);
    let read_next = || async {
        loop {
            let next = lock(&unread).pop();
            let Some(key) = next else {
                return Ok(());
            };
            let Some(Ok(stored)) = read_one(store, &key).await? else {
                continue;
            };
            match judge(authority, key, &stored) {
                Ok(Some(written)) => lock(&writers).add(written),
                Ok(None) => {}
                // What is refused now does not count later either.
                Err(err) if is_damage(&err) => {}
                Err(err) => return Err(err),
            }
        }
    };
    let readers = (0..RECOVER_READS_MAX).map(|_| -> Reader<'_> { Box::pin(read_next()) });
    all_done(readers.collect()).await?;
    assert!(lock(&unread).is_empty());
    let writers = writers.into_inner().unwrap_or_else(PoisonError::into_inner);
    let unproven: Vec<UnprovenWriter> = writers.hosts.into_values().flatten().collect();
    if unproven.len() > ACCESS_WRITINGS_MAX {
        return Err(SpaceError::Validation {
            reason: format!(
                "{} hosts have stored records, more than {ACCESS_WRITINGS_MAX}",
                unproven.len()
            ),
        });
    }
    Ok(unproven)
}

impl Writers {
    fn add(&mut self, written: Written) {
        let endpoint_id = written.grant.member;
        if endpoint_id.is_command() {
            return;
        }
        let had_access =
            |last: KeyId| written.key_id == last && !written.grant.revocations.contains(&last);
        if self.newest.is_some_and(had_access) {
            self.hosts.insert(endpoint_id, None);
            return;
        }
        // The presence of a host means nothing any more once its grant has ended.
        if written.key.starts_with(s3_keys::PEERS_PREFIX) {
            return;
        }
        let first = || {
            Some(UnprovenWriter {
                endpoint_id,
                objects: 0,
                last_stored_at: 0,
                example: String::new(),
            })
        };
        let Some(writer) = self.hosts.entry(endpoint_id).or_insert_with(first) else {
            return;
        };
        writer.objects += 1;
        if (written.stored_at, &written.key) >= (writer.last_stored_at, &writer.example) {
            (writer.last_stored_at, writer.example) = (written.stored_at, written.key);
        }
        assert!(writer.objects > 0 && !writer.example.is_empty());
    }
}

/// Accept one record. `None` if the root key signed it, or if nobody goes by its signer.
///
/// A commit attestation counts through its certificate, which is judged itself. The manifest is
/// the owner's, a Git lock ages in seconds, and a released claim claims nothing.
fn judge(
    authority: &RecordAuthority<'_>,
    key: String,
    stored: &StoredRecord,
) -> Result<Option<Written>> {
    let kind = key.rsplit_once('/').map_or("", |(kind, _)| kind);
    let grant = match kind {
        "leases" => authority.lease(&key, stored)?.into_record().grant,
        "roots" => authority.slice_root(&key, stored)?.into_record().grant,
        "quarantine" => authority.quarantine(&key, stored)?.into_record().grant,
        "refs/op_heads" => authority.op_head(&key, stored)?.into_record().grant,
        "refs/claims" => {
            let claim = authority.claim(&key, stored)?.into_record();
            (claim.state == ClaimState::Held).then_some(claim.grant)
        }
        "commits/certs" => authority.commit_cert(&key, stored)?.into_record().grant,
        "peers" => authority.peer_presence(&key, stored)?.into_record().grant,
        _ if key == s3_keys::git_refs_snap() => authority.git_refs(stored)?.header.grant,
        _ => None,
    };
    let Some(grant) = grant else {
        return Ok(None);
    };
    let key_id = key_id_of(&key, &stored.bytes)?;
    Ok(Some(Written {
        key,
        grant,
        key_id,
        stored_at: stored.stored_at_unix,
    }))
}
