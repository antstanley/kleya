//! The steps of `revoke` and `rotate-keys` while others attach, publish or damage records.

use super::*;
use space_core::model::SpaceIpcErrorCode;
use space_daemon::service::error_code;
use std::sync::atomic::{AtomicBool, Ordering};

/// What happens before one request of the worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Intruder {
    NewHost,
    RevokedAgain,
    Restarted,
    UnknownKey,
    Damaged,
    Deleted,
    OtherOperator,
}

const INTRUDERS: [Intruder; 7] = [
    Intruder::NewHost,
    Intruder::RevokedAgain,
    Intruder::Restarted,
    Intruder::UnknownKey,
    Intruder::Damaged,
    Intruder::Deleted,
    Intruder::OtherOperator,
];

/// Hosts of one run. The first stays, the second is revoked and the third is new.
struct Scene {
    lab: Arc<Lab>,
    hosts: [Host; 3],
    other: Machine,
}

impl Scene {
    async fn new() -> Self {
        let lab = Lab::new(0xEA).await;
        let (stays, revoked) = (lab.host().await, lab.host().await);
        let mut new = lab.idle_host().await;
        new.spawn();
        revoked.hold(false).await;
        revoked.write("agent-1/file", &content(1)).await;
        revoked.flush().await.unwrap();
        lab.clock.advance(10);
        Self {
            other: Machine::new(&lab),
            hosts: [stays, revoked, new],
            lab,
        }
    }

    async fn intrude(&mut self, intruder: Intruder) {
        let (lab, any) = (&self.lab, PutCondition::Unconditional);
        let [stays, revoked, new] = &mut self.hosts;
        let presence = s3_keys::peer_presence(&lab.auth.keys, &stays.endpoint());
        match intruder {
            Intruder::NewHost => {
                assert_eq!(self.other.attach(new).await.unwrap(), SpaceIpcResponse::Ok);
            }
            Intruder::RevokedAgain => {
                self.other.attach(revoked).await.unwrap();
            }
            Intruder::Restarted => {
                stays.respawn().await;
                assert_eq!(
                    self.other.attach(stays).await.unwrap(),
                    SpaceIpcResponse::Ok
                );
            }
            Intruder::UnknownKey => {
                let key = format!("{}{}.sealed", s3_keys::PEERS_PREFIX, "ab".repeat(32));
                let bytes = sealed_under_unknown_key(lab);
                lab.disk.put(&key, bytes, any).await.unwrap();
            }
            Intruder::Damaged => {
                lab.disk
                    .put(&presence, b"damaged".to_vec(), any)
                    .await
                    .unwrap();
            }
            Intruder::Deleted => lab.delete(&presence).await,
            Intruder::OtherOperator => {
                self.other.publish(None, true).await.unwrap();
            }
        }
    }

    async fn stop(self) {
        for host in self.hosts {
            host.stop().await;
        }
    }
}

fn sealed_under_unknown_key(lab: &Lab) -> Vec<u8> {
    let unknown = SpaceDomainKeys::derive_from_master(&lab.master, KeyId::from_bytes([9; 16]));
    space_core::authority::seal_record(&unknown, PEER_PRESENCE_AAD, &"presence").unwrap()
}

/// Check that nobody is left behind without a word, and that no record is stored on an unread one.
async fn check_ending(
    lab: &Lab,
    ending: &Ending,
    (intruder, was_early, revoked): (Intruder, bool, IrohEndpointId),
    context: &str,
) {
    let stored = lab.access().await;
    match ending {
        Ending::InForce(record, report) => {
            let WorkerResponse::AccessReplaced {
                unreleased,
                undelivered,
                ..
            } = &**report
            else {
                panic!("{context}");
            };
            let named: Vec<_> = undelivered
                .iter()
                .flatten()
                .filter_map(|u| u.endpoint_id)
                .collect();
            for member in lab.left_behind(record).await {
                let overtaken = undelivered.is_none() || stored.as_ref() != Some(record);
                assert!(named.contains(&member) || overtaken, "{context}");
            }
            // What the last look before the write could see has stopped the write.
            let left = undelivered.as_ref().is_some_and(|left| !left.is_empty());
            assert!(!left || !was_early, "{context}");
            assert!(
                stored.is_some_and(|s| s.includes(&record.key_id())),
                "{context}"
            );
            let done = unreleased.is_empty();
            assert!(
                !done
                    || lab.stored_lease().await.unwrap().holder != Some(revoked)
                    || intruder == Intruder::RevokedAgain,
                "{context}"
            );
        }
        Ending::Refused(reading) => {
            let damages = [Intruder::UnknownKey, Intruder::Damaged];
            assert!(damages.contains(&intruder), "{context}");
            assert!(
                reading.undelivered_total > 0 && stored.is_none(),
                "{context}"
            );
        }
        Ending::Overtaken => panic!("{context}"),
    }
}

/// Number of the request that listed the presences for the last time before the record was
/// stored.
fn last_look(requests: &[Request]) -> Option<usize> {
    let stored = requests
        .iter()
        .rposition(|r| r.is(Op::Put, s3_keys::access()))?;
    requests[..stored]
        .iter()
        .rposition(|r| r.is(Op::List, s3_keys::PEERS_PREFIX))
}

/// Run a revocation in which `intruder` acts before request `number`. Returns whether the
/// request came.
async fn run_with(intruder: Intruder, number: usize) -> bool {
    let mut scene = Scene::new().await;
    let lab = Arc::clone(&scene.lab);
    let mut machine = Machine::new(&lab);
    let revoked = scene.hosts[1].endpoint();
    let (acts, turn) = tokio::sync::oneshot::channel::<()>();
    let (done, acted) = tokio::sync::oneshot::channel::<()>();
    let line = Arc::clone(&machine.line);
    line.before(number, move || async move {
        acts.send(()).unwrap();
        acted.await.unwrap();
    });
    let publishing = tokio::spawn(async move {
        let ending = Box::pin(machine.publish(Some(revoked), false))
            .await
            .unwrap();
        let requests = machine.line.requests();
        // This also drops `acts` if the request did not come.
        machine.line.clear();
        (machine, ending, last_look(&requests))
    });
    let came = turn.await.is_ok();
    if came {
        Box::pin(scene.intrude(intruder)).await;
        done.send(()).unwrap();
    }
    let (mut machine, ending, look) = publishing.await.unwrap();
    let context = format!("{intruder:?} before request {number}: {ending:?}");
    let was_early = came && look.is_some_and(|look| number <= look);
    check_ending(&lab, &ending, (intruder, was_early, revoked), &context).await;
    // Whatever happened, one more run finishes.
    let record = machine.publish(None, true).await.unwrap();
    let Ending::InForce(record, _) = record else {
        panic!("{context}, then {record:?}");
    };
    assert_eq!(lab.left_behind(&record).await, [], "{context}");
    scene.stop().await;
    came
}

#[tokio::test(flavor = "multi_thread")]
async fn access_replace_leaves_no_member_behind() {
    let mut running = tokio::task::JoinSet::new();
    for intruder in INTRUDERS {
        for lane in 0..4 {
            running.spawn(async move {
                let mut number = lane;
                while Box::pin(run_with(intruder, number)).await {
                    number += 4;
                }
                number
            });
        }
    }
    let ends = running.join_all().await;
    assert!(ends.iter().all(|end| *end > 10), "{ends:?}");
}

/// The record was in force until another operator replaced it, and only then does its writer hear
/// from the store, which refuses the repetition of the write.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_record_that_another_one_followed_at_once_is_not_called_void() {
    for can_look in [true, false] {
        let lab = Lab::new(0xEB).await;
        let host = lab.host().await;
        let (mut machine, other) = (Machine::new(&lab), Machine::new(&lab));
        let other = Arc::new(Mutex::new(Some(other)));
        let stored = Arc::new(AtomicBool::new(false));
        machine.line.before_each(move |request| {
            if request.is(Op::Put, s3_keys::access()) {
                stored.store(true, Ordering::SeqCst);
                return Box::pin(async { Act::RefuseRepetition }) as Step;
            }
            if !stored.load(Ordering::SeqCst) {
                return Box::pin(async { Act::Go });
            }
            let next = other.lock().unwrap().take();
            Box::pin(async move {
                let Some(mut next) = next else {
                    return if can_look { Act::Go } else { Act::Fail };
                };
                let ending = Box::pin(next.publish(None, true)).await.unwrap();
                assert!(matches!(ending, Ending::InForce(..)), "{ending:?}");
                Act::Go
            })
        });
        let revoked = host.endpoint();
        let result = Box::pin(machine.publish(Some(revoked), false)).await;
        let err = result.unwrap_err();
        assert_eq!(error_code(&err), SpaceIpcErrorCode::Io, "{err}");
        assert!(err.to_string().contains("may have been in force"), "{err}");
        // The first record revoked the member, and the one that followed it still does.
        let record = lab.access().await.unwrap();
        assert_eq!(record.record().replaces.len(), 2);
        assert_eq!(record.record().revocations.len(), 1);
        host.stop().await;
    }
}

/// The record that was in force is deleted or damaged before its writer hears from the store. A
/// store without a valid record does not show that another one came first.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_record_that_is_lost_at_once_is_not_called_void() {
    for damaged in [true, false] {
        let lab = Lab::new(0xEC).await;
        let mut machine = Machine::new(&lab);
        let stored = Arc::new(AtomicBool::new(false));
        let (disk, was_stored) = (Arc::clone(&lab.disk), Arc::clone(&stored));
        machine.line.before_each(move |request| {
            if request.is(Op::Put, s3_keys::access()) {
                was_stored.store(true, Ordering::SeqCst);
                return Box::pin(async { Act::RefuseRepetition }) as Step;
            }
            let is_next = was_stored.swap(false, Ordering::SeqCst);
            let disk = Arc::clone(&disk);
            Box::pin(async move {
                if is_next && damaged {
                    let any = PutCondition::Unconditional;
                    let put = disk.put(s3_keys::access(), b"damaged".to_vec(), any);
                    put.await.unwrap();
                } else if is_next {
                    disk.delete(s3_keys::access()).await.unwrap();
                }
                Act::Go
            })
        });
        let err = Box::pin(machine.publish(None, false)).await.unwrap_err();
        assert_eq!(error_code(&err), SpaceIpcErrorCode::Io, "{err}");
    }
}

/// The other way round: a whole revocation or rotation comes before each request of an attach.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attach_that_a_new_record_overtakes_ends_with_its_keys_or_is_refused() {
    for (seed, revokes) in [(0xEC, false), (0xED, true)] {
        let mut number = 0;
        loop {
            let lab = Lab::new(seed).await;
            let mut host = lab.idle_host().await;
            host.spawn();
            let (mut machine, mut other) = (Machine::new(&lab), Machine::new(&lab));
            let revoked = revokes.then(|| host.endpoint());
            let left = Arc::new(Mutex::new(None));
            let ended = Arc::clone(&left);
            host.line.before(number, move || async move {
                let ending = Box::pin(other.publish(revoked, false)).await.unwrap();
                let Ending::InForce(_, report) = ending else {
                    panic!("expected a record in force, got {ending:?}");
                };
                let WorkerResponse::AccessReplaced { undelivered, .. } = *report else {
                    panic!("expected access-replaced, got {report:?}");
                };
                *ended.lock().unwrap() = undelivered;
            });
            let reply = machine.attach(&host).await.unwrap();
            let Some(named) = left.lock().unwrap().take() else {
                break;
            };
            assert_eq!(named, [], "before request {number}");
            let record = lab.access().await.unwrap();
            let behind = lab.left_behind(&record).await;
            assert_eq!(behind, [], "before request {number}: {reply:?}");
            // An attach that had read the older record before goes on until the next look.
            let is_attached = reply == SpaceIpcResponse::Ok;
            // The daemon also looks by itself, and may have ended a revoked grant already.
            let has_read = host.poll().await;
            let may_have_ended = revokes && is_attached;
            assert!(
                has_read == is_attached || may_have_ended,
                "before request {number}, revokes: {revokes}"
            );
            assert_eq!(host.is_active().await, !revokes, "before request {number}");
            if revokes {
                if !is_attached {
                    let reason = refused(reply);
                    assert!(
                        reason.contains("revoked"),
                        "before request {number}: {reason}"
                    );
                }
                assert_eq!(machine.current().await.unwrap().key_id(), record.key_id());
            } else {
                assert!(is_attached, "before request {number}: {reply:?}");
                host.hold(false).await;
                host.write("agent-1/file", &content(1)).await;
                host.flush().await.unwrap();
            }
            host.stop().await;
            number += 1;
        }
        assert!(number >= 3, "{number}");
    }
}

/// The daemon is told to end after an attach has stored its presence, and before the rest of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attach_that_the_end_of_the_daemon_overtakes_leaves_no_presence() {
    let lab = Lab::new(0xEE).await;
    let mut host = lab.idle_host().await;
    host.spawn();
    let host = Arc::new(host);
    let state = Machine::new(&lab).current().await.unwrap();
    let (_, request) = Machine::new(&lab).attach_request(&host, &state).await;
    let presence = s3_keys::peer_presence(&lab.auth.keys, &host.endpoint());
    let has_ended = Arc::new(Mutex::new(false));
    let (ending, ended, bucket) = (Arc::clone(&host), Arc::clone(&has_ended), Arc::clone(&lab));
    host.line.before_each(move |request| {
        let is_access = request.is(Op::Access, s3_keys::access());
        let (host, ended) = (Arc::clone(&ending), Arc::clone(&ended));
        let (lab, presence) = (Arc::clone(&bucket), presence.clone());
        async move {
            let is_stored = !lab.keys(&presence).await.is_empty();
            if is_access && is_stored && !std::mem::replace(&mut *ended.lock().unwrap(), true) {
                let unmount = SpaceIpcRequest::Unmount {
                    ipc_version: IPC_VERSION_V1,
                    force: false,
                    offline: false,
                    discard: false,
                };
                let ended = SpaceIpcResponse::Unmounted {
                    store_retained: false,
                    durability: None,
                    stuck_mount: None,
                    lost_writes: None,
                    refused_writes: Vec::new(),
                    refused_writes_left_out: 0,
                    host_files_left: None,
                };
                assert_eq!(host.ipc(unmount).await, ended);
            }
            Act::Go
        }
    });
    let reply = host.ipc(request).await;
    host.line.clear();
    assert!(*has_ended.lock().unwrap());
    // By this `kleya` knows that the next daemon can do it.
    assert!(reply.is_stopping(), "{reply:?}");
    assert_eq!(lab.keys(s3_keys::PEERS_PREFIX).await, Vec::<String>::new());
    Arc::into_inner(host).unwrap().stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_store_error_before_the_write_changes_nothing() {
    let lab = Lab::new(0xEB).await;
    let host = lab.host().await;
    host.hold(false).await;
    let revoked = Some(host.endpoint());
    let mut number = 0;
    loop {
        let mut machine = Machine::new(&lab);
        let failed = Arc::new(Mutex::new(false));
        let fails = Arc::clone(&failed);
        machine.line.before_each(move |request| {
            let fail = request.number == number && !request.is(Op::Put, "");
            *fails.lock().unwrap() |= fail;
            let write = request.is(Op::Put, s3_keys::access());
            async move {
                if fail || write {
                    Act::Fail
                } else {
                    Act::Go
                }
            }
        });
        let ending = machine.publish(revoked, false).await;
        assert!(
            matches!(ending, Err(SpaceError::Storage { .. })),
            "{number}: {ending:?}"
        );
        assert_eq!(lab.access().await, None);
        assert_eq!(
            lab.keys(s3_keys::ACCESS_HELD_PREFIX).await,
            Vec::<String>::new()
        );
        if !*failed.lock().unwrap() {
            break;
        }
        number += 1;
    }
    assert!(number > 5);
    host.stop().await;
}

/// Store the presence of a member that has never run.
async fn put_presence(lab: &Lab, number: u64, (from, until): (u64, u64)) -> IrohEndpointId {
    let (endpoint, signer) = (
        endpoint_of(number),
        HybridSigningKeyPair::generate().unwrap(),
    );
    let grant = grant_to(
        lab,
        &lab.auth.access,
        (endpoint, &signer),
        GrantRole::Reader,
        (from, until),
    );
    store_presence(lab, &signer, grant, KeyId::FIRST).await;
    endpoint
}

/// The same for a member that joins now, and whose keys the caller gets.
pub(super) async fn put_presence_of(
    lab: &Lab,
    access: &AccessState,
    number: u64,
    role: GrantRole,
) -> (IrohEndpointId, HybridSigningKeyPair, SpaceGrant) {
    let (endpoint, signer) = (
        endpoint_of(number),
        HybridSigningKeyPair::generate().unwrap(),
    );
    let now = lab.clock.now_unix();
    let grant = grant_to(
        lab,
        access,
        (endpoint, &signer),
        role,
        (now, now + 400 * DAY),
    );
    store_presence(lab, &signer, grant.clone(), access.key_id()).await;
    (endpoint, signer, grant)
}

fn endpoint_of(number: u64) -> IrohEndpointId {
    let mut endpoint = [0xCC; 32];
    endpoint[..8].copy_from_slice(&number.to_be_bytes());
    IrohEndpointId::from_bytes(endpoint)
}

fn grant_to(
    lab: &Lab,
    access: &AccessState,
    (endpoint, signer): (IrohEndpointId, &HybridSigningKeyPair),
    role: GrantRole,
    (from, until): (u64, u64),
) -> SpaceGrant {
    let (root, key) = (&lab.auth.root, signer.public_key().clone());
    sign_space_grant(root, access, endpoint, key, role, vec![], from, until).unwrap()
}

async fn store_presence(
    lab: &Lab,
    signer: &HybridSigningKeyPair,
    grant: SpaceGrant,
    key_id: KeyId,
) {
    let encaps_key = MlKem768KeyPair::generate().unwrap().encapsulation_key_b64();
    let (auth, endpoint) = (&lab.auth, grant.member);
    let presence = sign_peer_presence(
        signer,
        auth.config.space_id,
        endpoint,
        Some(grant),
        None,
        vec![],
        vec![],
        key_id,
        encaps_key,
        None,
        lab.clock.now_unix(),
    );
    let key = s3_keys::peer_presence(&auth.keys, &endpoint);
    let any = PutCondition::Unconditional;
    let (disk, presence) = (lab.disk.as_ref(), presence.unwrap());
    put_sealed(disk, &auth.keys, &key, PEER_PRESENCE_AAD, &presence, any)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn undelivered_reasons() {
    let lab = Lab::new(0xEC).await;
    let (host, revoked) = (lab.host().await, lab.host().await);
    host.hold(false).await;
    let key_of = |host: &Host| s3_keys::peer_presence(&lab.auth.keys, &host.endpoint());
    let (own, other) = (key_of(&host), key_of(&revoked));
    let unknown = format!("{}{}.sealed", s3_keys::PEERS_PREFIX, "cd".repeat(32));
    let damaged = b"damaged".to_vec();
    let backup = lab.backup().await;
    for (key, bytes, reason) in [
        (&own, Some(damaged.clone()), UndeliveredReason::Unreadable),
        (&own, None, UndeliveredReason::NoPresence),
        (
            &unknown,
            Some(sealed_under_unknown_key(&lab)),
            UndeliveredReason::UnknownKey,
        ),
    ] {
        lab.restore(&backup).await;
        // What is stored under the revoked member's own key never counts.
        let any = || PutCondition::Unconditional;
        lab.disk.put(&other, damaged.clone(), any()).await.unwrap();
        match bytes {
            Some(bytes) => drop(lab.disk.put(key, bytes, any()).await.unwrap()),
            None => lab.delete(key).await,
        }
        let mut machine = Machine::new(&lab);
        let member = Some(revoked.endpoint());
        let ending = machine.publish(member, false).await.unwrap();
        let Ending::Refused(reading) = ending else {
            panic!("expected a refusal, got {ending:?}");
        };
        let reasons: Vec<_> = reading.undelivered.iter().map(|u| u.reason).collect();
        assert_eq!(reasons, [reason]);
        assert_eq!(lab.access().await, None);
        let ending = machine.publish(member, true).await.unwrap();
        let Ending::InForce(_, report) = ending else {
            panic!("expected a record in force, got {ending:?}");
        };
        let WorkerResponse::AccessReplaced { undelivered, .. } = *report else {
            panic!("expected access-replaced, got {report:?}");
        };
        let reasons: Vec<_> = undelivered.unwrap().iter().map(|u| u.reason).collect();
        assert_eq!(reasons, [reason]);
    }
    host.stop().await;
    revoked.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_record_has_room_for_256_members_and_expired_ones_do_not_count() {
    let lab = Lab::new(0xED).await;
    let live = (T0, T0 + DAY);
    let revoked = put_presence(&lab, 0, live).await;
    put_presence(&lab, 1, (T0 - DAY, T0 + 10)).await;
    for number in 2..ACCESS_MEMBERS_MAX as u64 + 2 {
        put_presence(&lab, number, live).await;
    }
    lab.clock.advance(20);
    let mut machine = Machine::new(&lab);
    let (_, reading) = machine.read(true, None).await.unwrap();
    assert_eq!((reading.members_total, reading.members.len()), (257, 256));
    assert_eq!(reading.undelivered[0].reason, UndeliveredReason::OverLimit);
    let refused = machine.publish(None, false).await.unwrap();
    assert!(matches!(refused, Ending::Refused(_)));

    let record = machine
        .publish(Some(revoked), false)
        .await
        .unwrap()
        .complete();
    assert_eq!(record.record().deliveries.len(), ACCESS_MEMBERS_MAX);
    put_presence(&lab, 999, (T0, T0 + DAY)).await;
    let refused = machine.publish(None, false).await.unwrap();
    let Ending::Refused(reading) = refused else {
        panic!("expected a refusal, got {refused:?}");
    };
    assert_eq!(reading.undelivered_total, 1);
    assert_eq!(reading.undelivered[0].reason, UndeliveredReason::OverLimit);
}
