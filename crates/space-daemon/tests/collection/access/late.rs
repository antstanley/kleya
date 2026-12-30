//! What a former member stores, or puts back, after its grant was revoked.

use super::*;
use crate::splice_gpgsig;
use space_core::{
    limits::GC_RETENTION_SECONDS,
    model::{root_plans_digest, CommitVcs, RootFailureReason, RootMarks},
};

/// One object as it is in the store.
type Object = (ObjectMeta, Vec<u8>);

impl Lab {
    async fn object(&self, key: &str) -> Object {
        let meta = self.disk.list(key).await.unwrap().remove(0);
        (meta, self.disk.get(key).await.unwrap().unwrap().bytes)
    }

    /// Store `object` again now, not at its old time.
    async fn store_now(&self, (meta, bytes): &Object) {
        let any = PutCondition::Unconditional;
        let bytes = bytes.clone();
        self.disk.put(&meta.key, bytes, any).await.unwrap();
    }
}

impl Machine {
    /// Plan new roots for the shared slices, or write those that were confirmed.
    async fn recover_roots(&mut self, apply: Option<Blake3Digest>) -> Result<WorkerResponse> {
        let build = |machine: &Self, state: &AccessState| WorkerRequest::RecoverRoots {
            config: Box::new(machine.lab.auth.config.clone()),
            subkeys: machine.subkeys(state.key_id()),
            authority: machine.lab.lock_of(state, vec![]),
            marks: RootMarks::default(),
            accept_loss: false,
            apply,
        };
        self.ask_current(build).await
    }
}

impl Host {
    async fn sign(&self, payload: &[u8]) -> SpaceIpcResponse {
        self.ipc(SpaceIpcRequest::SignCommit {
            ipc_version: IPC_VERSION_V1,
            workspace: self.lab.ws.clone(),
            vcs: CommitVcs::Git,
            payload_b64: B64.encode(payload),
        })
        .await
    }

    /// The file that tells Git whose signatures to accept.
    async fn allowed_signers(&self) -> String {
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        let ino = space_nfs::storage::VIRTUAL_ALLOWED_SIGNERS_INO;
        String::from_utf8(vfs.read(ino, 0, 65_536).await.unwrap().data).unwrap()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn late_records_are_listed_and_stop_a_collection_that_reads_them() {
    let lab = Lab::new(0xE0).await;
    let (host, revoked) = (lab.host().await, lab.host().await);
    let mut machine = Machine::new(&lab);
    revoked.hold(false).await;
    revoked.write("agent-1/file", &content(1)).await;
    revoked.flush().await.unwrap();
    let signed = revoked.sign(b"tree 0000\n\nmessage\n").await;
    assert!(
        matches!(signed, SpaceIpcResponse::CommitSigned { .. }),
        "{signed:?}"
    );
    let lease = lab.object(&lab.lease_key(&lab.ws)).await;
    let cert = lab.keys("commits/certs/").await.remove(0);
    // Another host takes the workspace over, so the edits of the first go to quarantine.
    host.hold(true).await;
    host.write("agent-1/file", &content(2)).await;
    host.flush().await.unwrap();
    revoked.write("agent-1/file", &content(3)).await;
    let fenced = revoked.flush().await.unwrap_err();
    assert!(matches!(fenced, SpaceError::LeaseFenced { .. }), "{fenced}");
    machine.revoke(&revoked).await;
    assert_eq!(machine.check().await, []);
    machine.gc().await.unwrap();

    lab.clock.advance(1);
    let backup = lab.backup().await;
    let quarantine = lab.keys("quarantine/").await.remove(0);
    for (object, stops) in [
        (lease, true),
        (lab.object(&quarantine).await, true),
        (lab.object(&cert).await, false),
    ] {
        lab.store_now(&object).await;
        let key = object.0.key;
        let late = (key.clone(), RecordFailureReason::Revoked);
        assert_eq!(machine.check().await, [late], "{key}");
        let collected = machine.gc().await;
        assert_eq!(collected.is_err(), stops, "{key}");
        if let Err(err) = collected {
            assert!(err.to_string().contains(&key), "{err}");
        }
        lab.restore(&backup).await;
        lab.clock.advance(1);
    }
    host.stop().await;
    revoked.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_that_a_former_member_stores_late_is_never_offered() {
    for (seed, given) in [(0xE1, true), (0xE2, false)] {
        let lab = Lab::new(seed).await;
        let revoked = lab.host().await;
        let mut machine = Machine::new(&lab);
        revoked.hold(false).await;
        revoked.write("agent-1/file", &content(1)).await;
        let first = revoked.flush().await.unwrap();
        let before = lab.backup().await;
        lab.clock.advance(1);
        revoked.write("agent-1/file", &content(2)).await;
        let second = revoked.flush().await.unwrap();
        let mark = host_mark(&revoked);
        let late = lab.object(&s3_keys::snapshot(&second)).await;
        if given {
            // The revocation comes before the second flush has stored anything.
            lab.restore(&before).await;
        }
        machine.revoke(&revoked).await;
        lab.clock.advance(1);
        lab.store_now(&late).await;
        lab.delete(&lab.lease_key(&lab.ws)).await;

        // Once the operator names the snapshot, and once the access record does.
        let options = Options {
            mark: given.then_some(mark),
            accept_loss: false,
        };
        let mut other = Machine::new(&lab);
        let plan = into_plan(other.recover(options, None).await.unwrap());
        assert_eq!(plan.base_snapshot, Some(first), "{given}");
        let repaired = other.repair(options).await.unwrap();
        assert_eq!(into_recovered(repaired).1, first, "{given}");
        assert_eq!(
            lab.committed_files().await,
            Ok(files(&[("file", &content(1))]))
        );
        revoked.stop().await;
    }
}

/// What a former member stores in the shared slices reaches no host, whether another host goes on
/// with them or the operator repairs them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shared_root_that_a_former_member_stores_late_does_not_count() {
    let lab = Lab::new(0xEE).await;
    let (host, revoked) = (lab.host().await, lab.host().await);
    let mut machine = Machine::new(&lab);
    revoked.put("shared/early", &content(1)).await;
    revoked.exchange().await;
    host.exchange().await;
    let first = lab.root(SharedSlice::Coord).await;
    let before = lab.backup().await;
    let known = lab.keys("").await;
    lab.clock.advance(1);
    revoked.put("shared/late", &content(2)).await;
    revoked.exchange().await;
    let mut late = vec![lab.object(SharedSlice::Coord.root_key()).await];
    for key in lab.keys("").await {
        let is_content = key.starts_with("packlets/") || key.starts_with("snapshots/");
        if is_content && !known.contains(&key) {
            late.push(lab.object(&key).await);
        }
    }

    lab.restore(&before).await;
    machine.revoke(&revoked).await;
    assert!(host.poll().await);
    lab.clock.advance(1);
    for object in &late {
        lab.store_now(object).await;
    }
    let refused = (
        SharedSlice::Coord.root_key().to_owned(),
        RecordFailureReason::Revoked,
    );
    assert_eq!(machine.check().await, [refused]);
    let damaged = lab.backup().await;

    let plans = machine.recover_roots(None).await.unwrap();
    let WorkerResponse::RecoverRootsPlan { roots: plans } = plans else {
        panic!("expected a plan, got {plans:?}");
    };
    let [plan] = plans.as_slice() else {
        panic!("only one root is damaged: {plans:?}");
    };
    assert_eq!(plan.reason, RootFailureReason::Revoked);
    assert_eq!(plan.base_snapshot, Some(first.root_snapshot));
    let confirmed = root_plans_digest(&plans).unwrap();
    let repaired = machine.recover_roots(Some(confirmed)).await.unwrap();
    assert!(matches!(repaired, WorkerResponse::RootsRecovered { .. }));
    assert_eq!(machine.check().await, []);

    lab.restore(&damaged).await;
    host.put("shared/ours", &content(3)).await;
    host.exchange().await;
    assert_eq!(machine.check().await, []);
    let mut next = lab.idle_host().await;
    next.spawn();
    let attached = machine.attach(&next).await.unwrap();
    assert_eq!(attached, SpaceIpcResponse::Ok);
    next.exchange().await;
    for (path, expected) in [("shared/early", content(1)), ("shared/ours", content(3))] {
        assert_eq!(next.content_at(path).await, Some(expected), "{path}");
    }
    let vfs = next.daemon().daemon().vfs().await.unwrap();
    assert_eq!(vfs.lookup_rel_path("shared/late").unwrap(), None);
    for host in [host, revoked, next] {
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_access_record_names_the_last_good_lease_for_machines_without_a_mark() {
    let lab = Lab::new(0xE3).await;
    let revoked = lab.host().await;
    let key = lab.lease_key(&lab.ws);
    let mut older = Vec::new();
    for round in 0..3 {
        // The first two leases have different epochs, and the last two the same one.
        if round < 2 {
            revoked.hold(round > 0).await;
        }
        revoked.write("agent-1/file", &content(round)).await;
        revoked.flush().await.unwrap();
        older.push(lab.object(&key).await);
        lab.clock.advance(1);
    }
    older.pop();
    Machine::new(&lab).revoke(&revoked).await;
    let backup = lab.backup().await;

    let missing = (None, RecordFailureReason::RolledBack);
    let older = older
        .iter()
        .map(|l| (Some(l), RecordFailureReason::RolledBack));
    for (lease, reason) in std::iter::once(missing).chain(older) {
        lab.restore(&backup).await;
        lab.delete(&key).await;
        if let Some((meta, bytes)) = lease {
            lab.put_back(meta, bytes).await;
        }
        let mut machine = Machine::new(&lab);
        assert_eq!(machine.check().await, [(key.clone(), reason)]);
        let stopped = machine.gc().await.unwrap_err();
        assert!(stopped.to_string().contains(&key), "{stopped}");
        // Another change neither releases that lease nor forgets the good one.
        let ending = machine.publish(None, false).await.unwrap();
        let unreleased = unreleased(ending);
        assert_eq!(unreleased.len(), 1);
        assert_eq!((&unreleased[0].key, unreleased[0].marked), (&key, true));

        lab.clock.advance(2);
        let mut other = Machine::new(&lab);
        other.repair(Options::default()).await.unwrap();
        let stored = lab.committed_files().await.unwrap();
        assert_eq!(stored, files(&[("file", &content(2))]), "{reason:?}");
        other.gc().await.unwrap();
    }
    revoked.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_attached_again_keeps_its_work_through_a_conflict() {
    for (seed, revokes_too) in [(0xE4, false), (0xE5, true)] {
        let lab = Lab::new(seed).await;
        let host = lab.host().await;
        let (mut first, mut second) = (Machine::new(&lab), Machine::new(&lab));
        host.hold(false).await;
        host.write("agent-1/file", &content(1)).await;
        host.flush().await.unwrap();
        first.revoke(&host).await;
        assert_eq!(first.attach(&host).await.unwrap(), SpaceIpcResponse::Ok);
        lab.clock.advance(1);
        host.hold(true).await;
        host.write("agent-1/file", &content(2)).await;
        host.flush().await.unwrap();
        let mark = host_mark(&host);

        // The store hides the record from a machine that has never seen it.
        lab.delete(s3_keys::access()).await;
        let member = revokes_too.then(|| host.endpoint());
        let ending = second.publish(member, true).await.unwrap();
        assert!(matches!(ending, Ending::InForce(..)), "{ending:?}");
        assert!(first.current().await.is_err());
        let ending = first.publish(None, true).await.unwrap();
        let Ending::InForce(joint, _) = ending else {
            panic!("expected a record in force, got {ending:?}");
        };
        assert_eq!(
            joint.record().revocations.len(),
            1 + usize::from(revokes_too)
        );

        assert!(host.poll().await);
        assert_eq!(host.is_active().await, !revokes_too);
        assert_eq!(first.check().await, []);
        lab.delete(&lab.lease_key(&lab.ws)).await;
        let options = Options {
            mark: Some(mark),
            accept_loss: false,
        };
        first.repair(options).await.unwrap();
        let stored = lab.committed_files().await.unwrap();
        assert_eq!(stored, files(&[("file", &content(2))]), "{revokes_too}");
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_operator_with_an_older_record_is_told_and_nothing_is_opened() {
    let lab = Lab::new(0xE6).await;
    let host = lab.host().await;
    let mut machine = Machine::new(&lab);
    let older = machine.rotate().await;
    let current = machine.rotate().await;
    // The copy, the record whose keys come with it, and whether that is enough.
    for (copy, keys, is_current) in [
        (None, None, false),
        (Some(&older), Some(&older), false),
        (Some(&current), Some(&older), false),
        (Some(&current), Some(&current), true),
    ] {
        machine.line.clear();
        let heads = AccessHeads::join(keys, None, &[], &lab.auth.keys);
        let key_id = keys.map_or(KeyId::FIRST, VerifiedAccess::key_id);
        let request = WorkerRequest::AccessRead {
            config: Box::new(lab.auth.config.clone()),
            subkeys: machine.subkeys(key_id),
            branches: machine.branches(&heads),
            copy: copy.map(|copy| Box::new(copy.record().clone())),
            with_members: true,
            revoked: None,
        };
        let answer = machine.ask(request).await.unwrap();
        let peers = machine.line.count(Op::Get, s3_keys::PEERS_PREFIX);
        if is_current {
            assert!(matches!(answer, WorkerResponse::AccessState(_)));
            assert_eq!(peers, 1);
            continue;
        }
        let WorkerResponse::AccessChanged { records } = answer else {
            panic!("expected access-changed, got {answer:?}");
        };
        assert_eq!(records, [current.record().clone()]);
        assert_eq!(peers, 0);
    }
    host.stop().await;
}

/// Sign an empty commit on `host`, write it into `repo`, and return it with the object key of
/// its attestation.
async fn commit(host: &Host, repo: &std::path::Path, message: &str) -> (String, String) {
    let tree = crate::run_git(repo, &["mktree"], Some(b"")).await;
    let tree = String::from_utf8(tree).unwrap();
    let who = "Agent <agent@kleya.test> 1760000000 +0000";
    let tree = tree.trim();
    let payload = format!("tree {tree}\nauthor {who}\ncommitter {who}\n\n{message}\n");
    let signed = host.sign(payload.as_bytes()).await;
    let SpaceIpcResponse::CommitSigned {
        sshsig_pem,
        payload_blake3,
        ..
    } = signed
    else {
        panic!("expected a signature, got {signed:?}");
    };
    let object = splice_gpgsig(payload.as_bytes(), &sshsig_pem);
    let args = ["hash-object", "-t", "commit", "-w", "--stdin"];
    let id = crate::run_git(repo, &args, Some(&object)).await;
    let key = s3_keys::commit_sig(&host.lab.auth.keys, &payload_blake3);
    (String::from_utf8(id).unwrap().trim().to_owned(), key)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commits_count_if_their_attestation_was_stored_before_the_revocation() {
    let lab = Lab::new(0xE7).await;
    let host = lab.host().await;
    let mut machine = Machine::new(&lab);
    let repo = crate::short_tmp();
    crate::run_git(repo.path(), &["init", "--quiet"], None).await;
    host.hold(false).await;
    let (old, attestation) = commit(&host, repo.path(), "before").await;
    host.flush().await.unwrap();
    let verify = |machine: &Machine, state: &AccessState, rev: &str| WorkerRequest::VerifyCommit {
        config: Box::new(machine.lab.auth.config.clone()),
        subkeys: machine.subkeys(state.key_id()),
        repo_path: repo.path().display().to_string(),
        rev: rev.to_owned(),
    };
    let signers = host.allowed_signers().await;
    lab.clock.advance(10);
    machine.revoke(&host).await;
    lab.clock.advance(1);
    // The host never noticed that it had no access, so it still has its former certificate.
    assert_eq!(machine.attach(&host).await.unwrap(), SpaceIpcResponse::Ok);
    let (between, _) = commit(&host, repo.path(), "between").await;
    host.hold(true).await;
    let (new, _) = commit(&host, repo.path(), "after").await;
    host.flush().await.unwrap();

    let in_time = lab.object(&attestation).await;
    lab.clock.advance(1);
    for is_late in [false, true] {
        if is_late {
            lab.store_now(&in_time).await;
        }
        for (rev, verifies) in [(&old, !is_late), (&between, true), (&new, true)] {
            let answer = machine.ask_current(|m, state| verify(m, state, rev)).await;
            let is_expected = match &answer {
                Ok(WorkerResponse::CommitVerified { verified, .. }) => *verified && verifies,
                Ok(WorkerResponse::CommitNotVerified { .. }) => !verifies,
                _ => false,
            };
            assert!(is_expected, "{rev} {is_late}: {answer:?}");
        }
    }

    // A verdict of a moment ago is none if the access record was replaced meanwhile.
    let mut number = 0;
    loop {
        let state = machine.current().await.unwrap();
        let (other, hit) = (Machine::new(&lab), Arc::new(Mutex::new(false)));
        let was_hit = Arc::clone(&hit);
        machine.line.before(number, move || async move {
            let mut other = other;
            other.publish(None, true).await.unwrap();
            *was_hit.lock().unwrap() = true;
        });
        let answer = machine.ask(verify(&machine, &state, &old)).await.unwrap();
        if !*hit.lock().unwrap() {
            assert!(
                matches!(answer, WorkerResponse::CommitNotVerified { .. }),
                "{answer:?}"
            );
            break;
        }
        assert!(
            matches!(answer, WorkerResponse::AccessChanged { .. }),
            "at {number}: {answer:?}"
        );
        number += 1;
    }
    assert!(number > 2, "{number}");

    // Git is told the earlier end of the old key, and the certificates' own end of the new ones.
    let ends = |text: &str| -> Vec<String> {
        let parts = text.split("valid-before=\"").skip(1);
        let mut ends: Vec<String> = parts.map(|p| p[..15].to_owned()).collect();
        ends.sort();
        ends
    };
    let (before, after) = (ends(&signers), ends(&host.allowed_signers().await));
    assert_eq!((before.len(), after.len()), (1, 3));
    assert!(after[0] < before[0] && after[1] >= before[0], "{after:?}");
    host.stop().await;
}

/// The record is made from what the store had a moment before. If the member goes on until it is
/// stored, and a collection runs in between, its last good lease still has its snapshot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_collection_before_the_record_is_stored_keeps_the_last_good_snapshot() {
    let lab = Lab::new(0xE8).await;
    let revoked = Arc::new(lab.host().await);
    let mut machine = Machine::new(&lab);
    revoked.hold(false).await;
    revoked.write("agent-1/file", &content(1)).await;
    let good = revoked.flush().await.unwrap();
    lab.clock.advance(GC_RETENTION_SECONDS + 1);

    let member = Arc::clone(&revoked);
    let other = Arc::new(tokio::sync::Mutex::new(Machine::new(&lab)));
    let (collector, clock) = (Arc::clone(&other), Arc::clone(&lab));
    let has_run = Arc::new(Mutex::new(false));
    let ran = Arc::clone(&has_run);
    machine.line.before_each(move |request| {
        let is_write = request.is(Op::Put, s3_keys::access());
        let (member, collector) = (Arc::clone(&member), Arc::clone(&collector));
        let (clock, ran) = (Arc::clone(&clock), Arc::clone(&ran));
        async move {
            if is_write {
                for number in 2..5 {
                    clock.clock.advance(1);
                    member.write("agent-1/file", &content(number)).await;
                    member.flush().await.unwrap();
                }
                collector.lock().await.gc().await.unwrap();
                *ran.lock().unwrap() = true;
            }
            Act::Go
        }
    });
    let ending = Box::pin(machine.publish(Some(revoked.endpoint()), false)).await;
    assert!(matches!(ending, Ok(Ending::InForce(..))), "{ending:?}");
    machine.line.clear();
    assert!(*has_run.lock().unwrap());
    assert_ne!(lab.stored_lease().await.unwrap().root_snapshot, good);

    lab.clock.advance(2);
    let repaired = other.lock().await.repair(Options::default()).await.unwrap();
    let WorkerResponse::LeaseRecovered { root_snapshot, .. } = repaired else {
        panic!("expected lease-recovered, got {repaired:?}");
    };
    assert_eq!(root_snapshot, good);
    assert_eq!(lab.files_of(&good).await.unwrap()["file"], content(1));
    Arc::into_inner(revoked).unwrap().stop().await;
}
