//! Revoking access and changing keys, with real daemons and the real worker.

use super::*;
use crate::build_attach_request_of;
use space_core::{
    access::{
        AccessChange, AccessHeads, AccessReading, AccessRecovery, NextAccess, VerifiedAccess,
    },
    authority::PEER_PRESENCE_AAD,
    crypto::{member_keys_digest, sign_peer_presence, MlKem768KeyPair},
    limits::{ACCESS_ATTEMPTS_MAX, ACCESS_MEMBERS_MAX, ACCESS_POLL_SECONDS, SPACE_FORMAT},
    model::{
        worker::UnreleasedLease, AccessFound, BranchKey, GenerationProof, PeerPresence,
        RemovedMember, SpaceAccess, SpaceGrant, StoredWriting, UndeliveredReason,
    },
    ports::LeaseMarkStore as _,
};
use space_daemon::{
    access::{AccessFollower, AccessSource},
    format::FormatFollower,
};
use std::path::PathBuf;

mod late;
mod lost;
mod orders;
mod publish;
mod store;

/// A machine with the root key. It does what `kleya` does with the worker's answers.
pub(super) struct Machine {
    lab: Arc<Lab>,
    pub(super) state: TempDir,
    pub(super) line: Arc<Line>,
    pub(super) copy: Option<VerifiedAccess>,
}

/// How `revoke` or `rotate-keys` ended.
#[derive(Debug)]
pub(super) enum Ending {
    /// The record is in force, and this is the worker's report.
    InForce(VerifiedAccess, Box<WorkerResponse>),
    /// Live members could not get keys, and nothing was changed.
    Refused(AccessReading),
    /// Something else came first each time.
    Overtaken,
}

impl Ending {
    /// The record, if nothing at all is left to do.
    #[track_caller]
    pub(super) fn complete(self) -> VerifiedAccess {
        match self {
            Self::InForce(record, report) => {
                let WorkerResponse::AccessReplaced {
                    unreleased,
                    undelivered_total,
                    ..
                } = *report
                else {
                    panic!("expected access-replaced, got {report:?}");
                };
                assert_eq!((unreleased, undelivered_total), (vec![], Some(0)));
                record
            }
            other => panic!("expected a record in force, got {other:?}"),
        }
    }
}

impl Machine {
    pub(super) fn new(lab: &Arc<Lab>) -> Self {
        Self {
            lab: Arc::clone(lab),
            state: crate::short_tmp(),
            line: lab.line(),
            copy: None,
        }
    }

    fn keys(&self, key_id: KeyId) -> SpaceDomainKeys {
        SpaceDomainKeys::derive_from_master(&self.lab.master, key_id)
    }

    fn subkeys(&self, key_id: KeyId) -> Box<AttachSubkeys> {
        Box::new(AttachSubkeys {
            domain_keys: self.keys(key_id),
            root_public_key: self.lab.auth.root.public_key().clone(),
            s3_credentials: None,
        })
    }

    fn branches(&self, heads: &AccessHeads) -> Vec<BranchKey> {
        let ids = heads.records().iter().map(VerifiedAccess::key_id);
        self.object_keys(&ids.collect::<Vec<_>>())
    }

    fn object_keys(&self, generations: &[KeyId]) -> Vec<BranchKey> {
        let keys = generations.iter().map(|key_id| BranchKey {
            key_id: *key_id,
            k_obj_root_b64: B64.encode(self.keys(*key_id).k_obj_root),
        });
        keys.collect()
    }

    fn join(&self, records: Vec<SpaceAccess>) -> AccessHeads {
        let auth = &self.lab.auth;
        let (id, root) = (&auth.config.space_id, auth.root.public_key());
        let records: Vec<VerifiedAccess> = records
            .into_iter()
            .map(|record| VerifiedAccess::verify(record, id, root).unwrap())
            .collect();
        let others = records.get(1..).unwrap_or_default();
        AccessHeads::join(self.copy.as_ref(), records.first(), others, &auth.keys)
    }

    async fn ask(&self, request: WorkerRequest) -> Result<WorkerResponse> {
        let store = Arc::clone(&self.line) as Arc<dyn ObjectStore>;
        Box::pin(execute_worker(request, Some(store), self.state.path())).await
    }

    fn save_single(&mut self, heads: &AccessHeads) {
        if let [record] = heads.records() {
            self.copy = Some(record.clone());
        }
    }

    /// Step 1. Fails with `AccessChanged` if other records come first each time.
    pub(super) async fn read(
        &mut self,
        with_members: bool,
        revoked: Option<IrohEndpointId>,
    ) -> Result<(AccessHeads, AccessReading)> {
        let mut heads = self.join(vec![]);
        for _ in 0..ACCESS_ATTEMPTS_MAX {
            let copy = self.copy.as_ref();
            let copy_id = copy.map_or(KeyId::FIRST, VerifiedAccess::key_id);
            let request = WorkerRequest::AccessRead {
                config: Box::new(self.lab.auth.config.clone()),
                subkeys: self.subkeys(copy_id),
                branches: self.branches(&heads),
                copy: copy.map(|copy| Box::new(copy.record().clone())),
                with_members,
                revoked,
            };
            match self.ask(request).await? {
                WorkerResponse::AccessChanged { records } => {
                    heads = self.join(records);
                    self.save_single(&heads);
                }
                WorkerResponse::AccessState(reading) => {
                    self.save_single(&heads);
                    return Ok((heads, *reading));
                }
                other => panic!("expected access-state, got {other:?}"),
            }
        }
        Err(SpaceError::AccessChanged)
    }

    /// The record in force. Fails while records are in conflict.
    pub(super) async fn current(&mut self) -> Result<AccessState> {
        let (heads, _) = self.read(false, None).await?;
        heads.single(&self.lab.auth.keys)
    }

    /// Steps 1 to 5 of `revoke` or, without a member, of `rotate-keys`.
    pub(super) async fn publish(
        &mut self,
        revoked: Option<IrohEndpointId>,
        allow_undelivered: bool,
    ) -> Result<Ending> {
        for _ in 0..ACCESS_ATTEMPTS_MAX {
            let (heads, reading) = self.read(true, revoked).await?;
            if reading.undelivered_total > 0 && !allow_undelivered {
                return Ok(Ending::Refused(reading));
            }
            let change = AccessChange {
                revoked: revoked.as_ref(),
                allow_undelivered,
            };
            let auth = &self.lab.auth;
            let (id, master) = (auth.config.space_id, &self.lab.master);
            let next = NextAccess::prepare(id, master, &heads, &reading, change)?;
            let record = next.sign(&auth.root)?;
            self.see(record.key_id());
            match self
                .replace(&heads, &reading, &record, allow_undelivered)
                .await?
            {
                WorkerResponse::AccessChanged { .. } => {}
                report @ WorkerResponse::AccessReplaced { .. } => {
                    self.copy = Some(record.clone());
                    return Ok(Ending::InForce(record, Box::new(report)));
                }
                other => panic!("expected access-replaced, got {other:?}"),
            }
        }
        Ok(Ending::Overtaken)
    }

    /// What `recover --lost-record` shows, with every unlisted generation tested.
    pub(super) async fn search(
        &mut self,
        removed: &[RemovedMember],
    ) -> Result<(AccessHeads, AccessFound)> {
        let mut candidates = Vec::new();
        // What the store received in the second in which the search begins does not count.
        self.lab.clock.advance(1);
        for _ in 0..ACCESS_ATTEMPTS_MAX {
            let (heads, _) = self.read(false, None).await?;
            let copy = self.copy.as_ref();
            let request = WorkerRequest::AccessSearch {
                config: Box::new(self.lab.auth.config.clone()),
                subkeys: self.subkeys(copy.map_or(KeyId::FIRST, VerifiedAccess::key_id)),
                branches: self.branches(&heads),
                copy: copy.map(|copy| Box::new(copy.record().clone())),
                candidates: self.object_keys(&candidates),
                removed: removed.to_vec(),
            };
            let found = match self.ask(request).await? {
                WorkerResponse::AccessFound(found) => *found,
                WorkerResponse::AccessChanged { .. } => continue,
                other => panic!("expected access-found, got {other:?}"),
            };
            candidates = found.unlisted.iter().map(|found| found.key_id).collect();
            let mut unlisted = found.unlisted.iter();
            if unlisted.all(|found| found.proof != GenerationProof::Untested) {
                return Ok((heads, found));
            }
        }
        Err(SpaceError::AccessChanged)
    }

    /// `recover --lost-record`, with an operator who agrees at once. Nothing if nothing is lost.
    pub(super) async fn recover_record(
        &mut self,
        removed: &[RemovedMember],
    ) -> Result<Option<Ending>> {
        for _ in 0..ACCESS_ATTEMPTS_MAX {
            let (heads, found) = self.search(removed).await?;
            let lost = found.proven();
            if lost.is_empty() {
                return Ok(None);
            }
            let recovery = AccessRecovery {
                found: &lost,
                removed,
            };
            let (id, master) = (self.lab.auth.config.space_id, &self.lab.master);
            let reading = &found.reading;
            let next = NextAccess::prepare_recovery(id, master, &heads, reading, recovery)?;
            let record = next.sign(&self.lab.auth.root)?;
            self.see(record.key_id());
            let replaced = self.replace(&heads, reading, &record, true).await?;
            if let report @ WorkerResponse::AccessReplaced { .. } = replaced {
                self.copy = Some(record.clone());
                return Ok(Some(Ending::InForce(record, Box::new(report))));
            }
        }
        Ok(Some(Ending::Overtaken))
    }

    /// Let the test look into objects of the generation `key_id`.
    fn see(&self, key_id: KeyId) {
        let key = zeroize::Zeroizing::new(self.keys(key_id).k_obj_root);
        let mut seen = self.lab.seen.lock().unwrap();
        seen.add_generations([(key_id, key)].into());
        self.lab.generations.lock().unwrap().push(key_id);
    }

    async fn replace(
        &self,
        heads: &AccessHeads,
        reading: &AccessReading,
        record: &VerifiedAccess,
        allow_undelivered: bool,
    ) -> Result<WorkerResponse> {
        let keys = &self.lab.auth.keys;
        let state = AccessHeads::join(None, Some(record), &[], keys).single(keys)?;
        let request = WorkerRequest::AccessReplace {
            config: Box::new(self.lab.auth.config.clone()),
            subkeys: self.subkeys(record.key_id()),
            branches: self.branches(heads),
            record: Box::new(record.record().clone()),
            if_match: reading.etag.clone(),
            authority: self.lab.lock_of(&state, vec![]),
            allow_undelivered,
        };
        self.ask(request).await
    }

    pub(super) async fn revoke(&mut self, host: &Host) -> VerifiedAccess {
        let revoked = Some(host.endpoint());
        self.publish(revoked, false).await.unwrap().complete()
    }

    pub(super) async fn rotate(&mut self) -> VerifiedAccess {
        self.publish(None, false).await.unwrap().complete()
    }

    /// Attach the Space on `host` as `kleya space attach` does.
    pub(super) async fn attach(&mut self, host: &Host) -> Result<SpaceIpcResponse> {
        for _ in 0..ACCESS_ATTEMPTS_MAX {
            let state = self.current().await?;
            let (grant, request) = self.attach_request(host, &state).await;
            let reply = host.ipc(request).await;
            let unauthorized = SpaceIpcErrorCode::Unauthorized;
            let refused = matches!(&reply, SpaceIpcResponse::Error { code, .. }
                if *code == unauthorized);
            if !refused {
                return Ok(reply);
            }
            let now = self.current().await?;
            let ended = now.revocations().ended_at(&grant).is_some();
            if now.key_id() == state.key_id() || ended {
                return Ok(reply);
            }
        }
        Err(SpaceError::AccessChanged)
    }

    /// A grant made in knowledge of `state`, and the request that delivers it.
    pub(super) async fn attach_request(
        &self,
        host: &Host,
        state: &AccessState,
    ) -> (SpaceGrant, SpaceIpcRequest) {
        let ipc_version = IPC_VERSION_V1;
        let enroll = host.ipc(SpaceIpcRequest::EnrollInfo { ipc_version }).await;
        let (auth, now) = (&self.lab.auth, self.lab.clock.now_unix());
        let keys = self.keys(state.key_id());
        let (role, until) = (GrantRole::Writer, now + 400 * DAY);
        let current = (state, &keys);
        let request = build_attach_request_of(auth, current, &enroll, role, vec![], now, until);
        let SpaceIpcRequest::AttachGrant { grant, .. } = &request else {
            panic!("expected attach-grant");
        };
        ((**grant).clone(), request)
    }

    /// One request for the current keys, sent again when a newer record comes in between.
    async fn ask_current(
        &mut self,
        build: impl Fn(&Self, &AccessState) -> WorkerRequest,
    ) -> Result<WorkerResponse> {
        for _ in 0..ACCESS_ATTEMPTS_MAX {
            let state = self.current().await?;
            match self.ask(build(self, &state)).await? {
                WorkerResponse::AccessChanged { .. } => {}
                answer => return Ok(answer),
            }
        }
        Err(SpaceError::AccessChanged)
    }

    pub(super) async fn gc(&mut self) -> Result<Collected> {
        let build = |machine: &Self, state: &AccessState| WorkerRequest::Gc {
            config: Box::new(machine.lab.auth.config.clone()),
            subkeys: machine.subkeys(state.key_id()),
            dry_run: false,
            lock: Some(machine.lab.lock_of(state, vec![])),
        };
        Ok(Collected::from(self.ask_current(build).await?))
    }

    pub(super) async fn check(&mut self) -> Vec<(String, RecordFailureReason)> {
        let build = |machine: &Self, state: &AccessState| WorkerRequest::RecoverCheck {
            config: Box::new(machine.lab.auth.config.clone()),
            subkeys: machine.subkeys(state.key_id()),
        };
        match self.ask_current(build).await.unwrap() {
            WorkerResponse::RecoverReport { failures, .. } => {
                failures.into_iter().map(|f| (f.key, f.reason)).collect()
            }
            other => panic!("expected recover-report, got {other:?}"),
        }
    }

    pub(super) async fn recover(
        &mut self,
        options: Options,
        apply: Option<ConfirmedPlan>,
    ) -> Result<WorkerResponse> {
        let build = |machine: &Self, state: &AccessState| WorkerRequest::RecoverLease {
            config: Box::new(machine.lab.auth.config.clone()),
            subkeys: machine.subkeys(state.key_id()),
            authority: machine.lab.lock_of(state, vec![machine.lab.ws.clone()]),
            mark: options.mark,
            accept_loss: options.accept_loss,
            apply: apply.clone(),
        };
        self.ask_current(build).await
    }

    /// A collection, or a repair that carries out `plan`.
    fn one_request(
        &self,
        state: &AccessState,
        options: Options,
        plan: Option<ConfirmedPlan>,
    ) -> WorkerRequest {
        let config = Box::new(self.lab.auth.config.clone());
        let subkeys = self.subkeys(state.key_id());
        if plan.is_none() {
            return WorkerRequest::Gc {
                config,
                subkeys,
                dry_run: false,
                lock: Some(self.lab.lock_of(state, vec![])),
            };
        }
        WorkerRequest::RecoverLease {
            config,
            subkeys,
            authority: self.lab.lock_of(state, vec![self.lab.ws.clone()]),
            mark: options.mark,
            accept_loss: options.accept_loss,
            apply: plan,
        }
    }

    /// Plan and repair, as an operator who answers yes at once.
    pub(super) async fn repair(&mut self, options: Options) -> Result<WorkerResponse> {
        let WorkerResponse::RecoverPlan(plan) = self.recover(options, None).await? else {
            return Ok(WorkerResponse::Ok);
        };
        let repaired = self.recover(options, Some(plan.confirmed())).await;
        self.lab.clock.advance(1);
        repaired
    }
}

impl Lab {
    /// The verified record in the store.
    pub(super) async fn access(&self) -> Option<VerifiedAccess> {
        let stored = self.disk.get(s3_keys::access()).await.unwrap()?;
        let (id, root) = (&self.auth.config.space_id, self.auth.root.public_key());
        VerifiedAccess::decode(&stored.bytes, id, root).ok()
    }

    pub(super) async fn put_access(&self, bytes: Vec<u8>) {
        let any = PutCondition::Unconditional;
        self.disk.put(s3_keys::access(), bytes, any).await.unwrap();
    }

    /// Live members that the store shows, and that have the keys of `record` neither from it nor
    /// with their grant. This reads the presences
    /// without the code under test beyond opening them.
    pub(super) async fn left_behind(&self, record: &VerifiedAccess) -> Vec<IrohEndpointId> {
        let (keys, now) = (self.seen(), self.clock.now_unix());
        let revocations = &record.record().revocations;
        let mut left = Vec::new();
        for key in self.keys(s3_keys::PEERS_PREFIX).await {
            let bytes = self.disk.get(&key).await.unwrap().unwrap().bytes;
            let opened = open_record::<PeerPresence>(&keys, &key, PEER_PRESENCE_AAD, &bytes);
            let Ok(presence) = opened else { continue };
            let grant = presence.grant.unwrap();
            let token = keys.endpoint_token(&grant.member);
            let ended = revocations
                .iter()
                .any(|entry| entry.concerns(&token) && !grant.revocations.contains(&entry.key_id));
            let encaps_key = &presence.mlkem768_encaps_key_b64;
            let digest = member_keys_digest(&grant.member_public_key, encaps_key).unwrap();
            let mut deliveries = record.record().deliveries.iter();
            let served = deliveries.any(|d| d.member == token && d.member_keys_digest == digest);
            let granted = grant.key_id == record.key_id();
            if !ended && now < grant.expires_at && !served && !granted {
                left.push(grant.member);
            }
        }
        left
    }
}

impl Lab {
    /// The bucket loses every access record.
    pub(super) async fn lose_records(&self) {
        self.delete(s3_keys::access()).await;
        for key in self.keys(s3_keys::ACCESS_HELD_PREFIX).await {
            self.delete(&key).await;
        }
    }
}

impl Host {
    /// The host loses its access record, which only a daemon that does not run can.
    pub(super) async fn lose_record(&mut self) {
        self.crash().await;
        let copy = self.node.state_dir().join("alpha/access.signed");
        if let Err(err) = std::fs::remove_file(copy) {
            assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        }
        self.spawn();
    }

    pub(super) fn endpoint(&self) -> IrohEndpointId {
        self.node.kleyad.endpoint_id
    }

    /// What the daemon does once a second, with the read that is due after a minute.
    pub(super) async fn poll(&self) -> bool {
        let daemon = self.daemon().daemon();
        let read = Box::pin(daemon.poll_access(true)).await;
        Box::pin(daemon.evict_ended_grant_if_needed()).await;
        read
    }

    /// Whether the Space is attached and not suspended.
    pub(super) async fn is_active(&self) -> bool {
        self.daemon().daemon().vfs().await.is_some()
    }

    pub(super) async fn refresh(&self, key_id: KeyId) -> SpaceIpcResponse {
        self.ipc(SpaceIpcRequest::RefreshAccess {
            ipc_version: IPC_VERSION_V1,
            key_id,
        })
        .await
    }

    /// Stop the daemon without a word to the bucket, and start another one.
    pub(super) async fn respawn(&mut self) {
        self.crash().await;
        self.spawn();
    }
}

/// The mark that the daemon of `host` has saved.
fn host_mark(host: &Host) -> LeaseMark {
    let (auth, state) = (&host.lab.auth, host.node.state_dir());
    let (name, id) = (&auth.config.space_name, auth.config.space_id);
    let marks = space_daemon::lease_marks::LeaseMarksFile::open(&state, name, id, &auth.keys);
    marks.unwrap().mark(&host.lab.ws).unwrap().unwrap()
}

/// The workspaces that a change has left as they were.
#[track_caller]
fn unreleased(ending: Ending) -> Vec<UnreleasedLease> {
    let Ending::InForce(_, report) = ending else {
        panic!("expected a record in force, got {ending:?}");
    };
    match *report {
        WorkerResponse::AccessReplaced { unreleased, .. } => unreleased,
        report => panic!("expected access-replaced, got {report:?}"),
    }
}

#[track_caller]
fn refused(response: SpaceIpcResponse) -> String {
    match response {
        SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Unauthorized,
            reason,
        } => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Notice {
    Poll,
    Request,
    Flush,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoked_host_is_suspended_and_its_edits_end_in_quarantine() {
    for (seed, notice) in [
        (0xF0, Notice::Poll),
        (0xF1, Notice::Request),
        (0xF2, Notice::Flush),
    ] {
        let lab = Lab::new(seed).await;
        let (host, mut machine) = (lab.host().await, Machine::new(&lab));
        host.hold(false).await;
        host.write("agent-1/early", b"stored in time").await;
        host.flush().await.unwrap();
        host.write("agent-1/late", b"not stored").await;
        lab.clock.advance(10);
        let record = machine.revoke(&host).await;
        let lease = lab.stored_lease().await.unwrap();
        assert_eq!(lease.holder, None);
        let released = lab.committed_files().await.unwrap();
        assert_eq!(released, files(&[("early", b"stored in time")]));

        host.line.clear();
        assert!(host.is_active().await);
        match notice {
            Notice::Poll => assert!(host.poll().await),
            Notice::Request => {
                assert_eq!(host.refresh(record.key_id()).await, SpaceIpcResponse::Ok);
            }
            Notice::Flush => {
                let refused = host.flush().await.unwrap_err();
                assert!(
                    matches!(refused, SpaceError::GrantRevoked { .. }),
                    "{refused}"
                );
                host.daemon().daemon().evict_ended_grant_if_needed().await;
            }
        }
        assert!(!host.is_active().await, "{notice:?}");
        assert_eq!(host.line.count(Op::Put, ""), 0, "{notice:?}");
        assert_eq!(host.leased().await, std::slice::from_ref(&lab.ws));

        // Only a new grant resumes it. The workspace went on without this host.
        assert_eq!(machine.attach(&host).await.unwrap(), SpaceIpcResponse::Ok);
        assert!(host.is_active().await);
        host.hold(true).await;
        assert_eq!(lab.keys("quarantine/").await.len(), 1);
        assert_eq!(host.read("agent-1/early").await.unwrap(), b"stored in time");
        assert_eq!(host.read("agent-1/late").await, None);
        host.write("agent-1/again", b"new").await;
        host.flush().await.unwrap();
        assert_eq!(machine.check().await, []);
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revoked_host_goes_on_only_while_the_store_is_out_of_reach() {
    let lab = Lab::new(0xF3).await;
    let (host, mut machine) = (lab.host().await, Machine::new(&lab));
    host.hold(false).await;
    machine.revoke(&host).await;
    host.line.before_each(|_| async { Act::Fail });
    for round in 0..3 {
        assert!(!host.poll().await);
        assert!(host.is_active().await);
        host.write("agent-1/file", &content(round)).await;
        assert_eq!(host.read("agent-1/file").await.unwrap(), content(round));
        let failed = host.flush().await.unwrap_err();
        assert!(matches!(failed, SpaceError::Storage { .. }), "{failed}");
    }
    host.line.clear();
    assert!(host.poll().await);
    assert!(!host.is_active().await);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_was_away_for_two_rotations_reads_and_writes_without_an_attach() {
    let lab = Lab::new(0xF4).await;
    let (away, here) = (lab.host().await, lab.host().await);
    let mut machine = Machine::new(&lab);
    away.hold(false).await;
    away.write("agent-1/first", &content(1)).await;
    away.flush().await.unwrap();
    away.line.before_each(|_| async { Act::Fail });

    let mut expected = files(&[("first", &content(1))]);
    for (name, seed) in [("second", 2), ("third", 3)] {
        lab.clock.advance(1);
        let record = machine.rotate().await;
        assert_eq!(here.refresh(record.key_id()).await, SpaceIpcResponse::Ok);
        here.hold(true).await;
        here.write(&format!("agent-1/{name}"), &content(seed)).await;
        here.flush().await.unwrap();
        expected.insert(name.to_owned(), content(seed));
    }
    assert_eq!(machine.copy.as_ref().unwrap().generation(), 3);
    assert!(!away.poll().await);

    away.line.clear();
    assert!(away.poll().await && away.is_active().await);
    away.hold(true).await;
    for (name, bytes) in &expected {
        assert_eq!(
            away.read(&format!("agent-1/{name}")).await.as_ref(),
            Some(bytes)
        );
    }
    away.write("agent-1/fourth", &content(4)).await;
    away.flush().await.unwrap();
    expected.insert("fourth".into(), content(4));
    assert_eq!(lab.committed_files().await, Ok(expected));
    assert_eq!(machine.check().await, []);
    // The presence says that it has the current keys.
    let (heads, reading) = machine.read(true, None).await.unwrap();
    let current = heads.records()[0].key_id();
    assert!(reading
        .members
        .iter()
        .all(|member| member.key_id == current));
    assert_eq!(reading.members.len(), 2);
    away.stop().await;
    here.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_without_a_delivery_reads_but_stores_nothing_until_it_is_attached() {
    let lab = Lab::new(0xF5).await;
    let (host, mut machine) = (lab.host().await, Machine::new(&lab));
    host.hold(false).await;
    host.write("agent-1/file", &content(1)).await;
    host.flush().await.unwrap();
    let presence = lab.keys(s3_keys::PEERS_PREFIX).await.pop().unwrap();
    let any = PutCondition::Unconditional;
    lab.disk
        .put(&presence, b"damaged".to_vec(), any)
        .await
        .unwrap();
    let refused_change = machine.publish(None, false).await.unwrap();
    assert!(
        matches!(refused_change, Ending::Refused(_)),
        "{refused_change:?}"
    );
    assert_eq!(lab.access().await, None);
    let ending = machine.publish(None, true).await.unwrap();
    let Ending::InForce(record, _) = ending else {
        panic!("expected a record in force, got {ending:?}");
    };

    let reason = refused(host.refresh(record.key_id()).await);
    assert!(reason.contains("kleya space attach"), "{reason}");
    assert!(host.is_active().await);
    assert_eq!(host.read("agent-1/file").await.unwrap(), content(1));
    host.write("agent-1/file", &content(2)).await;
    host.line.clear();
    let failed = host.flush().await.unwrap_err();
    assert!(
        matches!(failed, SpaceError::KeysNotDelivered { .. }),
        "{failed}"
    );
    assert_eq!(host.line.count(Op::Put, ""), 0);

    assert_eq!(machine.attach(&host).await.unwrap(), SpaceIpcResponse::Ok);
    host.hold(false).await;
    host.flush().await.unwrap();
    let stored = lab.committed_files().await.unwrap();
    assert_eq!(stored, files(&[("file", &content(2))]));
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_to_read_the_record_does_not_wait_for_a_flush() {
    let lab = Lab::new(0xEF).await;
    let (host, mut machine) = (lab.host().await, Machine::new(&lab));
    host.hold(false).await;
    host.write("agent-1/file", &content(1)).await;
    let (stopped, has_stopped) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    let pause = Mutex::new(Some((stopped, released)));
    host.line.before_each(move |request| {
        let is_upload = request.is(Op::Put, "packlets/");
        let pause = is_upload.then(|| pause.lock().unwrap().take()).flatten();
        async move {
            if let Some((stopped, released)) = pause {
                stopped.send(()).unwrap();
                released.await.unwrap();
            }
            Act::Go
        }
    });
    let saved = host.node.state_dir().join("alpha/access.signed");
    let revoke = async {
        has_stopped.await.unwrap();
        let record = machine.revoke(&host).await;
        let read = async {
            let limit = std::time::Duration::from_secs(20);
            let is_saved = async {
                while !saved.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            };
            let in_time = tokio::time::timeout(limit, is_saved).await.is_ok();
            release.send(()).unwrap();
            in_time
        };
        tokio::join!(host.refresh(record.key_id()), read)
    };
    let (flushed, (told, was_read)) = tokio::join!(host.flush(), revoke);
    assert!(was_read, "the record was read only after the flush");
    let stopped = matches!(flushed, Err(SpaceError::GrantRevoked { .. }));
    assert!(stopped, "{flushed:?}");
    assert_eq!(told, SpaceIpcResponse::Ok);
    assert!(!host.is_active().await);
    host.stop().await;
}

/// Where a daemon that `line` connects to the bucket reads the access record.
fn source_of(lab: &Lab, line: &Arc<Line>) -> AccessSource {
    AccessSource {
        store: Arc::clone(line) as Arc<dyn ObjectStore>,
        space_id: lab.auth.config.space_id,
        root_public_key: lab.auth.root.public_key().clone(),
        keys: lab.auth.keys.clone(),
        format: Arc::new(FormatFollower::new(
            PathBuf::from("unused"),
            lab.auth.config.space_name.clone(),
            SPACE_FORMAT,
        )),
    }
}

/// A daemon takes a record over while it may already read the next one.
#[tokio::test]
async fn peers_are_never_judged_by_an_older_record_again() {
    let lab = Lab::new(0xDB).await;
    let (host, mut machine) = (lab.host().await, Machine::new(&lab));
    let state = machine.current().await.unwrap();
    let (grant, _) = machine.attach_request(&host, &state).await;
    let source = source_of(&lab, &lab.line());
    let dir = crate::short_tmp();
    let follower = AccessFollower::new(dir.path().join("access.signed"));
    follower.load(&source).await.unwrap();
    let older = follower.refresh(&source).await.unwrap();
    follower.admit_peers(KeyId::FIRST, &older);
    follower.current().check_grant(&grant).unwrap();

    machine.revoke(&host).await;
    follower.refresh(&source).await.unwrap();
    for _ in 0..2 {
        let refused = follower.current().check_grant(&grant);
        let is_revoked = matches!(refused, Err(SpaceError::GrantRevoked { .. }));
        assert!(is_revoked, "{refused:?}");
        follower.admit_peers(KeyId::FIRST, &older);
    }
    host.stop().await;
}

#[tokio::test(start_paused = true)]
async fn the_record_is_read_again_after_a_minute() {
    let lab = Lab::new(0xDD).await;
    let line = lab.line();
    let dir = crate::short_tmp();
    let follower = AccessFollower::new(dir.path().join("access.signed"));
    assert!(!follower.poll(true).await, "no Space is attached");
    follower.set_source(Some(Arc::new(source_of(&lab, &line))));
    assert!(follower.poll(false).await);
    let mut read = Vec::new();
    let begun = tokio::time::Instant::now();
    while begun.elapsed().as_secs() < 2 * ACCESS_POLL_SECONDS + 1 {
        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        if follower.poll(false).await {
            read.push(begun.elapsed().as_secs());
        }
    }
    assert_eq!(read, [ACCESS_POLL_SECONDS, 2 * ACCESS_POLL_SECONDS]);
    // One that is asked for counts too.
    tokio::time::advance(std::time::Duration::from_secs(1)).await;
    assert!(follower.poll(true).await && !follower.poll(false).await);
    assert_eq!(line.count(Op::Access, "access.signed"), 4);
}

/// The connection is up and nothing comes back, as after a host was asleep.
#[tokio::test(start_paused = true)]
async fn a_read_of_the_record_that_is_never_answered_does_not_stop_the_next_one() {
    let lab = Lab::new(0xDC).await;
    let line = lab.line();
    let source = source_of(&lab, &line);
    let dir = crate::short_tmp();
    let follower = AccessFollower::new(dir.path().join("access.signed"));
    follower.load(&source).await.unwrap();
    line.before_each(|request| async move {
        if request.number == 0 {
            std::future::pending::<()>().await;
        }
        Act::Go
    });
    let begun = tokio::time::Instant::now();
    let (lost, answered) = tokio::join!(follower.refresh(&source), follower.refresh(&source));
    assert!(matches!(lost, Err(SpaceError::Storage { .. })), "{lost:?}");
    answered.unwrap();
    assert!(begun.elapsed() < std::time::Duration::from_secs(ACCESS_POLL_SECONDS));
}

/// The new key and epoch of a resumed workspace are signed under the access record of then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_is_resumed_although_the_keys_change_meanwhile() {
    let lab = Lab::new(0xFA).await;
    let (mut host, machine) = (lab.host().await, Machine::new(&lab));
    host.hold(false).await;
    host.write("agent-1/file", &content(1)).await;
    let before = lab.stored_lease().await.unwrap().epoch;
    host.respawn().await;
    lab.clock.advance(10);

    let machine = Mutex::new(Some(machine));
    host.line.before_each(move |request| {
        let is_lease = request.is(Op::Get, "leases/");
        let machine = is_lease.then(|| machine.lock().unwrap().take()).flatten();
        async move {
            if let Some(mut machine) = machine {
                assert_eq!(machine.rotate().await.generation(), 2);
            }
            Act::Go
        }
    });
    assert_eq!(host.deliver_grant().await, SpaceIpcResponse::Ok);
    assert!(host.holds().await);
    let resumed = lab.stored_lease().await.unwrap();
    assert_eq!(resumed.epoch, before + 1);
    // A repair can start from this lease, whether or not a flush follows.
    assert_eq!(host_mark(&host), LeaseMark::of(&resumed));
    assert_eq!(host.read("agent-1/file").await, Some(content(1)));
    host.flush().await.unwrap();
    host.stop().await;
}

/// An earlier version has kept a record of its own at the place that was taken over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_record_of_an_earlier_version_is_judged_like_one_that_is_read() {
    let lab = Lab::new(0xDE).await;
    let (host, revoked) = (lab.host().await, lab.host().await);
    let (mut first, mut second) = (Machine::new(&lab), Machine::new(&lab));
    let older = first.revoke(&revoked).await;
    let newer = first.rotate().await;
    lab.delete(s3_keys::access()).await;
    let ending = second.publish(None, true).await.unwrap();
    let Ending::InForce(foreign, _) = ending else {
        panic!("expected a record in force, got {ending:?}");
    };
    let (old, new) = (older.encode().unwrap(), newer.encode().unwrap());
    let held = s3_keys::access_held(&foreign.key_id());
    let foreign = foreign.encode().unwrap();
    for (own, other, in_force, is_held) in [
        (&old, new.clone(), &new, false),
        (&new, old.clone(), &new, false),
        (&new, b"damaged".to_vec(), &new, false),
        (&new, foreign, &new, true),
    ] {
        let dir = crate::short_tmp();
        let path = |name: &str| dir.path().join(name);
        std::fs::write(path("access.signed"), own).unwrap();
        std::fs::write(path("access.other"), &other).unwrap();
        let line = lab.line();
        let source = source_of(&lab, &line);
        if is_held {
            // Neither may be lost, so it waits until the bucket can be reached.
            line.before_each(|_| async { Act::Fail });
            let follower = AccessFollower::new(path("access.signed"));
            assert!(follower.load(&source).await.is_err());
            assert_eq!(std::fs::read(path("access.other")).unwrap(), other);
            line.before_each(|_| async { Act::Go });
        }
        // One that cannot be read now may be the newer one.
        let set_mode = |mode| {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(path("access.other"), mode).unwrap();
        };
        set_mode(0o000);
        if std::fs::read(path("access.other")).is_err() {
            let follower = AccessFollower::new(path("access.signed"));
            assert!(follower.load(&source).await.is_err());
        }
        set_mode(0o600);
        assert_eq!(std::fs::read(path("access.other")).unwrap(), other);
        let follower = AccessFollower::new(path("access.signed"));
        follower.load(&source).await.unwrap();
        assert_eq!(&std::fs::read(path("access.signed")).unwrap(), in_force);
        assert!(!path("access.other").exists());
        let kept = lab.keys(s3_keys::ACCESS_HELD_PREFIX).await;
        assert_eq!(kept.contains(&held), is_held, "{kept:?}");
        // Another attach has nothing left to judge.
        follower.load(&source).await.unwrap();
    }
    host.stop().await;
    revoked.stop().await;
}
