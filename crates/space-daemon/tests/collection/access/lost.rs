//! The loss of every copy of the access record, and the record that replaces them.

use super::*;
use space_core::{
    access::VerifiedAccess,
    authority::{seal_record, OP_HEAD_AAD},
    crypto::{sign_op_head_record, sign_space_manifest_with_copy, sign_workspace_lease},
    limits::{ACCESS_UNLISTED_MAX, PACKLET_PREFIX_BYTES, RECORD_PUT_TIMEOUT_SECONDS},
    merkle::SNAP_PREFIX_BYTES,
    model::{worker::LeaseFailureReason, OpId, StoreCopyWindow},
};

/// A generation that is not one of the Space.
fn made_up(number: usize) -> KeyId {
    let mut bytes = [0xEE; 16];
    bytes[..8].copy_from_slice(&(number as u64).to_be_bytes());
    KeyId::from_bytes(bytes)
}

fn removed(member: IrohEndpointId, revoked_at: u64) -> RemovedMember {
    RemovedMember {
        endpoint_id: member,
        revoked_at,
    }
}

async fn put_raw(lab: &Lab, key: &str, bytes: Vec<u8>) {
    let any = PutCondition::Unconditional;
    lab.disk.put(key, bytes, any).await.unwrap();
}

#[track_caller]
fn in_force(ending: Option<Ending>) -> VerifiedAccess {
    match ending {
        Some(Ending::InForce(record, _)) => record,
        other => panic!("expected a record in force, got {other:?}"),
    }
}

fn lease_of(found: &AccessFound) -> &StoredWriting {
    let mut leases = found.writings.iter().filter(|w| w.workspace.is_some());
    let lease = leases.next().unwrap();
    assert!(leases.next().is_none(), "{found:?}");
    lease
}

async fn flush_file(host: &Host, name: &str, seed: u64) -> Blake3Digest {
    host.write(&format!("agent-1/{name}"), &content(seed)).await;
    host.flush().await.unwrap()
}

/// A host with one file of each of three generations, and a member whose access ended with the
/// second one. The access records of the last two are lost everywhere.
struct Scene {
    lab: Arc<Lab>,
    host: Host,
    /// Machine that has lost its copy.
    machine: Machine,
    former: (IrohEndpointId, HybridSigningKeyPair, SpaceGrant),
    former_until: u64,
    lost: [VerifiedAccess; 2],
}

const FILES: [(&str, u64); 3] = [("first", 1), ("second", 2), ("third", 3)];

impl Scene {
    async fn new(seed: u8) -> Self {
        let lab = Lab::new(seed).await;
        let (host, mut machine) = (lab.host().await, Machine::new(&lab));
        let state = machine.current().await.unwrap();
        let former = publish::put_presence_of(&lab, &state, 1, GrantRole::Writer).await;
        host.hold(false).await;
        flush_file(&host, "first", 1).await;
        lab.clock.advance(10);
        let ending = machine.publish(Some(former.0), true).await.unwrap();
        let second = in_force(Some(ending));
        let former_until = lab.clock.now_unix();
        assert!(host.poll().await);
        flush_file(&host, "second", 2).await;
        lab.clock.advance(10);
        let third = machine.rotate().await;
        assert!(host.poll().await);
        flush_file(&host, "third", 3).await;
        lab.clock.advance(10);
        Self {
            host,
            former,
            former_until,
            lost: [second, third],
            machine: Machine::new(&lab),
            lab,
        }
    }

    /// Lose the copies of the bucket and of the host. The machine of the scene has none.
    async fn lose(&mut self) {
        self.host.lose_record().await;
        self.lab.lose_records().await;
    }

    /// The former member stores a lease that names `snapshot`, with its old grant and the keys
    /// that it had.
    async fn put_former_lease(&self, snapshot: Blake3Digest) {
        let sealed = self.former_lease(snapshot).await;
        put_raw(&self.lab, &self.lab.lease_key(&self.lab.ws), sealed).await;
    }

    async fn former_lease(&self, snapshot: Blake3Digest) -> Vec<u8> {
        let (endpoint, signer, grant) = &self.former;
        let epoch = self.lab.stored_lease().await.unwrap().epoch + 1;
        let lease = sign_workspace_lease(
            signer,
            self.lab.auth.config.space_id,
            self.lab.ws.clone(),
            Some(*endpoint),
            Some(signer.public_key().clone()),
            epoch,
            LeaseMode::Optimistic,
            VcsMode::Jj,
            snapshot,
            self.lab.clock.now_unix(),
            Some(grant.clone()),
        );
        seal_record(&self.lab.auth.keys, LEASE_AAD, &lease.unwrap()).unwrap()
    }

    /// The former member stores an operation head in the same way. Returns its key.
    async fn put_former_op_head(&self) -> String {
        let (_, signer, grant) = &self.former;
        let (id, op) = (self.lab.auth.config.space_id, OpId::new("ab".repeat(32)));
        let (op, now) = (op.unwrap(), self.lab.clock.now_unix());
        let (ws, grant) = (Some(self.lab.ws.clone()), Some(grant.clone()));
        let head = sign_op_head_record(signer, id, op.clone(), ws, now, grant).unwrap();
        let (keys, key) = (
            &self.lab.auth.keys,
            s3_keys::op_head(&self.lab.auth.keys, &op),
        );
        put_raw(
            &self.lab,
            &key,
            seal_record(keys, OP_HEAD_AAD, &head).unwrap(),
        )
        .await;
        key
    }

    fn lost_ids(&self) -> [KeyId; 2] {
        self.lost.each_ref().map(VerifiedAccess::key_id)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn everything_stored_can_be_read_again_and_nobody_keeps_access() {
    let mut scene = Box::pin(Scene::new(0xC0)).await;
    // Another host was attached and then never seen again. Its presence is gone too.
    let mut offline = scene.lab.idle_host().await;
    offline.spawn();
    let mut owner = Machine::new(&scene.lab);
    assert_eq!(owner.attach(&offline).await.unwrap(), SpaceIpcResponse::Ok);
    let presence = s3_keys::peer_presence(&scene.lab.auth.keys, &offline.endpoint());
    scene.lab.delete(&presence).await;
    let state = owner.current().await.unwrap();
    scene.lose().await;

    let before = scene.lab.backup().await;
    let (_, found) = scene.machine.search(&[]).await.unwrap();
    assert_eq!(found.proven(), scene.lost_ids());
    assert_eq!((found.unlisted_total, found.unreadable_total), (2, 0));
    let lease = lease_of(&found);
    assert_eq!(lease.writer, Some(scene.host.endpoint()));
    assert_eq!((lease.reason, lease.overtaken), (None, None));
    let snapshot = scene.lab.stored_lease().await.unwrap().root_snapshot;
    assert_eq!(lease.snapshot, Some(snapshot));
    assert!(found.hosts.contains(&scene.host.endpoint()));
    assert_eq!(scene.lab.backup().await, before, "a search changes nothing");

    let ending = scene.machine.recover_record(&[]).await.unwrap();
    let new = in_force(ending);
    assert!(scene.lost_ids().iter().all(|id| new.includes(id)));
    assert_eq!(new.record().deliveries.len(), 0);
    assert_eq!(scene.lab.access().await.as_ref(), Some(&new));

    // Nobody goes on with what they were given before, listed or not.
    assert!(offline.poll().await && !offline.is_active().await);
    let (_, old_request) = owner.attach_request(&offline, &state).await;
    let reason = refused(offline.ipc(old_request).await);
    assert!(reason.contains("revoked"), "{reason}");
    let kept = scene.machine.publish(None, false).await.unwrap().complete();
    assert_eq!(kept.record().deliveries.len(), 0);

    // Whoever is attached again reads what was stored under every generation.
    for host in [&scene.host, &offline] {
        assert_eq!(
            scene.machine.attach(host).await.unwrap(),
            SpaceIpcResponse::Ok
        );
        host.hold(true).await;
        for (name, seed) in FILES {
            let read = host.read(&format!("agent-1/{name}")).await;
            assert_eq!(read, Some(content(seed)), "{name}");
        }
        scene.lab.clock.advance(10);
    }
    flush_file(&offline, "fourth", 4).await;
    scene.machine.gc().await.unwrap();
    assert_eq!(scene.machine.check().await, []);
    assert_eq!(scene.lab.committed_files().await.unwrap().len(), 4);
    // A second run finds nothing to do.
    assert!(scene.machine.recover_record(&[]).await.unwrap().is_none());
    scene.host.stop().await;
    offline.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_former_member_stays_out_and_its_late_lease_is_shown() {
    for (seed, is_named) in [(0xC1, false), (0xC2, true)] {
        let mut scene = Box::pin(Scene::new(seed)).await;
        let good = scene.lab.stored_lease().await.unwrap().root_snapshot;
        let older = Blake3Digest::hash(b"a snapshot of its choice");
        scene.lab.clock.advance(RECORD_PUT_TIMEOUT_SECONDS + 1);
        scene.put_former_lease(older).await;
        scene.lose().await;
        let former = scene.former.0;
        let named = removed(former, scene.former_until);
        let named = if is_named { vec![named] } else { vec![] };

        let (_, found) = scene.machine.search(&named).await.unwrap();
        let lease = lease_of(&found);
        assert_eq!((lease.writer, lease.snapshot), (Some(former), Some(older)));
        let overtaken = lease.overtaken.unwrap();
        assert_eq!(overtaken.key_id, scene.lost_ids()[1]);
        assert!(overtaken.since > scene.former_until);
        let revoked = LeaseFailureReason::from(RecordFailureReason::Revoked);
        assert_eq!(lease.reason, is_named.then_some(revoked));

        let new = in_force(scene.machine.recover_record(&named).await.unwrap());
        let ended = new.record().revocations.iter();
        assert_eq!(ended.count(), 1 + named.len());
        // Its grant has ended either way.
        scene.lab.clock.advance(1);
        scene.put_former_lease(older).await;
        let failures = scene.machine.check().await;
        let lease_key = scene.lab.lease_key(&scene.lab.ws);
        assert_eq!(failures, [(lease_key, RecordFailureReason::Revoked)]);
        let after = scene.machine.publish(None, true).await.unwrap();
        assert_eq!(in_force(Some(after)).record().deliveries.len(), 0);

        // The mark of a host that has not lost it leads the repair to the good snapshot.
        let options = Options {
            mark: Some(host_mark(&scene.host)),
            accept_loss: false,
        };
        scene.lab.clock.advance(1);
        let repaired = scene.machine.repair(options).await.unwrap();
        assert_eq!(into_recovered(repaired).1, good);
        assert_eq!(scene.machine.check().await, []);
        scene.host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn planted_objects_add_no_generation_and_hide_none() {
    let mut scene = Box::pin(Scene::new(0xC3)).await;
    scene.lose().await;
    let lab = Arc::clone(&scene.lab);
    // Copies of real objects under other names, and with the name of another generation.
    let mut planted = Vec::new();
    for (number, prefix) in ["snapshots/", "packlets/", "leases/", "peers/"]
        .iter()
        .enumerate()
    {
        let key = lab.keys(prefix).await.pop().unwrap();
        let mut bytes = lab.disk.get(&key).await.unwrap().unwrap().bytes;
        let own = store::sealed_under(&lab, &bytes).unwrap();
        let (from, to) = (own.to_hex(), made_up(number).to_hex());
        let text = String::from_utf8(bytes.clone()).ok();
        if let Some(text) = text.filter(|text| text.contains(&from)) {
            bytes = text.replace(&from, &to).into_bytes();
        } else {
            // Not where the bytes are found first: the ID of the first generation is all zeros,
            // and the random salt before it can end with a zero.
            let end = if *prefix == "packlets/" {
                PACKLET_PREFIX_BYTES
            } else {
                SNAP_PREFIX_BYTES
            };
            let id = &mut bytes[end - 16..end];
            assert_eq!(id, own.as_bytes());
            id.copy_from_slice(made_up(number).as_bytes());
        }
        let end = key.rsplit_once('.').unwrap().1;
        let name = format!("{prefix}{}.{end}", "ab".repeat(32));
        put_raw(&lab, &name, bytes).await;
        planted.push((made_up(number), name));
    }
    // Damaged objects that name a real one and are older than all that is genuine.
    let lost = scene.lost_ids();
    for number in 0..40 {
        let key = format!("quarantine/{number:064x}.sealed");
        let sealed = seal_record(&lab.auth.keys, b"other", &"x").unwrap();
        let text = String::from_utf8(sealed).unwrap();
        let text = text.replace(&KeyId::FIRST.to_hex(), &lost[0].to_hex());
        put_raw(&lab, &key, text.into_bytes()).await;
        lab.disk.set_stored_at(&key, 1).unwrap();
    }
    let unreadable = format!("roots/{}.sealed", "cd".repeat(32));
    put_raw(&lab, &unreadable, b"{}".to_vec()).await;

    let (_, found) = scene.machine.search(&[]).await.unwrap();
    let mut proven = found.proven();
    proven.sort_by_key(|id| *id != lost[0]);
    assert_eq!(proven, lost);
    for (key_id, name) in &planted {
        let mut unlisted = found.unlisted.iter();
        let one = unlisted.find(|one| one.key_id == *key_id).unwrap();
        assert_eq!((one.proof, &one.example), (GenerationProof::Fails, name));
    }
    assert_eq!(found.unreadable, [unreadable]);
    // Every object that does not open is named, so that the owner can delete it.
    let mut names: Vec<String> = planted.iter().map(|(_, name)| name.clone()).collect();
    names.sort();
    assert_eq!((found.unopened_total, &found.unopened), (4, &names));

    let new = in_force(scene.machine.recover_record(&[]).await.unwrap());
    assert_eq!(new.record().replaces.len(), 3);
    let made_up = planted.iter().map(|(key_id, _)| key_id);
    assert!(made_up.clone().all(|key_id| !new.includes(key_id)));
    scene.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn more_generations_than_one_run_tests_are_counted() {
    let mut scene = Box::pin(Scene::new(0xC4)).await;
    scene.lose().await;
    let lab = Arc::clone(&scene.lab);
    let sealed = seal_record(&lab.auth.keys, b"other", &"x").unwrap();
    let sealed = String::from_utf8(sealed).unwrap();
    // The scene has lost two.
    let room = ACCESS_UNLISTED_MAX - 2;
    for (number, more) in [(room - 1, 0), (room, 0), (room + 1, 1)] {
        for number in lab.keys("quarantine/").await.len()..number {
            let key = format!("quarantine/{number:064x}.sealed");
            let text = sealed.replace(&KeyId::FIRST.to_hex(), &made_up(number).to_hex());
            put_raw(&lab, &key, text.into_bytes()).await;
            lab.disk.set_stored_at(&key, 1).unwrap();
        }
        let (_, found) = scene.machine.search(&[]).await.unwrap();
        assert_eq!(found.unlisted_total, number as u64 + 2);
        assert_eq!(found.unlisted_total - found.unlisted.len() as u64, more);
        // The newest one is what is left out, and the total says so.
        assert_eq!(found.proven().len() as u64, 2 - more);
    }
    scene.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_record_that_a_host_still_has_is_not_replaced() {
    let mut scene = Box::pin(Scene::new(0xC5)).await;
    // Only the bucket loses its record.
    scene.lab.lose_records().await;
    assert!(scene.host.poll().await);
    assert!(scene.machine.recover_record(&[]).await.unwrap().is_none());
    let last = Some(scene.lost[1].clone());
    assert_eq!(
        (scene.lab.access().await, &scene.machine.copy),
        (last.clone(), &last)
    );

    // A host that nobody could ask comes back after a recovery.
    scene.lab.lose_records().await;
    let mut other = Machine::new(&scene.lab);
    let new = in_force(other.recover_record(&[]).await.unwrap());
    assert!(scene.host.poll().await);
    assert!(!scene.host.is_active().await);
    let state = other.current().await.unwrap();
    assert_eq!(state.key_id(), new.key_id());
    assert!(scene.host.flush().await.is_err());
    scene.host.stop().await;
}

/// The same with a lost record that nothing in the bucket shows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_record_without_a_trace_ends_in_a_conflict_that_gives_nobody_access() {
    let mut scene = Box::pin(Scene::new(0xC6)).await;
    let mut owner = Machine::new(&scene.lab);
    let traceless = owner.rotate().await;
    // The host learns of it, and its presence is the only object of that generation.
    assert!(scene.host.poll().await);
    let presence = s3_keys::peer_presence(&scene.lab.auth.keys, &scene.host.endpoint());
    scene.lab.delete(&presence).await;
    scene.lab.lose_records().await;

    let new = in_force(scene.machine.recover_record(&[]).await.unwrap());
    assert!(!new.includes(&traceless.key_id()));
    assert!(scene.host.poll().await);
    assert!(!scene.host.is_active().await);
    let held = s3_keys::access_held(&traceless.key_id());
    assert_eq!(scene.lab.keys(s3_keys::ACCESS_HELD_PREFIX).await, [held]);

    // As after every conflict, one record replaces both, and the entry for everyone stays.
    let joint = scene.machine.publish(None, true).await.unwrap();
    let joint = in_force(Some(joint));
    assert!(joint.includes(&new.key_id()) && joint.includes(&traceless.key_id()));
    assert_eq!(joint.record().revocations[0].member, None);
    assert_eq!(joint.record().deliveries.len(), 0);
    let host = &scene.host;
    assert_eq!(
        scene.machine.attach(host).await.unwrap(),
        SpaceIpcResponse::Ok
    );
    host.hold(true).await;
    flush_file(host, "after", 9).await;
    scene.host.stop().await;
}

/// A host that was revoked by a lost record without a trace does not poll. It must not refuse
/// for ever what the owner gives it later.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_a_lost_record_revoked_can_be_attached_again() {
    let mut scene = Box::pin(Scene::new(0xCA)).await;
    let mut owner = Machine::new(&scene.lab);
    let member = scene.host.endpoint();
    let ending = owner.publish(Some(member), true).await.unwrap();
    let traceless = in_force(Some(ending)).key_id();
    assert!(scene.host.poll().await && !scene.host.is_active().await);
    let release = scene.lab.lease_key(&scene.lab.ws);
    scene.lab.delete(&release).await;
    scene.lab.lose_records().await;
    let new = in_force(scene.machine.recover_record(&[]).await.unwrap());
    assert!(!new.includes(&traceless));

    let refused = scene.machine.attach(&scene.host).await.unwrap_err();
    assert!(
        refused.to_string().contains("kleya space rotate-keys"),
        "{refused}"
    );
    assert!(!scene.host.is_active().await);
    let joint = in_force(Some(scene.machine.publish(None, true).await.unwrap()));
    assert!(joint.includes(&traceless));
    let attached = scene.machine.attach(&scene.host).await.unwrap();
    assert_eq!(attached, SpaceIpcResponse::Ok);
    scene.host.stop().await;
}

/// What happens before one request of a recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Between {
    /// The machine stops there.
    Stop,
    /// The request takes effect, but the machine gets no answer.
    LoseAnswer,
    OtherRecovery,
    /// A host that still has the last record puts it back.
    PutBack,
}

/// Returns whether the request came.
async fn recover_with(between: Between, number: usize) -> bool {
    let mut scene = Box::pin(Scene::new(0xC7)).await;
    let (lab, last) = (Arc::clone(&scene.lab), scene.lost[1].clone());
    let former = scene.former.2.clone();
    scene.lose().await;
    let came = Arc::new(Mutex::new(false));
    let (hit, other) = (Arc::clone(&came), Machine::new(&lab));
    let (disk, bytes) = (Arc::clone(&lab.disk), last.encode().unwrap());
    let other = Arc::new(Mutex::new(Some(other)));
    scene.machine.line.before_each(move |request| {
        let is_due = request.number == number;
        *hit.lock().unwrap() |= is_due;
        let other = is_due.then(|| other.lock().unwrap().take()).flatten();
        let (disk, bytes) = (Arc::clone(&disk), bytes.clone());
        async move {
            match between {
                Between::Stop if request.number >= number => return Act::Fail,
                Between::LoseAnswer if is_due => return Act::LoseAnswer,
                Between::OtherRecovery if is_due => {
                    Box::pin(other.unwrap().recover_record(&[])).await.unwrap();
                }
                Between::PutBack if is_due => {
                    let absent = PutCondition::IfNoneMatchStar;
                    let _ = disk.put(s3_keys::access(), bytes, absent).await;
                }
                _ => {}
            }
            Act::Go
        }
    });
    let first = Box::pin(scene.machine.recover_record(&[])).await;
    scene.machine.line.clear();
    let came = *came.lock().unwrap();
    let context = format!("{between:?} at {number}: {first:?}");
    if matches!(between, Between::OtherRecovery | Between::PutBack) {
        assert!(first.is_ok(), "{context}");
    }

    // Another machine carries on, and then every generation is known and nothing is in conflict.
    let mut next = Machine::new(&lab);
    let again = Box::pin(next.recover_record(&[])).await.unwrap();
    assert!(again.is_none() || lab.access().await.is_some(), "{context}");
    let state = next.current().await.unwrap();
    let record = lab.access().await.unwrap();
    assert!(
        scene.lost_ids().iter().all(|id| record.includes(id)),
        "{context}"
    );
    assert!(state.revocations().ended_at(&former).is_some(), "{context}");
    let held = lab.keys(s3_keys::ACCESS_HELD_PREFIX).await;
    assert_eq!(held, Vec::<String>::new(), "{context}");
    assert!(
        next.recover_record(&[]).await.unwrap().is_none(),
        "{context}"
    );
    scene.host.stop().await;
    came
}

#[tokio::test(flavor = "multi_thread")]
async fn a_recovery_that_is_disturbed_at_any_request_can_be_repeated() {
    let mut running = tokio::task::JoinSet::new();
    for between in [
        Between::Stop,
        Between::LoseAnswer,
        Between::OtherRecovery,
        Between::PutBack,
    ] {
        for lane in 0..6 {
            running.spawn(async move {
                let mut number = lane;
                while Box::pin(recover_with(between, number)).await {
                    number += 6;
                }
                number
            });
        }
    }
    let ends = running.join_all().await;
    assert!(ends.iter().all(|end| *end > 20), "{ends:?}");
}

/// The manifest says when a bucket was copied. It can be of a lost generation itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_manifest_of_a_lost_generation_is_read_once_its_keys_are_known() {
    let mut scene = Box::pin(Scene::new(0xC8)).await;
    let (lab, any) = (Arc::clone(&scene.lab), PutCondition::Unconditional);
    let (root, name) = (&lab.auth.root, lab.auth.config.space_name.clone());
    let (vcs, first) = (VcsMode::Git, &lab.auth.keys);
    let manifest = sign_space_manifest(root, first, name, vcs, T0, vec![]).unwrap();
    // The store received every object again an hour later.
    let from = lab.clock.now_unix() + HOUR;
    let window = StoreCopyWindow {
        copied_after: from,
        copied_before: from + 60,
    };
    let manifest = sign_space_manifest_with_copy(root, &manifest, window).unwrap();
    let keys = SpaceDomainKeys::derive_from_master(&lab.master, scene.lost_ids()[0]);
    let (key, aad) = (s3_keys::manifest(), b"kleya-space-manifest-v1");
    put_sealed(lab.disk.as_ref(), &keys, key, aad, &manifest, any)
        .await
        .unwrap();
    scene.lose().await;
    lab.clock.advance(HOUR + 60);
    for key in lab.keys("").await {
        lab.disk.set_stored_at(&key, from + 1).unwrap();
    }
    let (_, found) = scene.machine.search(&[]).await.unwrap();
    assert_eq!(lease_of(&found).reason, None);
    in_force(scene.machine.recover_record(&[]).await.unwrap());
    assert_eq!(scene.machine.check().await, []);
    scene.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revocation_later_than_the_stores_time_is_refused() {
    let mut scene = Box::pin(Scene::new(0xC9)).await;
    scene.lose().await;
    let now = scene.lab.clock.now_unix();
    let member = scene.former.0;
    let later = scene
        .machine
        .recover_record(&[removed(member, now + 1)])
        .await;
    assert!(
        matches!(later, Err(SpaceError::Validation { .. })),
        "{later:?}"
    );
    assert_eq!(scene.lab.access().await, None);
    let last = scene.machine.recover_record(&[removed(member, now)]).await;
    in_force(last.unwrap());
    scene.host.stop().await;
}

/// The owner is told of everybody whose records will count and who may have lost access.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_host_that_nothing_shows_to_have_had_access_is_named() {
    let mut scene = Box::pin(Scene::new(0xCB)).await;
    scene.lose().await;
    let (host, former) = (scene.host.endpoint(), scene.former.0);
    let of = |found: &AccessFound, endpoint| {
        let mut unproven = found.unproven.iter();
        unproven
            .find(|writer| writer.endpoint_id == endpoint)
            .cloned()
    };
    let (_, found) = scene.machine.search(&[]).await.unwrap();
    // Two records are lost, and nothing proves which one is the newer.
    let writer = of(&found, host).unwrap();
    let lease = lease_of(&found);
    assert_eq!(writer.objects, 2, "its lease and its commit certificate");
    assert_eq!(
        (writer.example, writer.last_stored_at),
        (lease.key.clone(), lease.stored_at.unwrap())
    );
    // A presence alone will not count, so nobody has to decide about it.
    assert_eq!(of(&found, former), None);

    scene.lab.clock.advance(1);
    let key = scene.put_former_op_head().await;
    let stored_at = scene.lab.clock.now_unix();
    let (_, found) = scene.machine.search(&[]).await.unwrap();
    let writer = of(&found, former).unwrap();
    assert_eq!((writer.objects, writer.last_stored_at), (1, stored_at));
    assert_eq!(writer.example, key);
    let named = [removed(former, scene.former_until)];
    let (_, found) = scene.machine.search(&named).await.unwrap();
    assert_eq!(of(&found, former), None);
    scene.host.stop().await;
}

/// What is stored after the owner has seen the leases does not count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_that_the_search_did_not_see_does_not_count() {
    let mut scene = Box::pin(Scene::new(0xCC)).await;
    scene.lose().await;
    let sealed = scene.former_lease(Blake3Digest::hash(b"unseen")).await;
    let (lab, key) = (Arc::clone(&scene.lab), scene.lab.lease_key(&scene.lab.ws));
    let (disk, at) = (Arc::clone(&lab.disk), key.clone());
    scene.machine.line.before_each(move |request| {
        let is_due = request.is(Op::Put, s3_keys::access());
        let (disk, at, sealed) = (Arc::clone(&disk), at.clone(), sealed.clone());
        async move {
            if is_due {
                let any = PutCondition::Unconditional;
                disk.put(&at, sealed, any).await.unwrap();
            }
            Act::Go
        }
    });
    let ending = scene.machine.recover_record(&[]).await.unwrap();
    scene.machine.line.clear();
    let Some(Ending::InForce(_, report)) = ending else {
        panic!("expected a record in force, got {ending:?}");
    };
    let WorkerResponse::AccessReplaced {
        released,
        unreleased,
        ..
    } = *report
    else {
        panic!("expected access-replaced, got {report:?}");
    };
    assert_eq!((released.len(), unreleased.len()), (0, 1));
    let failures = scene.machine.check().await;
    assert_eq!(failures, [(key, RecordFailureReason::Revoked)]);
    scene.host.stop().await;
}

/// Whoever can write to the bucket can copy a genuine lease to any number of keys.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn copies_of_a_lease_do_not_count_as_leases() {
    let mut scene = Box::pin(Scene::new(0xCD)).await;
    scene.lose().await;
    let key = scene.lab.lease_key(&scene.lab.ws);
    let sealed = scene.lab.disk.get(&key).await.unwrap().unwrap().bytes;
    for number in 0..3 {
        let copy = format!("leases/{number:064x}.sealed");
        put_raw(&scene.lab, &copy, sealed.clone()).await;
    }
    let (_, found) = scene.machine.search(&[]).await.unwrap();
    assert_eq!(lease_of(&found).key, key);
    assert_eq!((found.writings.len(), found.writings_total), (4, 4));
    // Only one that names a snapshot counts towards the limit that stops the command.
    assert_eq!(found.writings[0].key, key, "copies come last");
    assert!(found.writings[1..]
        .iter()
        .all(|w| w.snapshot.is_none() && w.reason.is_some()));
    in_force(scene.machine.recover_record(&[]).await.unwrap());
    scene.host.stop().await;
}
