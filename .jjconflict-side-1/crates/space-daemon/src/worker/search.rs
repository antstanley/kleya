//! `access-search`: the worker's part of `kleya space recover --lost-record`.
//!
//! "Replacing a lost access record" in `06-ipc-and-daemon.md` specifies it.

use super::{
    access::{access_changed, leases_to_keep, AccessContext},
    generations::Generations,
    survey::{etag_of, read_all, survey, SurveyedLease},
    writers::unproven,
};
use crate::{lease_marks::JointMarks, recover::reason_of};
use space_core::{
    access::{AccessHeads, AccessReading, AccessRecovery, StoredAccess},
    authority::RecordAuthority,
    crypto::{GenerationKeys, SpaceDomainKeys},
    limits::{
        ACCESS_UNOPENED_KEYS_BYTES_MAX, ACCESS_WRITINGS_MAX, RECORD_PUT_TIMEOUT_SECONDS,
        RECOVER_FAILURES_MAX, RECOVER_FAILURE_KEYS_BYTES_MAX,
    },
    model::{
        worker::{LeaseFailureReason, WorkerResponse},
        AccessFound, AccessLease, GenerationProof, IrohEndpointId, KeyId, LeaseMark, Overtaken,
        RemovedMember, SpaceAccess, SpaceGrant, StoreCopyWindow, StoredWriting, UnlistedGeneration,
        WorkspaceLease,
    },
    ports::{LeaseMarkStore, StoredRecord},
    record_time::StoreTime,
    Result, SpaceError,
};
use std::collections::BTreeSet;

/// What the CLI knows from an earlier reply and from its operator.
pub(super) struct SearchRequest<'a> {
    pub(super) copy: Option<SpaceAccess>,
    /// Keys of unlisted generations that are to be tested.
    pub(super) candidates: GenerationKeys,
    pub(super) removed: &'a [RemovedMember],
}

/// Find the generations whose access records are lost, and what the record that replaces them
/// depends on. Changes nothing.
pub(super) async fn access_search(
    context: &AccessContext<'_>,
    request: SearchRequest<'_>,
) -> Result<WorkerResponse> {
    let copy = request.copy.clone().map(|copy| context.verify(copy));
    let copy = copy.transpose()?;
    let stored = context.read_records(copy.as_ref()).await?;
    let (access, held) = (&stored.access, &stored.held);
    let heads = AccessHeads::join(copy.as_ref(), access.record(), held, &context.keys);
    // `access-read` puts a record back that the store lacks, and must have done so.
    let is_settled = heads.put_back(access).is_none();
    if !is_settled || !heads.are_exactly(&context.branch_ids) {
        return Ok(access_changed(&heads));
    }
    if heads.left_out() > 0 {
        return Err(SpaceError::Validation {
            reason: "too many access records are in conflict to say which ones are lost; run \
                     `kleya space rotate-keys` until there is no conflict"
                .into(),
        });
    }
    let search = Search { context, heads };
    match search.run(access, &request).await {
        Err(SpaceError::AccessChanged) => Ok(access_changed(&search.heads)),
        found => Ok(WorkerResponse::AccessFound(Box::new(found?))),
    }
}

struct Search<'a> {
    context: &'a AccessContext<'a>,
    heads: AccessHeads,
}

/// The keys that open what is stored, and what the known records keep.
struct Opened {
    keys: SpaceDomainKeys,
    kept: Vec<AccessLease>,
    /// Generations that were in use, the oldest first.
    proven: Vec<KeyId>,
}

impl Search<'_> {
    async fn run(&self, access: &StoredAccess, request: &SearchRequest<'_>) -> Result<AccessFound> {
        let (store, heads) = (self.context.store.as_ref(), &self.heads);
        let etag = etag_of(access);
        let before = heads.known(etag.clone());
        // Everything that the store had by the end of the second before this one is read below.
        // Later objects may be missed, so they must not count: the grants end then.
        let began = StoreTime::sample(store, &before).await?.unix();
        let ended_at = began.saturating_sub(1);
        recovery_of(&[], request).check_removed(ended_at)?;
        let generations = Generations::read(store, |id| heads.includes(id)).await?;
        let mut tested = self.context.keys.clone();
        tested.add_generations(request.candidates.clone());
        let unlisted = generations.test(store, &tested).await?;
        let unopened = generations.unopened(&unlisted);
        let Opened { keys, kept, proven } = self.open(&unlisted, request)?;

        let copies = self.store_copies(&keys).await?;
        let before = self.context.authority(&keys, &copies, &before);
        let after = heads.after(
            &recovery_of(&proven, request),
            KeyId::random()?,
            ended_at,
            &keys,
        );
        let known = after.known(etag.clone());
        let authority = before.with_access(&known);
        let roots = read_all(store, "roots/").await?;
        let leases = survey(store, &authority, &after, None).await?.leases;
        let marks = self.context.marks(kept)?;
        let order: Vec<KeyId> = heads
            .generations()
            .into_iter()
            .chain(proven.clone())
            .collect();
        let judge = Judge {
            before: &before,
            after: &authority,
            marks: &marks,
            generations: &generations,
            order: &order,
        };
        let (writings, writings_total) = judge.describe_all(&leases, &roots)?;
        Ok(AccessFound {
            hosts: self.hosts(&before).await?,
            // Without a lost generation nothing will be replaced, and nobody has to decide.
            unproven: if proven.is_empty() {
                Vec::new()
            } else {
                unproven(store, &authority, &generations, &proven).await?
            },
            reading: self.reading(
                etag,
                ended_at,
                leases_to_keep(&authority, &marks, &leases, None)?,
            ),
            unlisted,
            unlisted_total: generations.unlisted_total() as u64,
            unopened_total: unopened.len() as u64,
            unopened: within(unopened, ACCESS_UNOPENED_KEYS_BYTES_MAX, String::len),
            unreadable_total: generations.unreadable.len() as u64,
            unreadable: within(
                first(generations.unreadable, RECOVER_FAILURES_MAX),
                RECOVER_FAILURE_KEYS_BYTES_MAX,
                String::len,
            ),
            writings,
            writings_total,
        })
    }

    /// Take the keys of those `candidates` that a stored object has opened with.
    fn open(&self, unlisted: &[UnlistedGeneration], request: &SearchRequest<'_>) -> Result<Opened> {
        let (mut keys, kept) = self.heads.open_details(self.context.keys.clone())?;
        let opens = |found: &&UnlistedGeneration| found.proof == GenerationProof::Opens;
        let opens = unlisted.iter().filter(opens);
        let proven: Vec<KeyId> = opens.map(|found| found.key_id).collect();
        let candidates = request.candidates.iter();
        let opened = candidates.filter(|(key_id, _)| proven.contains(key_id));
        keys.add_generations(opened.map(|(id, key)| (*id, key.clone())).collect());
        assert!(proven.iter().all(|key_id| keys.holds(key_id)));
        Ok(Opened { keys, kept, proven })
    }

    /// What the next record is based on.
    fn reading(
        &self,
        etag: Option<String>,
        ended_at: u64,
        leases: Vec<AccessLease>,
    ) -> AccessReading {
        let records = self.heads.records().iter();
        AccessReading {
            records: records.map(|r| r.record().clone()).collect(),
            etag,
            store_time: ended_at,
            members: Vec::new(),
            members_total: 0,
            undelivered: Vec::new(),
            undelivered_total: 0,
            leases,
        }
    }

    /// Copy windows of the manifest. It can be of a generation that is still to be tested, and
    /// then the next reply takes account of it.
    async fn store_copies(&self, keys: &SpaceDomainKeys) -> Result<Vec<StoreCopyWindow>> {
        match self.context.store_copies(keys).await {
            Err(SpaceError::UnknownKeyId { .. }) => Ok(Vec::new()),
            copies => copies,
        }
    }

    /// Everybody whose grant is live now, whether the records behind it are known or not.
    async fn hosts(&self, authority: &RecordAuthority<'_>) -> Result<Vec<IrohEndpointId>> {
        let store = self.context.store.as_ref();
        let live = survey(store, authority, &self.heads, None).await?.live;
        let unknown = live.undelivered().into_iter().filter_map(|m| m.endpoint_id);
        let members = live.members().map(|member| member.endpoint_id);
        let mut seen = BTreeSet::new();
        let mut hosts: Vec<IrohEndpointId> = members.chain(unknown).collect();
        hosts.retain(|host| seen.insert(host.to_hex()));
        Ok(first(hosts, ACCESS_WRITINGS_MAX))
    }
}

const fn recovery_of<'a>(found: &'a [KeyId], request: &SearchRequest<'a>) -> AccessRecovery<'a> {
    AccessRecovery {
        found,
        removed: request.removed,
    }
}

fn first<T>(mut items: Vec<T>, count: usize) -> Vec<T> {
    items.truncate(count);
    items
}

/// The first of `items` that together have at most `max` bytes.
fn within<T>(mut items: Vec<T>, max: usize, bytes: impl Fn(&T) -> usize) -> Vec<T> {
    let mut sum = 0;
    let is_over = |item: &T| {
        sum += bytes(item);
        sum > max
    };
    let count = items.iter().position(is_over).unwrap_or(items.len());
    items.truncate(count);
    items
}

/// What decides how a lease or root is described.
struct Judge<'a> {
    /// The Space as it is.
    before: &'a RecordAuthority<'a>,
    /// The Space once every grant has ended.
    after: &'a RecordAuthority<'a>,
    marks: &'a JointMarks,
    generations: &'a Generations,
    /// Generations in the order in which they came into use.
    order: &'a [KeyId],
}

impl Judge<'_> {
    /// Describe every lease and shared root, also a lease that is missing, and count them.
    ///
    /// Those that cannot be read come last, so that the limit never hides one that can.
    fn describe_all(
        &self,
        leases: &[SurveyedLease],
        roots: &[(String, Result<StoredRecord>)],
    ) -> Result<(Vec<StoredWriting>, u64)> {
        let mut writings: Vec<StoredWriting> = leases.iter().map(|l| self.lease(l)).collect();
        let stored: BTreeSet<&str> = leases.iter().map(|l| l.found.key.as_str()).collect();
        for key in self.marks.lease_keys() {
            if !stored.contains(key.as_str()) {
                writings.push(self.unread(&key, LeaseFailureReason::Missing));
            }
        }
        writings.extend(roots.iter().map(|(key, read)| self.root(key, read)));
        let is_open = |writing: &StoredWriting| writing.snapshot.is_some();
        let open = writings.iter().filter(|w| is_open(w)).count();
        if open > ACCESS_WRITINGS_MAX {
            return Err(SpaceError::Validation {
                reason: format!(
                    "the Space has {open} leases and shared roots, more than \
                     {ACCESS_WRITINGS_MAX}"
                ),
            });
        }
        writings.sort_by_cached_key(|writing| {
            let workspace = writing.workspace.as_ref().map(ToString::to_string);
            (
                !is_open(writing),
                workspace.is_none(),
                workspace,
                writing.key.clone(),
            )
        });
        let total = writings.len() as u64;
        // Whoever can write to the bucket chooses the keys and the number of the others.
        let unread = writings.split_off(open);
        let unread = within(unread, RECOVER_FAILURE_KEYS_BYTES_MAX, |w| w.key.len());
        writings.extend(unread);
        Ok((first(writings, ACCESS_WRITINGS_MAX), total))
    }

    fn lease(&self, lease: &SurveyedLease) -> StoredWriting {
        let found = &lease.found;
        // Whoever can write to the bucket can copy a lease to any number of other keys.
        let is_here = |lease: &&WorkspaceLease| self.marks.lease_key(&lease.workspace) == found.key;
        let Some(opened) = found.opened.as_ref().filter(is_here) else {
            let reason = found.accepted.as_ref().err().map(reason_of);
            let reason = reason.map_or(LeaseFailureReason::Invalid, Into::into);
            return self.unread(&found.key, reason);
        };
        let own = LeaseMark::of(opened);
        let reason = if let Err(err) = &found.accepted {
            Some(reason_of(err).into())
        } else {
            let mark = self.marks.mark(&opened.workspace).ok().flatten();
            let passes = mark.is_none_or(|mark| own.passes(&mark));
            (!passes).then_some(LeaseFailureReason::RolledBack)
        };
        let is_genuine = lease.stored.as_ref().is_some_and(|stored| {
            found.accepted.is_ok() || self.before.lease(&found.key, stored).is_ok()
        });
        let stored_at = lease.stored.as_ref().map(|stored| stored.stored_at_unix);
        StoredWriting {
            key: found.key.clone(),
            workspace: Some(opened.workspace.clone()),
            writer: writer_of(opened.grant.as_ref(), is_genuine),
            by_owner: is_genuine && is_by_owner(opened.grant.as_ref()),
            stored_at,
            epoch: Some(opened.epoch),
            snapshot: Some(opened.root_snapshot),
            reason,
            overtaken: self.overtaken(&found.key, stored_at),
        }
    }

    fn root(&self, key: &str, read: &Result<StoredRecord>) -> StoredWriting {
        let stored = match read {
            Ok(stored) => stored,
            Err(err) => return self.unread(key, reason_of(err).into()),
        };
        let after = self.after.slice_root(key, stored);
        let reason = after.as_ref().err().map(|err| reason_of(err).into());
        // What cannot be verified even now says nothing about its writer or its snapshot.
        let Ok(root) = after.or_else(|_| self.before.slice_root(key, stored)) else {
            return self.unread(key, reason.unwrap_or(LeaseFailureReason::Invalid));
        };
        let (root, stored_at) = (root.record(), Some(stored.stored_at_unix));
        StoredWriting {
            key: key.to_owned(),
            workspace: None,
            writer: writer_of(root.grant.as_ref(), true),
            by_owner: is_by_owner(root.grant.as_ref()),
            stored_at,
            epoch: Some(root.seq),
            snapshot: Some(root.root_snapshot),
            reason,
            overtaken: self.overtaken(key, stored_at),
        }
    }

    /// A record of which only its object key is known.
    fn unread(&self, key: &str, reason: LeaseFailureReason) -> StoredWriting {
        let mut kept = self.marks.kept().keys();
        StoredWriting {
            key: key.to_owned(),
            workspace: kept.find(|w| self.marks.lease_key(w) == key).cloned(),
            writer: None,
            by_owner: false,
            stored_at: None,
            epoch: None,
            snapshot: None,
            reason: Some(reason),
            overtaken: None,
        }
    }

    /// The newest generation that was certainly in use when the record at `key` was stored, if
    /// the record is of an older one.
    ///
    /// Every member that still has access stores under the current generation, but a write that
    /// was already on its way may arrive later.
    fn overtaken(&self, key: &str, stored_at: Option<u64>) -> Option<Overtaken> {
        let (own, stored_at) = (self.generations.of_record(key)?, stored_at?);
        let position = self.order.iter().position(|id| *id == own)?;
        let mut newer = self.order.iter().skip(position + 1).rev();
        let since = |key_id: &KeyId| {
            let since = self.generations.begun(key_id)?;
            is_overtaken(stored_at, since).then_some(Overtaken {
                key_id: *key_id,
                since,
            })
        };
        newer.find_map(since)
    }
}

/// Whether a write that ended at `stored_at` began after the generation in use `since` did.
const fn is_overtaken(stored_at: u64, since: u64) -> bool {
    stored_at > since.saturating_add(RECORD_PUT_TIMEOUT_SECONDS)
}

/// The host that `grant` names, if the record behind it is genuine.
fn writer_of(grant: Option<&SpaceGrant>, is_genuine: bool) -> Option<IrohEndpointId> {
    let writer = grant.filter(|_| is_genuine).map(|grant| grant.member);
    writer.filter(|writer| !writer.is_command())
}

/// Whether a genuine record with `grant` is from a command on a machine with the root key.
fn is_by_owner(grant: Option<&SpaceGrant>) -> bool {
    grant.is_none_or(|grant| grant.member.is_command())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_that_was_on_its_way_is_not_overtaken() {
        let since = 1_760_000_000;
        let last = since + RECORD_PUT_TIMEOUT_SECONDS;
        assert!(!is_overtaken(since - 1, since));
        assert!(!is_overtaken(last - 1, since));
        assert!(!is_overtaken(last, since));
        assert!(is_overtaken(last + 1, since));
        assert!(!is_overtaken(u64::MAX, u64::MAX));
    }

    #[test]
    fn a_list_ends_before_the_item_that_is_too_much() {
        let items = || vec!["aa".to_owned(), "b".to_owned(), "cc".to_owned()];
        for (max, count) in [(0, 0), (1, 0), (2, 1), (3, 2), (4, 2), (5, 3), (6, 3)] {
            assert_eq!(within(items(), max, String::len), items()[..count], "{max}");
        }
    }
}
