//! Changes of the keys during a flush, records that someone puts back or withholds, and what
//! `gc` and `recover` make of a revoked member's records.

use super::*;

/// Generation under which an object that starts with its own framing was sealed.
pub(super) fn sealed_under(lab: &Lab, bytes: &[u8]) -> Option<KeyId> {
    let keys = lab.seen();
    let known = lab.generations.lock().unwrap().clone();
    let holds = |id: &KeyId| bytes.windows(16).take(64).any(|part| part == id.as_bytes());
    let named = |id: &KeyId| String::from_utf8_lossy(bytes).contains(&id.to_hex());
    assert!(known.iter().all(|id| keys.holds(id)));
    known.into_iter().rev().find(|id| holds(id) || named(id))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rotation_at_every_request_of_a_flush_leaves_a_complete_snapshot() {
    let mut number = 0;
    let mut late = 0;
    loop {
        let lab = Lab::new(0xF6).await;
        let host = lab.host().await;
        host.hold(false).await;
        host.write("agent-1/kept", &content(1)).await;
        host.flush().await.unwrap();
        host.write("agent-1/new", &content(2)).await;
        let old: Vec<String> = lab.keys("").await;

        let machine = Machine::new(&lab);
        let rotated = Arc::new(Mutex::new(None));
        let slot = Arc::clone(&rotated);
        host.line.before(number, move || async move {
            let mut machine = machine;
            let record = machine.rotate().await;
            *slot.lock().unwrap() = Some(record.key_id());
        });
        host.flush().await.unwrap();
        let requests = host.line.requests();
        let Some(key_id) = rotated.lock().unwrap().take() else {
            assert!(number > 5, "{requests:?}");
            break;
        };
        let expected = files(&[("kept", &content(1)), ("new", &content(2))]);
        assert_eq!(lab.committed_files().await, Ok(expected), "at {number}");

        // Step 3 of the flush: the last look at the access record before the lease is stored.
        let lease = requests
            .iter()
            .rposition(|r| r.is(Op::Put, "leases/"))
            .unwrap();
        let looks = |r: &Request| r.is(Op::Access, s3_keys::access());
        let step = requests[..lease].iter().rposition(looks).unwrap();
        if number <= step {
            for key in lab.keys("").await {
                let is_data = ["leases/", "packlets/", "snapshots/"];
                let is_data = is_data.iter().any(|prefix| key.starts_with(prefix));
                let is_new = key.starts_with("leases/") || !old.contains(&key);
                if is_data && is_new {
                    let bytes = lab.disk.get(&key).await.unwrap().unwrap().bytes;
                    let abandoned = requests.iter().position(|r| r.is(Op::Put, &key));
                    let abandoned = abandoned.is_some_and(|at| at <= number);
                    let new = sealed_under(&lab, &bytes) == Some(key_id);
                    assert!(new || abandoned, "{key} at {number}");
                }
            }
        } else {
            late += 1;
        }
        host.write("agent-1/after", &content(3)).await;
        host.flush().await.unwrap();
        host.stop().await;
        number += 1;
    }
    assert!(late > 0 && number > late);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revocation_cannot_be_undone_by_restoring_an_older_record() {
    let lab = Lab::new(0xF7).await;
    let (mut host, revoked) = (lab.host().await, lab.host().await);
    let mut machine = Machine::new(&lab);
    let state = machine.current().await.unwrap();
    let first = machine.rotate().await;
    lab.clock.advance(1);
    let presence = s3_keys::peer_presence(&lab.auth.keys, &revoked.endpoint());
    let old_presence = lab.disk.get(&presence).await.unwrap().unwrap().bytes;
    let second = machine.revoke(&revoked).await;
    assert!(host.poll().await && revoked.poll().await);
    assert!(!revoked.is_active().await);

    let older = first.encode().unwrap();
    for (restart, shown) in [
        (false, Some(older.clone())),
        (false, None),
        (true, Some(older.clone())),
        (true, None),
        (true, Some(b"damaged".to_vec())),
    ] {
        match shown.clone() {
            Some(bytes) => lab.put_access(bytes).await,
            None => lab.delete(s3_keys::access()).await,
        }
        if restart {
            host.respawn().await;
            // Its grant is made in knowledge of the current record, so the attach needs it.
            let current = AccessHeads::join(None, Some(&second), &[], &lab.auth.keys);
            let current = current.single(&lab.auth.keys).unwrap();
            let (_, request) = machine.attach_request(&host, &current).await;
            assert_eq!(host.ipc(request).await, SpaceIpcResponse::Ok);
        } else {
            assert!(host.poll().await);
        }
        assert_eq!(lab.access().await.as_ref(), Some(&second), "{shown:?}");
        // A grant that was made in knowledge of the first generation only.
        let (_, request) = machine.attach_request(&revoked, &state).await;
        let reason = refused(revoked.ipc(request).await);
        assert!(reason.contains("revoked"), "{reason}");
        assert!(!revoked.is_active().await);
    }

    // The old presence is back, and its grant has not expired.
    let any = PutCondition::Unconditional;
    lab.disk.put(&presence, old_presence, any).await.unwrap();
    let third = machine.rotate().await;
    let token = lab.auth.keys.endpoint_token(&revoked.endpoint());
    let deliveries = &third.record().deliveries;
    assert!(deliveries.iter().all(|delivery| delivery.member != token));
    assert_eq!(deliveries.len(), 1);
    host.stop().await;
    revoked.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_host_refuses_a_store_that_hides_the_generation_of_its_grant() {
    let lab = Lab::new(0xF8).await;
    let mut machine = Machine::new(&lab);
    let mut host = lab.idle_host().await;
    host.spawn();
    let first = machine.current().await.unwrap();
    machine.rotate().await;
    let second = machine.current().await.unwrap();
    for damage in [false, true] {
        lab.delete(s3_keys::access()).await;
        if damage {
            lab.put_access(b"{}".to_vec()).await;
        }
        let (_, request) = machine.attach_request(&host, &second).await;
        let reason = refused(host.ipc(request).await);
        assert!(reason.contains("older record"), "{reason}");
        assert!(!host.is_active().await);
        // Nothing tells this host that there was a second generation.
        let mut other = lab.idle_host().await;
        other.spawn();
        let (_, request) = machine.attach_request(&other, &first).await;
        assert_eq!(other.ipc(request).await, SpaceIpcResponse::Ok);
        other.stop().await;
    }
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_conflict_stops_writes_until_one_record_replaces_both() {
    let lab = Lab::new(0xF9).await;
    let (host, revoked) = (lab.host().await, lab.host().await);
    let (mut first, mut second) = (Machine::new(&lab), Machine::new(&lab));
    host.hold(false).await;
    host.write("agent-1/file", &content(1)).await;
    let own = first.revoke(&revoked).await;
    assert!(host.poll().await);
    // The other machine has never seen that record, and the store hides it.
    lab.delete(s3_keys::access()).await;
    let ending = second.publish(None, true).await.unwrap();
    let Ending::InForce(other, _) = ending else {
        panic!("expected a record in force, got {ending:?}");
    };

    let held = s3_keys::access_held(&own.key_id());
    for _ in 0..2 {
        assert!(host.poll().await && host.is_active().await);
        assert_eq!(
            lab.keys(s3_keys::ACCESS_HELD_PREFIX).await,
            std::slice::from_ref(&held)
        );
        let failed = host.flush().await.unwrap_err();
        assert!(
            matches!(failed, SpaceError::AccessRecordRejected { .. }),
            "{failed}"
        );
        let reason = refused(host.refresh(other.key_id()).await);
        assert!(reason.contains("kleya space rotate-keys"), "{reason}");
        lab.delete(&held).await;
    }
    assert!(host.poll().await);
    // Every other command refuses, and changes nothing but to keep its own record.
    assert!(first.current().await.is_err() && first.gc().await.is_err());

    let joint = second.publish(None, true).await.unwrap();
    let Ending::InForce(joint, _) = joint else {
        panic!("expected a record in force, got {joint:?}");
    };
    assert!(joint.includes(&own.key_id()) && joint.includes(&other.key_id()));
    assert!(joint
        .record()
        .revocations
        .iter()
        .any(|r| r.key_id == own.key_id()));
    assert!(host.poll().await);
    if host.flush().await.is_err() {
        // The first change of the other machine could not reach this host's newer presence.
        assert_eq!(second.attach(&host).await.unwrap(), SpaceIpcResponse::Ok);
        host.hold(true).await;
        host.flush().await.unwrap();
    }
    assert!(revoked.poll().await && !revoked.is_active().await);
    first.current().await.unwrap();
    assert_eq!(first.copy, Some(joint));
    host.stop().await;
    revoked.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gc_keeps_what_every_generation_needs_and_stops_at_late_records() {
    let lab = Lab::new(0xFA).await;
    let (host, revoked) = (lab.host().await, lab.host().await);
    let mut machine = Machine::new(&lab);
    revoked.hold(false).await;
    revoked.write("agent-1/kept", &content(1)).await;
    revoked.write("agent-1/dropped", &content(2)).await;
    revoked.flush().await.unwrap();
    let lease_key = lab.lease_key(&lab.ws);
    let old_lease = lab.disk.get(&lease_key).await.unwrap().unwrap().bytes;
    lab.clock.advance(10);
    machine.revoke(&revoked).await;
    assert!(host.poll().await);
    host.hold(false).await;
    host.remove("agent-1/dropped").await;
    host.write("agent-1/new", &content(3)).await;
    host.flush().await.unwrap();
    machine.rotate().await;
    assert!(host.poll().await);
    lab.clock.advance(60 * DAY);
    host.write("agent-1/newer", &content(4)).await;
    host.flush().await.unwrap();

    let collected = machine.gc().await.unwrap();
    assert!(collected.deleted > 0, "{collected:?}");
    let expected = [
        ("kept", content(1)),
        ("new", content(3)),
        ("newer", content(4)),
    ];
    let expected = expected.map(|(name, bytes)| (name.to_owned(), bytes));
    assert_eq!(lab.committed_files().await, Ok(expected.into()));
    lab.clock.advance(1);

    // The revoked member stores its old lease again.
    let before = lab.backup().await;
    let any = PutCondition::Unconditional;
    lab.disk.put(&lease_key, old_lease, any).await.unwrap();
    let stopped = machine.gc().await.unwrap_err();
    assert!(stopped.to_string().contains(&lease_key), "{stopped}");
    let failures = machine.check().await;
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].0, lease_key);
    lab.restore(&before).await;
    machine.gc().await.unwrap();
    host.stop().await;
    revoked.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lease_replaced_after_the_revocation_is_repaired_from_the_access_record() {
    let lab = Lab::new(0xFB).await;
    let revoked = lab.host().await;
    revoked.hold(false).await;
    revoked.write("agent-1/file", &content(1)).await;
    revoked.flush().await.unwrap();
    let mut machine = Machine::new(&lab);
    let lease_key = lab.lease_key(&lab.ws);

    // It replaces its lease between the change and the look after it, one second too late.
    let disk = Arc::clone(&lab.disk);
    let (clock, key) = (Arc::clone(&lab.clock), lease_key.clone());
    let hook = Mutex::new(false);
    machine.line.before_each(move |request| {
        let mut stored = hook.lock().unwrap();
        let replace = *stored && request.is(Op::List, "leases/");
        *stored |= request.is(Op::Put, s3_keys::access());
        let (disk, clock, key) = (Arc::clone(&disk), Arc::clone(&clock), key.clone());
        async move {
            if replace {
                clock.advance(1);
                let lease = disk.get(&key).await.unwrap().unwrap().bytes;
                let any = PutCondition::Unconditional;
                disk.put(&key, lease, any).await.unwrap();
            }
            Act::Go
        }
    });
    let ending = machine
        .publish(Some(revoked.endpoint()), false)
        .await
        .unwrap();
    machine.line.clear();
    let unreleased = unreleased(ending);
    assert_eq!(unreleased.len(), 1);
    assert_eq!(
        (&unreleased[0].key, unreleased[0].marked),
        (&lease_key, true)
    );
    assert_eq!(
        unreleased[0].reason,
        Some(RecordFailureReason::Revoked.into())
    );

    // Another machine sees the same and repairs it with what the access record keeps.
    let mut other = Machine::new(&lab);
    let ending = other.publish(None, false).await.unwrap();
    assert_eq!(super::unreleased(ending).len(), 1);
    let stopped = other.gc().await.unwrap_err();
    assert!(stopped.to_string().contains(&lease_key), "{stopped}");
    lab.clock.advance(1);
    let repaired = other.repair(Options::default()).await.unwrap();
    assert!(matches!(repaired, WorkerResponse::LeaseRecovered { .. }));
    assert_eq!(
        lab.committed_files().await.unwrap(),
        files(&[("file", &content(1))])
    );
    other.gc().await.unwrap();
    other.rotate().await;
    revoked.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gc_and_recover_say_what_they_changed() {
    for (seed, repairs) in [(0xFC, false), (0xFD, true)] {
        let lab = Lab::new(seed).await;
        let host = lab.host().await;
        host.hold(false).await;
        for round in 0..3 {
            host.write("agent-1/file", &content(round)).await;
            host.flush().await.unwrap();
        }
        lab.clock.advance(60 * DAY);
        if repairs {
            lab.delete(&lab.lease_key(&lab.ws)).await;
        }
        let backup = lab.backup().await;
        let mut number = 0;
        let (mut unchanged, mut stopped) = (0, 0);
        loop {
            lab.restore(&backup).await;
            lab.delete(s3_keys::git_lock()).await;
            let mut machine = Machine::new(&lab);
            let options = Options {
                mark: Some(host_mark(&host)),
                accept_loss: false,
            };
            let state = machine.current().await.unwrap();
            let plan = if repairs {
                let plan = into_plan(machine.recover(options, None).await.unwrap());
                Some(plan.confirmed())
            } else {
                None
            };
            let other = Machine::new(&lab);
            let hit = Arc::new(Mutex::new(false));
            let was_hit = Arc::clone(&hit);
            machine.line.before(number, move || async move {
                let mut other = other;
                other.publish(None, true).await.unwrap();
                *was_hit.lock().unwrap() = true;
            });
            let request = machine.one_request(&state, options, plan);
            let answer = machine.ask(request).await;
            if !*hit.lock().unwrap() {
                break;
            }
            let own = |r: &Request| r.op == Op::Delete || r.op == Op::Put;
            let changes = machine.line.requests();
            let mut changes = changes
                .iter()
                .filter(|r| own(r) && r.key != s3_keys::git_lock());
            match &answer {
                Ok(WorkerResponse::AccessChanged { records }) => {
                    assert_eq!(records.len(), 1);
                    assert_eq!(changes.next(), None, "at {number}");
                    unchanged += 1;
                }
                Err(err) => {
                    let said = err.to_string();
                    assert!(changes.next().is_some(), "at {number}: {said}");
                    stopped += 1;
                }
                // It was too late to matter.
                Ok(_) => {}
            }
            number += 1;
        }
        assert!(unchanged > 0, "{unchanged} {stopped} of {number}");
        host.stop().await;
    }
}
