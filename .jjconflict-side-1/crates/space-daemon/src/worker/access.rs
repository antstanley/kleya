//! `access-read` and `access-replace`: the worker's part of `kleya space members`,
//! `kleya space revoke` and `kleya space rotate-keys`, and of every command that needs the
//! current keys.
//!
//! "Revoking access and rotating keys" in `06-ipc-and-daemon.md` specifies both.

use super::{
    lock_signer,
    open::check_root_key,
    survey::{etag_of, survey, Survey, SurveyedLease},
};
use crate::{
    access::{hold_aside, judge_stored, put_back},
    lease_marks::{JointMarks, LeaseMarksFile},
    records::read_manifest,
    recover::reason_of,
    service::build_object_store,
    worker::escape_control,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    access::{
        AccessHeads, AccessReading, KnownAccess, MissingDelivery, StoredAccess, VerifiedAccess,
    },
    authority::{put_record, RecordAuthority},
    crypto::{s3_keys, AttachSubkeys, GenerationKeys, HybridSigningKeyPair, SpaceDomainKeys},
    leases::{RecoveredLease, WorkspaceLeaseManager},
    limits::{ACCESS_BRANCHES_MAX, ACCESS_HELD_MAX, ACCESS_MEMBERS_MAX, AEAD_KEY_BYTES},
    model::{
        worker::{LeaseFailureReason, UnreleasedLease, WorkerLockAuthority, WorkerResponse},
        AccessLease, BranchKey, EndpointToken, IrohEndpointId, KeyId, LeaseMark, SpaceAccess,
        SpaceConfig, StoreCopyWindow, WorkspaceLease, WorkspaceName,
    },
    ports::{LeaseMarkStore, ObjectStore},
    Result, SpaceError,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};
use tracing::warn;
use zeroize::Zeroizing;

/// The Space and the keys of a request.
pub(super) struct AccessContext<'a> {
    config: &'a SpaceConfig,
    subkeys: &'a AttachSubkeys,
    /// `subkeys`, and the generation of each record in the request.
    pub(super) keys: SpaceDomainKeys,
    pub(super) branch_ids: Vec<KeyId>,
    pub(super) store: Arc<dyn ObjectStore>,
    state_dir: &'a Path,
}

/// The records in the store.
pub(super) struct StoredRecords {
    pub(super) access: StoredAccess,
    pub(super) held: Vec<VerifiedAccess>,
    store_time: u64,
}

impl<'a> AccessContext<'a> {
    pub(super) async fn open(
        config: &'a SpaceConfig,
        subkeys: &'a AttachSubkeys,
        branches: &[BranchKey],
        store_override: Option<&Arc<dyn ObjectStore>>,
        state_dir: &'a Path,
    ) -> Result<Self> {
        check_root_key(config, subkeys)?;
        let mut keys = subkeys.domain_keys.clone();
        keys.add_generations(decode_branches(branches)?);
        Ok(Self {
            config,
            subkeys,
            keys,
            branch_ids: branches.iter().map(|branch| branch.key_id).collect(),
            store: build_object_store(config, subkeys, store_override).await?,
            state_dir,
        })
    }

    pub(super) fn verify(&self, record: SpaceAccess) -> Result<VerifiedAccess> {
        VerifiedAccess::verify(record, &self.config.space_id, &self.subkeys.root_public_key)
    }

    /// Read `access.signed`, and the held records that neither it nor `copy` replaces.
    pub(super) async fn read_records(
        &self,
        copy: Option<&VerifiedAccess>,
    ) -> Result<StoredRecords> {
        let store = self.store.as_ref();
        let (id, root) = (&self.config.space_id, &self.subkeys.root_public_key);
        let reply = store.get_if_changed(s3_keys::access(), None).await?;
        let access = judge_stored(reply.object, id, root);
        if let StoredAccess::Unusable { reason, .. } = &access {
            warn!(reason = %escape_control(reason), "access.signed does not verify");
        }
        let newest = [access.record(), copy];
        let is_listed = |key: &str| {
            let named = s3_keys::parse_access_held(key);
            named.is_some_and(|id| newest.iter().flatten().any(|r| r.includes(&id)))
        };
        let listed = store.list(s3_keys::ACCESS_HELD_PREFIX).await?;
        let mut names: Vec<String> = listed.into_iter().map(|meta| meta.key).collect();
        names.retain(|key| !is_listed(key));
        let count = names.len();
        let mut held = Vec::new();
        let mut ignored = Vec::new();
        for key in names.into_iter().take(ACCESS_HELD_MAX) {
            match self.read_held(&key).await? {
                Some(record) => held.push(record),
                None => ignored.push(escape_control(&key)),
            }
        }
        if count > ACCESS_HELD_MAX {
            return Err(too_many_held(count, &ignored));
        }
        for key in ignored {
            warn!(%key, "this object is not an access record of the Space and is ignored");
        }
        Ok(StoredRecords {
            access,
            held,
            store_time: reply.store_time_unix,
        })
    }

    /// Read one held record. `None` if it does not verify or is not the one its name says.
    async fn read_held(&self, key: &str) -> Result<Option<VerifiedAccess>> {
        let Some(named) = s3_keys::parse_access_held(key) else {
            return Ok(None);
        };
        let Some(object) = self.store.get(key).await? else {
            return Ok(None);
        };
        let (id, root) = (&self.config.space_id, &self.subkeys.root_public_key);
        let record = VerifiedAccess::decode(&object.bytes, id, root).ok();
        Ok(record.filter(|record| record.key_id() == named))
    }

    /// Fail unless `record`, whose write was refused, has never been in force.
    ///
    /// The store's client repeats a write whose answer is lost. If the first attempt arrived and
    /// another machine has replaced the record since, the repetition is refused as well.
    async fn check_not_stored(&self, record: &VerifiedAccess) -> Result<()> {
        let unclear = |why: String| {
            let reason = format!("the new access record may have been in force: {why}");
            SpaceError::storage("object-store", std::io::Error::other(reason))
        };
        let read = self.read_records(None).await;
        let stored = read.map_err(|err| unclear(err.to_string()))?;
        if stored.access.record().is_none() {
            return Err(unclear("the store has no valid one now".into()));
        }
        let heads = AccessHeads::join(None, stored.access.record(), &stored.held, &self.keys);
        if heads.includes(&record.key_id()) {
            return Err(unclear("the stored one follows it".into()));
        }
        Ok(())
    }

    /// Bring the store in line with `heads`: put the only record back if the store lacks it, or
    /// keep this machine's own copy under `access-held/` while there is a conflict.
    ///
    /// Returns the `ETag` of `access.signed` afterwards. Fails with `AccessChanged` if the store
    /// has something else by now.
    async fn settle(
        &self,
        heads: &AccessHeads,
        stored: &StoredAccess,
        copy: Option<&VerifiedAccess>,
    ) -> Result<Option<String>> {
        let store = self.store.as_ref();
        if let Some((record, condition)) = heads.put_back(stored) {
            return match put_back(store, record, condition).await {
                Ok(etag) => Ok(Some(etag)),
                Err(SpaceError::PreconditionFailed { .. } | SpaceError::AlreadyExists { .. }) => {
                    Err(SpaceError::AccessChanged)
                }
                Err(err) => Err(err),
            };
        }
        let is_stored = |copy: &VerifiedAccess| {
            let record = stored.record();
            record.is_some_and(|stored| stored.key_id() == copy.key_id())
        };
        let is_head = |copy: &VerifiedAccess| {
            let mut records = heads.records().iter();
            records.any(|record| record.key_id() == copy.key_id())
        };
        if let Some(copy) = copy.filter(|copy| is_head(copy) && !is_stored(copy)) {
            hold_aside(store, copy).await?;
        }
        Ok(etag_of(stored))
    }

    /// `keys` hold every generation, because `space.manifest` may be of any.
    pub(super) async fn store_copies(
        &self,
        keys: &SpaceDomainKeys,
    ) -> Result<Vec<StoreCopyWindow>> {
        let id = &self.config.space_id;
        let manifest = read_manifest(self.store.as_ref(), keys, id).await?;
        Ok(manifest.map_or_else(Vec::new, |stored| stored.manifest.store_copies))
    }

    pub(super) fn marks(&self, kept: Vec<AccessLease>) -> Result<JointMarks> {
        let (space, id) = (&self.config.space_name, self.config.space_id);
        let host = LeaseMarksFile::open_read_only(self.state_dir, space, id, &self.keys)?;
        Ok(JointMarks::new(host, kept))
    }

    pub(super) fn authority<'b>(
        &'b self,
        keys: &'b SpaceDomainKeys,
        store_copies: &'b [StoreCopyWindow],
        access: &'b KnownAccess,
    ) -> RecordAuthority<'b> {
        RecordAuthority {
            space_id: self.config.space_id,
            space_name: &self.config.space_name,
            root_public_key: &self.subkeys.root_public_key,
            keys,
            store_copies,
            access,
        }
    }
}

/// The keys that a request carries.
pub(super) fn decode_branches(branches: &[BranchKey]) -> Result<GenerationKeys> {
    let decode = |branch: &BranchKey| Ok((branch.key_id, decode_branch(branch)?));
    branches.iter().map(decode).collect()
}

fn decode_branch(branch: &BranchKey) -> Result<Zeroizing<[u8; AEAD_KEY_BYTES]>> {
    let raw = B64.decode(&branch.k_obj_root_b64).ok().map(Zeroizing::new);
    let key = raw.and_then(|raw| <[u8; AEAD_KEY_BYTES]>::try_from(raw.as_slice()).ok());
    let key = key.ok_or_else(|| SpaceError::Validation {
        reason: "k_obj_root_b64 of a branch is not the base64 of 32 bytes".into(),
    })?;
    Ok(Zeroizing::new(key))
}

fn too_many_held(count: usize, ignored: &[String]) -> SpaceError {
    let list = if ignored.is_empty() {
        "every one that was read verifies".to_owned()
    } else {
        format!(
            "these do not verify and can be deleted: {}",
            ignored.join(", ")
        )
    };
    SpaceError::Validation {
        reason: format!(
            "{count} objects under '{}' are not replaced by the newest access record, more than \
             {ACCESS_HELD_MAX}; {list}",
            s3_keys::ACCESS_HELD_PREFIX
        ),
    }
}

/// The answer to a request that the store has overtaken, or whose keys are not enough.
pub(super) fn access_changed(heads: &AccessHeads) -> WorkerResponse {
    let records = heads.records().iter();
    WorkerResponse::AccessChanged {
        records: records.map(|record| record.record().clone()).collect(),
    }
}

/// Read the access record, and with `with_members` what the next one depends on.
pub(super) async fn access_read(
    context: &AccessContext<'_>,
    copy: Option<SpaceAccess>,
    with_members: bool,
    revoked: Option<IrohEndpointId>,
) -> Result<WorkerResponse> {
    let copy = copy.map(|copy| context.verify(copy)).transpose()?;
    let stored = context.read_records(copy.as_ref()).await?;
    let (access, held) = (&stored.access, &stored.held);
    let heads = AccessHeads::join(copy.as_ref(), access.record(), held, &context.keys);
    let etag = match context.settle(&heads, access, copy.as_ref()).await {
        Ok(etag) => etag,
        Err(SpaceError::AccessChanged) => return Ok(access_changed(&heads)),
        Err(err) => return Err(err),
    };
    if !heads.are_exactly(&context.branch_ids) {
        return Ok(access_changed(&heads));
    }
    let mut reading = AccessReading {
        records: heads.records().iter().map(|r| r.record().clone()).collect(),
        etag: etag.clone(),
        store_time: stored.store_time,
        members: Vec::new(),
        members_total: 0,
        undelivered: Vec::new(),
        undelivered_total: 0,
        leases: Vec::new(),
    };
    if with_members {
        match read_members(context, &heads, etag, revoked, &mut reading).await {
            Ok(()) => {}
            Err(SpaceError::AccessChanged) => return Ok(access_changed(&heads)),
            Err(err) => return Err(err),
        }
    }
    Ok(WorkerResponse::AccessState(Box::new(reading)))
}

async fn read_members(
    context: &AccessContext<'_>,
    heads: &AccessHeads,
    etag: Option<String>,
    revoked: Option<IrohEndpointId>,
    reading: &mut AccessReading,
) -> Result<()> {
    let (keys, kept) = heads.open_details(context.keys.clone())?;
    let (known, copies) = (heads.known(etag), context.store_copies(&keys).await?);
    let authority = context.authority(&keys, &copies, &known);
    let revoked = revoked.map(|member| keys.endpoint_token(&member));
    let found = survey(context.store.as_ref(), &authority, heads, revoked).await?;
    let marks = context.marks(kept)?;
    let leases = leases_to_keep(&authority, &marks, &found.leases, revoked)?;
    let undelivered = found.live.undelivered();
    reading.store_time = found.store_time;
    reading.members_total = found.live.total();
    reading.members = found
        .live
        .members()
        .take(ACCESS_MEMBERS_MAX)
        .cloned()
        .collect();
    reading.undelivered_total = undelivered.len();
    reading.undelivered = undelivered.into_iter().take(ACCESS_MEMBERS_MAX).collect();
    reading.leases = leases;
    Ok(())
}

/// Whether a member that has lost access, or is about to, holds `lease`.
fn has_ended_holder(
    authority: &RecordAuthority<'_>,
    lease: &WorkspaceLease,
    revoked: Option<EndpointToken>,
) -> bool {
    let (Some(holder), Some(grant)) = (lease.holder, lease.grant.as_ref()) else {
        return false;
    };
    let is_revoked = revoked.is_some_and(|token| authority.keys.endpoint_token(&holder) == token);
    is_revoked || authority.revocations().ended_at(grant).is_some()
}

/// Last good leases for the details of the next record: of every workspace that a member
/// without access holds, and those kept so far whose workspace has no better lease yet.
pub(super) fn leases_to_keep(
    authority: &RecordAuthority<'_>,
    marks: &JointMarks,
    leases: &[SurveyedLease],
    revoked: Option<EndpointToken>,
) -> Result<Vec<AccessLease>> {
    let mut keep: BTreeMap<WorkspaceName, LeaseMark> = marks.kept().clone();
    for SurveyedLease { found, .. } in leases {
        let Some(lease) = &found.opened else {
            continue;
        };
        let workspace = &lease.workspace;
        if marks.lease_key(workspace) != found.key {
            continue;
        }
        let newest = marks.mark(workspace)?;
        let own = LeaseMark::of(lease);
        let passes = found.accepted.is_ok() && newest.is_none_or(|mark| own.passes(&mark));
        let ended = has_ended_holder(authority, lease, revoked);
        match (passes, ended) {
            (true, true) => {
                keep.insert(workspace.clone(), own);
            }
            (true, false) => {
                keep.remove(workspace);
            }
            // What this host has accepted is the last good lease that is known here.
            (false, true) => {
                keep.extend(newest.map(|mark| (workspace.clone(), mark)));
            }
            (false, false) => {}
        }
    }
    let leases = keep.into_iter();
    let mut leases: Vec<AccessLease> = leases
        .map(|(workspace, mark)| AccessLease { workspace, mark })
        .collect();
    // The record may have no room for all. The marks of earlier revocations are nowhere else.
    leases.sort_by_key(|lease| !marks.kept().contains_key(&lease.workspace));
    Ok(leases)
}

/// A request to store the next access record.
pub(super) struct Replacement {
    pub(super) record: SpaceAccess,
    pub(super) if_match: Option<String>,
    pub(super) authority: WorkerLockAuthority,
    pub(super) allow_undelivered: bool,
}

/// Store the next access record if nothing has changed since it was made, and then release the
/// workspaces of the members that it ends.
pub(super) async fn access_replace(
    context: &AccessContext<'_>,
    request: Replacement,
) -> Result<WorkerResponse> {
    let record = context.verify(request.record)?;
    if record.key_id() != context.subkeys.domain_keys.key_id {
        return Err(SpaceError::Validation {
            reason: "access-replace needs the keys of the record that it is to store".into(),
        });
    }
    let signer = lock_signer(&request.authority)?;
    let stored = context.read_records(None).await?;
    let current = AccessHeads::join(None, stored.access.record(), &stored.held, &context.keys);
    let is_full = context.branch_ids.len() >= ACCESS_BRANCHES_MAX;
    let unknown = |heads: &AccessHeads| {
        let mut records = heads.records().iter();
        records.any(|head| !record.includes(&head.key_id()))
    };
    let was_replaced = etag_of(&stored.access) != request.if_match;
    if was_replaced || (unknown(&current) && !is_full) {
        return Ok(access_changed(&current));
    }

    let publisher = Publisher::prepare(context, &record).await?;
    let before = publisher.survey(request.if_match).await;
    let missing = match before {
        Ok(survey) => survey.live.without_delivery(&record),
        Err(SpaceError::AccessChanged) => return Ok(access_changed(&current)),
        Err(err) => return Err(err),
    };
    let blocks = |can_get_keys: bool| can_get_keys || !request.allow_undelivered;
    if missing.iter().any(|m| blocks(m.can_get_keys)) {
        return Ok(access_changed(&current));
    }

    let condition = stored.access.replace_condition();
    let store = context.store.as_ref();
    match put_record(store, s3_keys::access(), record.encode()?, condition).await {
        Ok(etag) => {
            let lock = &request.authority;
            Ok(publisher.finish(etag, missing, &signer, lock).await)
        }
        Err(SpaceError::PreconditionFailed { .. } | SpaceError::AlreadyExists { .. }) => {
            context.check_not_stored(&record).await?;
            Ok(access_changed(&current))
        }
        Err(err) => Err(err),
    }
}

/// What judges the bucket by the new record, before and after it is stored.
struct Publisher<'a> {
    context: &'a AccessContext<'a>,
    record: &'a VerifiedAccess,
    heads: AccessHeads,
    keys: SpaceDomainKeys,
    copies: Vec<StoreCopyWindow>,
    marks: JointMarks,
}

impl<'a> Publisher<'a> {
    async fn prepare(context: &'a AccessContext<'a>, record: &'a VerifiedAccess) -> Result<Self> {
        let heads = AccessHeads::join(None, Some(record), &[], &context.keys);
        let (keys, kept) = heads.open_details(context.keys.clone())?;
        let copies = context.store_copies(&keys).await?;
        Ok(Self {
            context,
            record,
            heads,
            keys,
            copies,
            marks: context.marks(kept)?,
        })
    }

    /// Token of the member that this record revokes, if it revokes one. A record that ends every
    /// grant needs none: there is no grant yet that it does not end.
    fn revoked(&self) -> Option<EndpointToken> {
        let entries = self.record.record().revocations.iter();
        let mut new = entries.filter(|entry| entry.key_id == self.record.key_id());
        if new.clone().any(|entry| entry.member.is_none()) {
            return None;
        }
        new.next().and_then(|entry| entry.member)
    }

    /// Look at every member and lease while `access.signed` has `etag`.
    async fn survey(&self, etag: Option<String>) -> Result<Survey> {
        let known = self.heads.known(etag);
        let authority = self.context.authority(&self.keys, &self.copies, &known);
        let store = self.context.store.as_ref();
        survey(store, &authority, &self.heads, self.revoked()).await
    }

    /// Look again, release what the ended members held, and report everything that is left, also
    /// the members that were found without a delivery `before` the write.
    ///
    /// The record is in force, so nothing fails here any more.
    async fn finish(
        &self,
        etag: String,
        before: Vec<MissingDelivery>,
        signer: &HybridSigningKeyPair,
        lock: &WorkerLockAuthority,
    ) -> WorkerResponse {
        let known = self.heads.known(Some(etag.clone()));
        let authority = self.context.authority(&self.keys, &self.copies, &known);
        let survey = match self.survey(Some(etag)).await {
            Ok(survey) => survey,
            Err(err) => {
                warn!(error = %err, "the look after the access record was stored has failed");
                return self.unseen();
            }
        };
        let mut released = Vec::new();
        let mut unreleased = Vec::new();
        for lease in &survey.leases {
            match self.release_ended(&authority, lease, signer, lock).await {
                Some(Ok(workspace)) => released.push(workspace),
                Some(Err(left)) => unreleased.push(left),
                None => {}
            }
        }
        let stored: BTreeSet<&str> = survey.leases.iter().map(|l| l.found.key.as_str()).collect();
        for workspace in self.marks.kept().keys() {
            let key = self.marks.lease_key(workspace);
            if !stored.contains(key.as_str()) {
                unreleased.push(self.left(workspace, key, Some(LeaseFailureReason::Missing)));
            }
        }
        let mut missing = survey.live.without_delivery(self.record);
        for earlier in before {
            if !missing.iter().any(|m| m.member.key == earlier.member.key) {
                missing.push(earlier);
            }
        }
        let total = missing.len();
        let missing = missing.into_iter().take(ACCESS_MEMBERS_MAX);
        WorkerResponse::AccessReplaced {
            released,
            unreleased,
            undelivered: Some(missing.map(|missing| missing.member).collect()),
            undelivered_total: Some(total),
        }
    }

    /// The answer if nothing could be read after the write.
    fn unseen(&self) -> WorkerResponse {
        let kept = self.marks.kept().keys();
        let left = kept.map(|w| self.left(w, self.marks.lease_key(w), None));
        WorkerResponse::AccessReplaced {
            released: Vec::new(),
            unreleased: left.collect(),
            undelivered: None,
            undelivered_total: None,
        }
    }

    fn left(
        &self,
        workspace: &WorkspaceName,
        key: String,
        reason: Option<LeaseFailureReason>,
    ) -> UnreleasedLease {
        UnreleasedLease {
            workspace: workspace.clone(),
            key,
            marked: self.marks.kept().contains_key(workspace),
            reason,
        }
    }

    /// Release the workspace of `lease` if a member without access holds it.
    ///
    /// `None` if there is nothing to do about it. A lease that does not pass is never released,
    /// and is reported if it is such a member's or if the access record keeps a mark for it.
    async fn release_ended(
        &self,
        authority: &RecordAuthority<'_>,
        lease: &SurveyedLease,
        signer: &HybridSigningKeyPair,
        lock: &WorkerLockAuthority,
    ) -> Option<std::result::Result<WorkspaceName, UnreleasedLease>> {
        let found = &lease.found;
        let kept = self.marks.kept().keys();
        let mut by_key = kept.filter(|w| self.marks.lease_key(w) == found.key);
        let opened = found.opened.as_ref().map(|lease| &lease.workspace);
        let opened = opened.filter(|w| self.marks.lease_key(w) == found.key);
        let workspace = opened.or_else(|| by_key.next())?.clone();
        let ended = |lease: &WorkspaceLease| has_ended_holder(authority, lease, self.revoked());
        let has_ended = found.opened.as_ref().is_some_and(ended);
        let marked = self.marks.kept().contains_key(&workspace);
        let left = |reason| Some(Err(self.left(&workspace, found.key.clone(), reason)));
        let mark = self.marks.mark(&workspace).ok().flatten();
        let reason = match &found.accepted {
            Err(err) => Some(reason_of(err).into()),
            Ok(accepted) => {
                let own = LeaseMark::of(accepted.record());
                let passes = mark.is_none_or(|mark| own.passes(&mark));
                (!passes).then_some(LeaseFailureReason::RolledBack)
            }
        };
        if reason.is_some() {
            return if marked || has_ended {
                left(reason)
            } else {
                None
            };
        }
        if !has_ended {
            return None;
        }
        match self.release(authority, lease, signer, lock).await {
            Ok(()) => Some(Ok(workspace)),
            Err(err) => {
                warn!(%workspace, error = %err, "workspace not released");
                left(None)
            }
        }
    }

    /// Replace exactly the lease that was judged by one without a holder.
    async fn release(
        &self,
        authority: &RecordAuthority<'_>,
        lease: &SurveyedLease,
        signer: &HybridSigningKeyPair,
        lock: &WorkerLockAuthority,
    ) -> Result<()> {
        let accepted = lease.found.accepted.as_ref();
        let current = accepted.map_err(|err| SpaceError::Conflict {
            reason: err.to_string(),
        })?;
        let current = current.record();
        let stored = lease.stored.as_ref().ok_or(SpaceError::AccessChanged)?;
        let epoch = current.epoch.checked_add(1);
        let epoch = epoch.ok_or_else(|| SpaceError::Validation {
            reason: "workspace lease epoch overflow".into(),
        })?;
        let store = self.context.store.as_ref();
        let leases = WorkspaceLeaseManager::new(*authority, store, &self.marks);
        let recovered = RecoveredLease {
            workspace: &current.workspace,
            epoch,
            mode: current.mode,
            vcs: current.vcs,
            root_snapshot: current.root_snapshot,
            replaced: Some(current),
            condition: space_core::ports::PutCondition::IfMatch(stored.etag.clone()),
        };
        let grant = Some(lock.grant.clone());
        let written = leases.publish_recovered(signer, grant, recovered).await?;
        assert_eq!(written.lease().root_snapshot, current.root_snapshot);
        Ok(())
    }
}
