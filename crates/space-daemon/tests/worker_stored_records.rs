//! `kleya-spaced worker` against stored records that do not count: `gc` stops before it deletes
//! anything, and the `recover` requests repair copied buckets and leases that fail.

#![allow(clippy::unwrap_used, clippy::panic)]

#[path = "worker_stored_records/claims.rs"]
mod claims;
#[path = "worker_stored_records/parts.rs"]
mod parts;

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    authority::{
        open_record, COMMIT_CERT_AAD, COMMIT_SIG_AAD, LEASE_AAD, OP_HEAD_AAD, PEER_PRESENCE_AAD,
        QUARANTINE_AAD, SLICE_ROOT_AAD,
    },
    crypto::{
        s3_keys, sign_commit_signing_cert, sign_commit_sshsig_and_attest, sign_op_head_record,
        sign_peer_presence, sign_quarantine_record, sign_slice_root, sign_snapshot_header,
        sign_space_grant, sign_space_manifest, sign_space_manifest_with_copy, sign_workspace_lease,
        AttachSubkeys, HybridSigningKeyPair, MlKem768KeyPair, SnapshotContent, SpaceDomainKeys,
    },
    fakes::{first_access, FakeClock, InMemoryObjectStore},
    lost_files::SnapshotTree,
    merkle::{empty_workspace_digest, encode_snapshot, hash_directory, SnapshotBundle},
    model::{
        worker::{
            ConfirmedPlan, PlanSource, RecordFailureReason, RecoverPlan, RecoveredSource,
            WorkerLockAuthority, WorkerRequest, WorkerResponse,
        },
        AuthorIdentity, Blake3Digest, CommitVcs, GrantRole, IrohEndpointId, KeyId, KeyStoreKind,
        LeaseMark, LeaseMode, OpId, SharedSlice, SliceKind, SpaceConfig, SpaceGrant, SpaceManifest,
        SpaceName, StoreCopyWindow, VcsMode, WorkspaceLease, WorkspaceName,
    },
    ports::{
        Clock, Conditional, LeaseMarkStore, ObjectData, ObjectMeta, ObjectStore, PutCondition,
        StoredRecord,
    },
    shared::RootPosition,
    snapshot_parts::{seal_snapshot, SealedSnapshot},
    Result, SpaceError,
};
use space_daemon::{lease_marks::LeaseMarksFile, records::put_sealed, worker::execute_worker};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
};
use tempfile::TempDir;

const DAY: u64 = 86_400;
const T0: u64 = 1_760_000_000;
const MANIFEST_AAD: &[u8] = b"kleya-space-manifest-v1";

/// Store that records what was written and deleted.
struct Bucket {
    inner: InMemoryObjectStore,
    changes: Mutex<Vec<String>>,
    /// Key that is still listed but already deleted.
    vanished: Mutex<Option<String>>,
}

impl Bucket {
    /// Keys changed since the last call, without the Git lock that every repair takes.
    fn take_changes(&self) -> Vec<String> {
        let mut changes = std::mem::take(&mut *self.changes.lock().unwrap());
        changes.retain(|key| key != s3_keys::git_lock());
        changes
    }
}

#[async_trait::async_trait]
impl ObjectStore for Bucket {
    async fn get(&self, key: &str) -> Result<Option<ObjectData>> {
        self.inner.get(key).await
    }

    /// Refuses the keys that the S3 adapter refuses to request.
    async fn get_record(&self, key: &str) -> Result<Option<StoredRecord>> {
        if key.chars().any(char::is_control) || key.split('/').any(|part| part == "..") {
            let reason = format!("invalid S3 object key '{}'", key.escape_debug());
            return Err(SpaceError::Validation { reason });
        }
        if self.vanished.lock().unwrap().as_deref() == Some(key) {
            return Ok(None);
        }
        self.inner.get_record(key).await
    }

    async fn get_if_changed(&self, key: &str, etag: Option<&str>) -> Result<Conditional> {
        self.inner.get_if_changed(key, etag).await
    }

    async fn get_range(&self, key: &str, start: u64, end: u64) -> Result<Option<Vec<u8>>> {
        self.inner.get_range(key, start, end).await
    }

    async fn put(&self, key: &str, body: Vec<u8>, condition: PutCondition) -> Result<String> {
        self.changes.lock().unwrap().push(key.to_owned());
        self.inner.put(key, body, condition).await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        self.changes.lock().unwrap().push(key.to_owned());
        self.inner.delete(key).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectMeta>> {
        self.inner.list(prefix).await
    }
}

struct Fixture {
    clock: Arc<FakeClock>,
    bucket: Arc<Bucket>,
    state: TempDir,
    root: HybridSigningKeyPair,
    member: HybridSigningKeyPair,
    endpoint: IrohEndpointId,
    keys: SpaceDomainKeys,
    config: SpaceConfig,
    ws: WorkspaceName,
}

impl Fixture {
    fn new() -> Self {
        let root = HybridSigningKeyPair::generate().unwrap();
        let clock = Arc::new(FakeClock::new(T0));
        let bucket = Arc::new(Bucket {
            inner: InMemoryObjectStore::new(Arc::clone(&clock) as Arc<dyn Clock>),
            changes: Mutex::new(Vec::new()),
            vanished: Mutex::new(None),
        });
        let config = SpaceConfig {
            space_name: SpaceName::new("alpha").unwrap(),
            space_id: root.space_id(),
            bucket: "test-bucket".into(),
            prefix: String::new(),
            endpoint_url: None,
            region: None,
            key_store: KeyStoreKind::File,
            key_selector: None,
            cache_max_gib: 1,
            commit_signing: true,
            credential_sources: BTreeMap::new(),
            author_template: None,
            hydration: None,
            host_files: None,
        };
        let state = tempfile::tempdir().unwrap();
        std::fs::create_dir(state.path().join("alpha")).unwrap();
        Self {
            clock,
            bucket,
            state,
            root,
            member: HybridSigningKeyPair::generate().unwrap(),
            endpoint: IrohEndpointId::from_bytes([0x5A; 32]),
            keys: SpaceDomainKeys::derive_from_master(&[0x77; 32], KeyId::FIRST),
            config,
            ws: WorkspaceName::new("agent-1").unwrap(),
        }
    }

    /// Fixture whose bucket holds a manifest and one valid record of every kind.
    async fn filled() -> Self {
        let f = Self::new();
        f.put_manifest().await;
        let snapshot = f.put_snapshot(SliceKind::LeasedWorkspace, 2, "live").await;
        f.put_lease(2, T0, snapshot).await;
        let (id, some) = (f.root.space_id(), Some(f.grant()));
        let digest = f
            .put_snapshot(SliceKind::LeasedWorkspace, 1, "orphan")
            .await;
        let (member, ws, ep) = (&f.member, f.ws.clone(), f.endpoint);
        let quarantine =
            sign_quarantine_record(member, id, ws.clone(), 1, 2, ep, digest, T0, some.clone());
        let key = s3_keys::quarantine(&f.keys, &ws, 1, &ep);
        f.put(&key, QUARANTINE_AAD, &quarantine.unwrap()).await;
        let op = OpId::new("a".repeat(64)).unwrap();
        let key = s3_keys::op_head(&f.keys, &op);
        let op_head = sign_op_head_record(member, id, op, Some(ws), T0, some.clone()).unwrap();
        f.put(&key, OP_HEAD_AAD, &op_head).await;
        for slice in SharedSlice::ALL {
            let digest = f.put_snapshot(slice.kind(), 0, slice.as_str()).await;
            let first = RootPosition::new(1, digest);
            let root = sign_slice_root(member, id, slice.kind(), first, T0, ep, some.clone());
            f.put(slice.root_key(), SLICE_ROOT_AAD, &root.unwrap())
                .await;
        }
        f.put_presence(f.grant(), T0).await;
        f.bucket.take_changes();
        f
    }

    fn grant(&self) -> SpaceGrant {
        self.grant_until(T0 + DAY)
    }

    fn grant_until(&self, expires_at: u64) -> SpaceGrant {
        let member_key = self.member.public_key().clone();
        let role = GrantRole::Writer;
        sign_space_grant(
            &self.root,
            &first_access(&self.keys),
            self.endpoint,
            member_key,
            role,
            vec![],
            T0 - DAY,
            expires_at,
        )
        .unwrap()
    }

    fn subkeys(&self) -> AttachSubkeys {
        AttachSubkeys {
            domain_keys: self.keys.clone(),
            root_public_key: self.root.public_key().clone(),
            s3_credentials: None,
        }
    }

    async fn run(&self, request: WorkerRequest) -> Result<WorkerResponse> {
        let store = Arc::clone(&self.bucket) as Arc<dyn ObjectStore>;
        let response = execute_worker(request, Some(store), self.state.path()).await;
        // A lock that the worker released can be taken again once it has aged.
        let lock = s3_keys::git_lock();
        if self.bucket.inner.get(lock).await?.is_some() {
            self.bucket.inner.set_stored_at(lock, T0 - DAY)?;
        }
        response
    }

    async fn put<T: serde::Serialize + Sync>(&self, key: &str, aad: &[u8], record: &T) {
        let any = PutCondition::Unconditional;
        put_sealed(self.bucket.as_ref(), &self.keys, key, aad, record, any)
            .await
            .unwrap();
    }

    async fn put_manifest(&self) {
        let name = self.config.space_name.clone();
        let vcs = VcsMode::Both;
        let manifest = sign_space_manifest(&self.root, &self.keys, name, vcs, T0, vec![]).unwrap();
        self.put(s3_keys::manifest(), MANIFEST_AAD, &manifest).await;
    }

    async fn put_presence(&self, grant: SpaceGrant, updated_at: u64) {
        let (id, ep) = (self.root.space_id(), self.endpoint);
        let encaps_key = MlKem768KeyPair::generate().unwrap().encapsulation_key_b64();
        let presence = sign_peer_presence(
            &self.member,
            id,
            ep,
            Some(grant),
            None,
            vec![],
            vec![],
            KeyId::FIRST,
            encaps_key,
            None,
            updated_at,
        );
        let key = s3_keys::peer_presence(&self.keys, &ep);
        self.put(&key, PEER_PRESENCE_AAD, &presence.unwrap()).await;
    }

    /// Seal a snapshot without files; `salt` makes its digest differ from others.
    fn snapshot(&self, slice: SliceKind, epoch: u64, salt: &str) -> SealedSnapshot {
        let workspace = (slice == SliceKind::LeasedWorkspace).then(|| self.ws.clone());
        let root_tree = hash_directory(&[]).unwrap();
        let sign = |content: SnapshotContent| {
            let parent = Some(Blake3Digest::hash(salt.as_bytes()));
            let parent = parent.filter(|_| !content.is_part);
            let (id, grant) = (self.root.space_id(), Some(self.grant()));
            let (ws, by) = (workspace.clone(), self.endpoint);
            sign_snapshot_header(
                &self.member,
                id,
                slice,
                ws,
                epoch,
                1,
                parent,
                content,
                T0,
                by,
                grant,
            )
        };
        let directories = BTreeMap::from([(root_tree, Vec::new())]);
        let manifests = BTreeMap::new();
        if workspace.is_some() {
            let tree = SnapshotTree {
                roots: root_tree.into(),
                directories,
                manifests,
            };
            return seal_snapshot(&self.keys, &tree, sign).unwrap();
        }
        let bundle = SnapshotBundle {
            header: sign(root_tree.into()).unwrap(),
            directories,
            manifests,
        };
        let top = encode_snapshot(&self.keys, &bundle).unwrap();
        SealedSnapshot {
            parts: BTreeMap::new(),
            digest: Blake3Digest::hash(&top),
            top,
        }
    }

    async fn put_snapshot(&self, slice: SliceKind, epoch: u64, salt: &str) -> Blake3Digest {
        let sealed = self.snapshot(slice, epoch, salt);
        self.put_sealed_snapshot(&sealed).await;
        sealed.digest
    }

    async fn put_sealed_snapshot(&self, sealed: &SealedSnapshot) {
        let top = (&sealed.digest, &sealed.top);
        for (digest, bytes) in sealed.parts.iter().chain([top]) {
            let any = PutCondition::Unconditional;
            let key = s3_keys::snapshot(digest);
            self.bucket.put(&key, bytes.clone(), any).await.unwrap();
        }
    }

    fn lease_key(&self) -> String {
        s3_keys::workspace_lease(&self.keys, &self.ws)
    }

    async fn put_lease(&self, epoch: u64, updated_at: u64, snapshot: Blake3Digest) {
        // Signed by the root key, so that any `updated_at` can be tried.
        let lease = sign_workspace_lease(
            &self.root,
            self.root.space_id(),
            self.ws.clone(),
            Some(self.endpoint),
            Some(self.root.public_key().clone()),
            epoch,
            LeaseMode::Optimistic,
            VcsMode::Jj,
            snapshot,
            updated_at,
            None,
        )
        .unwrap();
        self.put(&self.lease_key(), LEASE_AAD, &lease).await;
    }

    async fn stored_lease(&self) -> WorkspaceLease {
        let key = self.lease_key();
        let stored = self.bucket.get(&key).await.unwrap().unwrap();
        open_record(&self.keys, &key, LEASE_AAD, &stored.bytes).unwrap()
    }

    /// Save a mark as the daemon of this host would.
    fn save_mark(&self, workspace: &WorkspaceName, mark: LeaseMark) {
        let (name, id) = (&self.config.space_name, self.root.space_id());
        let marks = LeaseMarksFile::open(self.state.path(), name, id, &self.keys).unwrap();
        marks.save(workspace, mark).unwrap();
    }

    fn forget_marks(&self) {
        let _ = std::fs::remove_file(self.state.path().join("alpha/lease-marks.json"));
    }

    fn lock(&self, workspaces: Vec<WorkspaceName>) -> Box<WorkerLockAuthority> {
        let (ml_seed, ed_seed) = ([0x61; 32], [0x62; 32]);
        let key = HybridSigningKeyPair::from_seeds(ml_seed, ed_seed).unwrap();
        let member = IrohEndpointId::from_bytes([0xBB; 32]);
        let now = self.clock.now_unix();
        let member_key = key.public_key().clone();
        let role = GrantRole::Writer;
        let grant = sign_space_grant(
            &self.root,
            &first_access(&self.keys),
            member,
            member_key,
            role,
            workspaces,
            now,
            now + 600,
        );
        Box::new(WorkerLockAuthority {
            member,
            workspace: self.ws.clone(),
            mldsa65_seed_b64: B64.encode(ml_seed),
            ed25519_seed_b64: B64.encode(ed_seed),
            grant: grant.unwrap(),
        })
    }

    async fn gc(&self, dry_run: bool) -> Result<WorkerResponse> {
        let lock = (!dry_run).then(|| self.lock(vec![]));
        self.run(WorkerRequest::Gc {
            config: Box::new(self.config.clone()),
            subkeys: Box::new(self.subkeys()),
            dry_run,
            lock,
        })
        .await
    }

    /// Both forms of `gc` must fail and leave the bucket as it is.
    async fn gc_must_stop(&self, case: &str) {
        for dry_run in [false, true] {
            let Err(err) = self.gc(dry_run).await else {
                panic!("gc did not stop: {case}");
            };
            assert_eq!(err.exit_code().code(), 74, "{case}: {err}");
            let text = err.to_string();
            assert!(text.contains("kleya space recover alpha"), "{case}: {err}");
        }
        assert_eq!(self.bucket.take_changes(), Vec::<String>::new(), "{case}");
    }

    async fn check(&self) -> Result<Report> {
        let request = WorkerRequest::RecoverCheck {
            config: Box::new(self.config.clone()),
            subkeys: Box::new(self.subkeys()),
        };
        self.run(request).await.map(Report::from)
    }

    async fn accept_copies(&self, manifest: &SpaceManifest, etag: &str) -> Result<WorkerResponse> {
        self.run(WorkerRequest::RecoverCopied {
            config: Box::new(self.config.clone()),
            subkeys: Box::new(self.subkeys()),
            manifest: Box::new(manifest.clone()),
            if_match: etag.to_owned(),
        })
        .await
    }

    async fn ask_about_lease(
        &self,
        mark: Option<LeaseMark>,
        apply: Option<ConfirmedPlan>,
    ) -> Result<WorkerResponse> {
        self.run(WorkerRequest::RecoverLease {
            config: Box::new(self.config.clone()),
            subkeys: Box::new(self.subkeys()),
            authority: self.lock(vec![self.ws.clone()]),
            mark,
            accept_loss: false,
            apply,
        })
        .await
    }

    async fn plan(&self, mark: Option<LeaseMark>) -> RecoverPlan {
        match self.ask_about_lease(mark, None).await.unwrap() {
            WorkerResponse::RecoverPlan(plan) => *plan,
            other => panic!("expected recover-plan, got {other:?}"),
        }
    }

    /// Ask for a plan and confirm it, as an operator who answers yes.
    async fn recover_lease(&self, mark: Option<LeaseMark>) -> Result<WorkerResponse> {
        match self.ask_about_lease(mark, None).await? {
            WorkerResponse::RecoverPlan(plan) => {
                self.ask_about_lease(mark, Some(plan.confirmed())).await
            }
            response => Ok(response),
        }
    }

    /// Give every object a new storage time, as copying a bucket does.
    async fn copy_everything(&self, at: u64) {
        self.clock.set(at);
        for meta in self.bucket.list("").await.unwrap() {
            self.bucket.inner.set_stored_at(&meta.key, at).unwrap();
        }
    }
}

struct Report {
    checked: u64,
    failures: Vec<(String, RecordFailureReason)>,
    window: Option<StoreCopyWindow>,
    manifest: SpaceManifest,
    etag: String,
}

impl From<WorkerResponse> for Report {
    fn from(response: WorkerResponse) -> Self {
        let WorkerResponse::RecoverReport {
            records_checked,
            failures,
            failures_total,
            proposed_window,
            manifest,
            manifest_etag,
        } = response
        else {
            panic!("expected a recover-report, got {response:?}");
        };
        assert_eq!(failures.len() as u64, failures_total);
        Self {
            checked: records_checked,
            failures: failures.into_iter().map(|f| (f.key, f.reason)).collect(),
            window: proposed_window,
            manifest: *manifest,
            etag: manifest_etag,
        }
    }
}

fn mark(epoch: u64, updated_at: u64, root_snapshot: Blake3Digest) -> LeaseMark {
    LeaseMark {
        epoch,
        updated_at,
        root_snapshot,
    }
}

#[tokio::test]
async fn one_refused_record_of_any_kind_stops_gc_before_it_deletes_anything() {
    let f = Fixture::filled().await;
    let garbage = f.snapshot(SliceKind::LeasedWorkspace, 1, "garbage");
    f.put_sealed_snapshot(&garbage).await;
    let garbage: BTreeSet<_> = garbage.parts.into_keys().chain([garbage.digest]).collect();
    f.clock.advance(2 * DAY);
    let any = PutCondition::Unconditional;
    let quarantine = f.bucket.list("quarantine/").await.unwrap()[0].key.clone();
    f.bucket.take_changes();

    let records = [
        f.lease_key(),
        quarantine,
        SharedSlice::UnionCas.root_key().to_owned(),
        SharedSlice::Coord.root_key().to_owned(),
    ];
    for key in &records {
        let original = f.bucket.get(key).await.unwrap().unwrap().bytes;
        f.bucket.inner.set_stored_at(key, T0 + 301).unwrap();
        f.gc_must_stop(&format!("{key} stored too late")).await;
        f.bucket.inner.set_stored_at(key, T0).unwrap();
        f.bucket.inner.set_multipart(key, true).unwrap();
        f.gc_must_stop(&format!("{key} uploaded in parts")).await;
        let garbled = b"not a record".to_vec();
        f.bucket.inner.put(key, garbled, any.clone()).await.unwrap();
        f.gc_must_stop(&format!("{key} garbled")).await;
        f.bucket
            .inner
            .put(key, original, any.clone())
            .await
            .unwrap();
        f.bucket.inner.set_stored_at(key, T0).unwrap();
    }

    // Once every record is as it was, only the garbage goes.
    let WorkerResponse::GcReport {
        unreferenced_snapshots,
        deleted,
        ..
    } = f.gc(false).await.unwrap()
    else {
        panic!("expected a gc-report");
    };
    assert_eq!((unreferenced_snapshots.len(), deleted), (2, 2));
    assert_eq!(BTreeSet::from_iter(unreferenced_snapshots), garbage);
    let changes = f.bucket.take_changes();
    assert_eq!(changes.len(), garbage.len());
    let keys = garbage.iter().map(s3_keys::snapshot).collect();
    assert_eq!(BTreeSet::from_iter(changes), keys);
}

#[tokio::test]
async fn a_lease_that_fails_its_mark_or_its_snapshot_stops_gc() {
    let f = Fixture::filled().await;
    let lease = f.stored_lease().await;
    let snapshot = s3_keys::snapshot(&lease.root_snapshot);

    // A snapshot that does not belong to the record that names it.
    f.put_lease(1, T0, lease.root_snapshot).await;
    f.bucket.take_changes();
    f.gc_must_stop(&format!("{snapshot} has a higher epoch than its lease"))
        .await;
    f.put_lease(2, T0, lease.root_snapshot).await;
    f.bucket.take_changes();

    // A lease that does not pass this host's mark, by its epoch, its time or its absence.
    for (epoch, updated_at) in [(3, T0), (2, T0 + 1)] {
        f.forget_marks();
        f.save_mark(&f.ws, mark(epoch, updated_at, lease.root_snapshot));
        f.gc_must_stop(&format!("mark {epoch}:{updated_at}")).await;
    }
    f.forget_marks();
    let gone = WorkspaceName::new("gone").unwrap();
    f.save_mark(&gone, mark(1, T0, lease.root_snapshot));
    f.gc_must_stop("marked workspace without a lease").await;

    f.forget_marks();
    f.save_mark(&f.ws, LeaseMark::of(&lease));
    f.gc(true).await.unwrap();
}

fn git(repo: &Path, args: &[&str], input: &[u8]) -> String {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "git {args:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// Store the certificate and attestation of one commit and write the commit into `repo`.
async fn put_signed_commit(f: &Fixture, repo: &Path) -> String {
    git(repo, &["init", "--quiet"], b"");
    let tree = git(repo, &["mktree"], b"");
    let who = "Agent <agent@example.com> 1760000000 +0000";
    let payload = format!("tree {tree}\nauthor {who}\ncommitter {who}\n\nsigned\n");
    let key = HybridSigningKeyPair::generate().unwrap();
    let cert = sign_commit_signing_cert(
        &f.member,
        f.root.space_id(),
        f.ws.clone(),
        2,
        f.endpoint,
        AuthorIdentity::new("Agent", "agent@example.com").unwrap(),
        key.public_key().clone(),
        T0,
        T0 + DAY,
        Some(f.grant()),
    )
    .unwrap();
    let vcs = CommitVcs::Git;
    let signed =
        sign_commit_sshsig_and_attest(&key, &cert, vcs, payload.as_bytes(), None, T0).unwrap();
    let cert_key = s3_keys::commit_cert(&f.keys, &cert.cert_id);
    f.put(&cert_key, COMMIT_CERT_AAD, &cert).await;
    let sig_key = s3_keys::commit_sig(&f.keys, &signed.attestation.payload_blake3);
    f.put(&sig_key, COMMIT_SIG_AAD, &signed.attestation).await;
    let armor = signed.sshsig_pem.trim_end().replace('\n', "\n ");
    let object = payload.replacen("\n\n", &format!("\ngpgsig {armor}\n\n"), 1);
    let args = ["hash-object", "-t", "commit", "-w", "--stdin"];
    git(repo, &args, object.as_bytes())
}

#[tokio::test]
async fn a_copied_bucket_is_accepted_by_a_window_in_the_manifest() {
    let f = Fixture::filled().await;
    let repo = tempfile::tempdir().unwrap();
    let rev = put_signed_commit(&f, repo.path()).await;
    let verify = || {
        f.run(WorkerRequest::VerifyCommit {
            config: Box::new(f.config.clone()),
            subkeys: Box::new(f.subkeys()),
            repo_path: repo.path().display().to_string(),
            rev: rev.clone(),
        })
    };
    let clean = f.check().await.unwrap();
    // Lease, quarantine, op head, slice root, certificate, attestation, presence and Git refs.
    assert_eq!((clean.checked, clean.failures.len()), (8, 0));
    assert_eq!(clean.window, None);
    f.gc(true).await.unwrap();
    let verified = verify().await.unwrap();
    assert!(matches!(verified, WorkerResponse::CommitVerified { .. }));

    // Ten days later everything is copied. The grants have expired since.
    let copied_at = T0 + 10 * DAY;
    f.copy_everything(copied_at).await;
    f.bucket
        .inner
        .set_stored_at(&f.lease_key(), copied_at + 60)
        .unwrap();
    f.clock.set(copied_at + 100);
    f.bucket.take_changes();
    assert!(f.gc(true).await.is_err());
    let refused = verify().await.unwrap();
    assert!(
        matches!(&refused, WorkerResponse::CommitNotVerified { reason }
            if reason.contains("kleya space recover")),
        "{refused:?}"
    );
    let report = f.check().await.unwrap();
    assert_eq!((report.checked, report.failures.len()), (8, 8));
    let time = RecordFailureReason::Time;
    assert!(report.failures.iter().all(|(_, reason)| *reason == time));
    let window = report.window.unwrap();
    let expected = (copied_at, copied_at + 60);
    assert_eq!((window.copied_after, window.copied_before), expected);

    let manifest = sign_space_manifest_with_copy(&f.root, &report.manifest, window).unwrap();
    let stale = f.accept_copies(&manifest, "\"another\"").await;
    assert!(matches!(stale, Err(SpaceError::Conflict { .. })));
    assert_eq!(f.bucket.take_changes(), Vec::<String>::new());
    let done = f.accept_copies(&manifest, &report.etag).await.unwrap();
    assert_eq!(done, WorkerResponse::Ok);
    assert_eq!(f.bucket.take_changes(), [s3_keys::manifest()]);
    assert_eq!(f.check().await.unwrap().failures, []);
    f.gc(true).await.unwrap();
    let verified = verify().await.unwrap();
    assert!(matches!(verified, WorkerResponse::CommitVerified { .. }));

    // The window is limited to the copies: an old record stored later is still refused.
    let op_head = f.bucket.list("refs/op_heads/").await.unwrap()[0]
        .key
        .clone();
    f.bucket
        .inner
        .set_stored_at(&op_head, copied_at + 61)
        .unwrap();
    let after = f.check().await.unwrap();
    assert_eq!(after.failures, [(op_head.clone(), time)]);
    f.bucket
        .inner
        .set_stored_at(&op_head, copied_at - 1)
        .unwrap();
    assert_eq!(f.check().await.unwrap().failures, [(op_head, time)]);
}

#[tokio::test]
async fn a_window_is_refused_while_any_record_would_still_fail() {
    let f = Fixture::filled().await;
    // The Node of the presence record is gone, and its grant has expired.
    f.put_presence(f.grant_until(T0 + 10), T0).await;
    f.copy_everything(T0 + 2 * DAY).await;
    let report = f.check().await.unwrap();
    let manifest =
        sign_space_manifest_with_copy(&f.root, &report.manifest, report.window.unwrap()).unwrap();

    // Written after the grant had expired: no window can make up for that.
    let presence = s3_keys::peer_presence(&f.keys, &f.endpoint);
    let valid = f.bucket.get(&presence).await.unwrap().unwrap().bytes;
    f.put_presence(f.grant_until(T0 + 10), T0 + 11).await;
    let grant = (presence.clone(), RecordFailureReason::Grant);
    assert!(f.check().await.unwrap().failures.contains(&grant));
    f.bucket.take_changes();
    let refused = f.accept_copies(&manifest, &report.etag).await.unwrap();
    let refused = Report::from(refused);
    assert_eq!(refused.failures, [grant]);
    assert_eq!(
        (refused.manifest, refused.etag),
        (report.manifest, report.etag.clone())
    );
    assert_eq!(f.bucket.take_changes(), Vec::<String>::new());

    let any = PutCondition::Unconditional;
    f.bucket.inner.put(&presence, valid, any).await.unwrap();
    let done = f.accept_copies(&manifest, &report.etag).await.unwrap();
    assert_eq!(done, WorkerResponse::Ok);
}

#[tokio::test]
async fn each_failure_is_reported_with_its_reason_and_only_time_is_offered_a_window() {
    let f = Fixture::filled().await;
    let lease = f.stored_lease().await;
    f.save_mark(&f.ws, mark(3, T0, lease.root_snapshot));
    f.bucket
        .inner
        .set_multipart("roots/coord.sealed", true)
        .unwrap();
    f.put("peers/elsewhere.sealed", LEASE_AAD, &lease).await;
    let quarantine = f.bucket.list("quarantine/").await.unwrap()[0].key.clone();
    f.bucket.inner.set_stored_at(&quarantine, T0 + 301).unwrap();
    // A record from the future fails because of time, but it was not copied.
    let op_head = f.bucket.list("refs/op_heads/").await.unwrap()[0]
        .key
        .clone();
    f.bucket.inner.set_stored_at(&op_head, T0 - 301).unwrap();
    f.bucket.take_changes();

    let report = f.check().await.unwrap();
    let mut failures = report.failures;
    failures.sort_by(|a, b| a.0.cmp(&b.0));
    let mut expected = vec![
        (f.lease_key(), RecordFailureReason::RolledBack),
        (
            "peers/elsewhere.sealed".to_owned(),
            RecordFailureReason::Invalid,
        ),
        (quarantine, RecordFailureReason::Time),
        (op_head, RecordFailureReason::Time),
        (
            "roots/coord.sealed".to_owned(),
            RecordFailureReason::Multipart,
        ),
    ];
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(failures, expected);
    let window = report.window.unwrap();
    assert_eq!(
        (window.copied_after, window.copied_before),
        (T0 + 301, T0 + 301)
    );

    f.bucket.inner.delete(&f.lease_key()).await.unwrap();
    let missing = (f.lease_key(), RecordFailureReason::RolledBack);
    assert!(f.check().await.unwrap().failures.contains(&missing));
    assert_eq!(f.bucket.take_changes(), Vec::<String>::new());
}

#[tokio::test]
async fn an_object_that_cannot_be_requested_fails_without_ending_the_check() {
    let f = Fixture::filled().await;
    let odd = [
        "leases/ws-\u{1b}[2J.sealed",
        "peers/../manifest-copy.sealed",
    ];
    let any = PutCondition::Unconditional;
    for key in odd {
        let bytes = b"{}".to_vec();
        f.bucket.inner.put(key, bytes, any.clone()).await.unwrap();
    }
    f.bucket.take_changes();
    let report = f.check().await.unwrap();
    assert_eq!(report.checked, 6 + 2);
    let invalid = RecordFailureReason::Invalid;
    let expected = odd.map(|key| (key.to_owned(), invalid));
    assert_eq!(report.failures, expected);

    f.gc_must_stop("a lease key that cannot be requested").await;
    let message = f.gc(true).await.unwrap_err().to_string();
    assert!(!message.chars().any(char::is_control), "{message:?}");
}

#[tokio::test]
async fn a_marked_lease_that_disappears_during_the_check_is_reported() {
    let f = Fixture::filled().await;
    let lease = f.stored_lease().await;
    *f.bucket.vanished.lock().unwrap() = Some(f.lease_key());
    assert_eq!(f.check().await.unwrap().failures, []);
    f.save_mark(&f.ws, LeaseMark::of(&lease));
    let missing = (f.lease_key(), RecordFailureReason::RolledBack);
    assert_eq!(f.check().await.unwrap().failures, [missing]);
}

fn recovered(response: Result<WorkerResponse>) -> (u64, Blake3Digest, RecoveredSource) {
    match response.unwrap() {
        WorkerResponse::LeaseRecovered {
            epoch,
            root_snapshot,
            source,
            ..
        } => (epoch, root_snapshot, source),
        other => panic!("expected lease-recovered, got {other:?}"),
    }
}

#[tokio::test]
async fn a_refused_lease_is_replaced_from_the_mark() {
    let f = Fixture::filled().await;
    let live = f.stored_lease().await.root_snapshot;
    f.save_mark(&f.ws, mark(2, T0, live));
    f.bucket.take_changes();
    assert_eq!(f.recover_lease(None).await.unwrap(), WorkerResponse::Ok);
    assert_eq!(f.bucket.take_changes(), Vec::<String>::new());

    // A lease from the far future is refused by everyone, and does not date its replacement.
    f.put_lease(9, T0 + 3_650 * DAY, live).await;
    let source = RecoveredSource::Mark;
    assert_eq!(recovered(f.recover_lease(None).await), (3, live, source));
    let lease = f.stored_lease().await;
    assert_eq!((lease.updated_at, lease.holder), (T0, None));
    assert_eq!((lease.mode, lease.vcs), (LeaseMode::Strict, VcsMode::Both));
    assert_eq!(f.check().await.unwrap().failures, []);

    // The worker never writes marks, so this host's mark is still the old one.
    f.bucket.inner.set_multipart(&f.lease_key(), true).unwrap();
    assert_eq!(recovered(f.recover_lease(None).await), (3, live, source));
    f.bucket.inner.delete(&f.lease_key()).await.unwrap();
    assert_eq!(recovered(f.recover_lease(None).await), (3, live, source));

    // The empty workspace has no snapshot object.
    f.forget_marks();
    let empty = empty_workspace_digest();
    let given = Some(mark(7, T0, empty));
    assert_eq!(recovered(f.recover_lease(given).await), (8, empty, source));
}

#[tokio::test]
async fn the_snapshot_comes_from_the_given_mark_or_else_from_the_stored_lease() {
    let f = Fixture::filled().await;
    let live = f.stored_lease().await.root_snapshot;
    let other = f.put_snapshot(SliceKind::LeasedWorkspace, 2, "other").await;
    let lost = Blake3Digest::hash(b"an object that is gone");
    let (from_mark, from_store) = (RecoveredSource::Mark, RecoveredSource::Store);
    for (host, given, expected) in [
        (
            (4, T0, live),
            Some((5, T0 - 9, other)),
            (6, other, from_mark),
        ),
        (
            (4, T0, live),
            Some((4, T0 + 1, other)),
            (5, other, from_mark),
        ),
        ((4, T0, live), Some((4, T0, other)), (5, other, from_mark)),
        (
            (4, T0, live),
            Some((3, T0 + 9, other)),
            (5, other, from_mark),
        ),
        ((4, T0, lost), None, (5, live, from_store)),
    ] {
        f.put_lease(2, T0, live).await;
        f.forget_marks();
        f.save_mark(&f.ws, mark(host.0, host.1, host.2));
        let given = given.map(|(epoch, at, digest)| mark(epoch, at, digest));
        assert_eq!(recovered(f.recover_lease(given).await), expected);
        let lease = f.stored_lease().await;
        // What the stored lease says about the workspace is kept.
        assert_eq!(
            (lease.mode, lease.vcs),
            (LeaseMode::Optimistic, VcsMode::Jj)
        );
        assert_eq!(lease.updated_at, T0 + 1);
    }

    // Of two marks for the same epoch the given one counts, and the epoch is above both.
    f.put_lease(2, T0, live).await;
    f.forget_marks();
    f.save_mark(&f.ws, mark(4, T0, live));
    let given = Some(mark(4, T0, other));
    assert_eq!(f.plan(given).await.base_snapshot, Some(other));
}

#[tokio::test]
async fn a_lease_is_not_invented_without_a_mark_or_a_snapshot() {
    let f = Fixture::filled().await;
    let lost = Blake3Digest::hash(b"an object that is gone");
    f.bucket.inner.delete(&f.lease_key()).await.unwrap();
    f.bucket.take_changes();
    for given in [None, Some(mark(u64::MAX, T0, lost))] {
        let err = f.recover_lease(given).await.unwrap_err();
        assert_eq!(err.exit_code().code(), 2, "{err}");
    }
    for meta in f.bucket.list("snapshots/").await.unwrap() {
        f.bucket.inner.delete(&meta.key).await.unwrap();
    }
    let nothing_left = f.plan(Some(mark(4, T0, lost))).await;
    assert_eq!(nothing_left.source, PlanSource::None);
    assert_eq!(nothing_left.base_snapshot, None);
    let no_next_epoch = Some(mark(u64::MAX, T0, empty_workspace_digest()));
    assert_eq!(
        f.recover_lease(no_next_epoch)
            .await
            .unwrap_err()
            .exit_code()
            .code(),
        2
    );
    assert_eq!(f.bucket.take_changes(), Vec::<String>::new());

    // A Space without a manifest can still get a workspace back, but nothing else.
    f.bucket.inner.delete(s3_keys::manifest()).await.unwrap();
    assert_eq!(f.check().await.err().unwrap().exit_code().code(), 2);
    let given = Some(mark(4, T0, empty_workspace_digest()));
    assert_eq!(recovered(f.recover_lease(given).await).0, 5);
    assert_eq!(f.stored_lease().await.vcs, VcsMode::Git);
}
