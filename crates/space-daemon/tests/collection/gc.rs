//! `kleya space gc` against the real flush, record and lock code.

use super::*;
use space_core::{
    authority::{QUARANTINE_AAD, SLICE_ROOT_AAD},
    crypto::sign_slice_root,
    limits::{GC_RETENTION_SECONDS, GIT_LOCK_RENEW_SECONDS, RECOVER_READS_MAX},
    model::QuarantineRecord,
};
use space_daemon::service::error_code;
use std::time::Duration;

/// Part of an error that says that a stored object is the problem.
const RECOVER_HINT: &str = "Check the Space with `kleya space recover alpha`";

/// Put an unreferenced snapshot and packlet into the bucket and return their keys.
async fn put_garbage(lab: &Lab, seed: u64) -> [String; 2] {
    let mut builder = PackletBuilder::new();
    let chunk = content(seed);
    builder
        .push_chunk(Blake3Digest::hash(&chunk), chunk)
        .unwrap();
    let packlet = builder.finish(&lab.auth.keys).unwrap();
    let key = s3_keys::packlet(&packlet.packlet_blake3);
    let any = PutCondition::Unconditional;
    lab.disk.put(&key, packlet.bytes, any).await.unwrap();
    let snapshot = lab.put_snapshot(&lab.draft(1, &[])).await;
    [s3_keys::snapshot(&snapshot), key]
}

/// Put `parked.bin` where flushes do not see it, so that nothing names its chunk any more, and
/// let everything stored so far reach the retention age.
async fn park_and_age(host: &Host, round: u64) -> [String; 2] {
    assert_eq!(host.read("agent-1/parked.bin").await, Some(content(2)));
    host.rename("agent-1/parked.bin", "agent-1/target/parked.bin")
        .await;
    host.flush().await.unwrap();
    let garbage = put_garbage(&host.lab, 1_000 + round).await;
    host.lab.clock.advance(DAY);
    garbage
}

/// Name the parked chunk again, together with a new file, and flush.
async fn unpark_and_flush(host: &Host, round: u64) {
    host.rename("agent-1/target/parked.bin", "agent-1/parked.bin")
        .await;
    host.write("agent-1/new.bin", &content(2_000 + round)).await;
    host.flush().await.unwrap();
}

async fn assert_intact(host: &Host, round: u64, garbage: &[String], case: &str) {
    let (kept, parked, new) = (content(1), content(2), content(2_000 + round));
    let expected = files(&[
        ("kept.bin", &kept),
        ("new.bin", &new),
        ("parked.bin", &parked),
    ]);
    assert_eq!(host.lab.committed_files().await, Ok(expected), "{case}");
    for key in garbage {
        let left = host.lab.disk.get(key).await.unwrap();
        assert!(left.is_none(), "{case}: {key} was not collected");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gc_interleaved_with_flush_keeps_committed_snapshot() {
    let lab = Lab::new(0xB1).await;
    let mut host = lab.host().await;
    host.hold(false).await;
    // Each of the two files gets its own packlet.
    host.write("agent-1/kept.bin", &content(1)).await;
    host.flush().await.unwrap();
    host.rehydrate().await;
    host.write("agent-1/parked.bin", &content(2)).await;
    host.flush().await.unwrap();
    host.rehydrate().await;
    let host = Arc::new(host);

    // One flush before the n-th request of a collection.
    let line = lab.line();
    for round in 0.. {
        let garbage = park_and_age(&host, round).await;
        let flushing = Arc::clone(&host);
        line.before(usize::try_from(round).unwrap(), move || async move {
            unpark_and_flush(&flushing, round).await;
        });
        lab.gc_over(&line, false).await.unwrap();
        let requests = line.requests().len() as u64;
        if round >= requests {
            // The collection was over before its turn came.
            assert!(requests > 20, "{requests}");
            unpark_and_flush(&host, round).await;
            break;
        }
        let case = format!("flush before request {round} of gc");
        assert_intact(&host, round, &garbage, &case).await;
    }

    // One collection before the n-th request of a flush.
    for round in 0.. {
        let garbage = park_and_age(&host, round).await;
        let collecting = Arc::clone(&lab);
        host.line.before_each(move |request| {
            let lab = Arc::clone(&collecting);
            async move {
                match (request.number as u64).cmp(&round) {
                    std::cmp::Ordering::Less => {}
                    std::cmp::Ordering::Equal => {
                        // What the flush has uploaded is older than the collection.
                        lab.clock.advance(100);
                        lab.gc().await.unwrap();
                    }
                    // Not even for a moment does the lease name something incomplete.
                    std::cmp::Ordering::Greater => {
                        let checked = lab.check_committed().await;
                        assert_eq!(checked, Ok(()), "gc before request {round}: {request:?}");
                    }
                }
                Act::Go
            }
        });
        unpark_and_flush(&host, round).await;
        let requests = host.line.requests().len() as u64;
        host.line.clear();
        if round >= requests {
            assert!(requests > 8, "{requests}");
            break;
        }
        let case = format!("gc before request {round} of a flush");
        assert_intact(&host, round, &garbage, &case).await;
    }
    line.clear();
    Arc::into_inner(host).unwrap().stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unreferenced_objects_are_kept_until_the_retention_age() {
    let lab = Lab::new(0xB2).await;
    let host = lab.host().await;
    host.hold(false).await;
    host.write("agent-1/kept.bin", &content(1)).await;
    host.flush().await.unwrap();
    lab.clock.advance(3 * DAY);
    // The clock of the machine that collects is far ahead of the store's, and does not matter.
    let local = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs();
    assert!(local > lab.clock.now_unix() + DAY);
    for (seed, age, old) in [
        (1, GC_RETENTION_SECONDS - 1, false),
        (2, GC_RETENTION_SECONDS, true),
        (3, GC_RETENTION_SECONDS + 1, true),
    ] {
        let garbage = put_garbage(&lab, seed).await;
        let stored_at = lab.clock.now_unix() - age;
        for key in &garbage {
            lab.disk.set_stored_at(key, stored_at).unwrap();
        }
        // A dry run reports the same objects, and neither deletes nor writes.
        let line = lab.line();
        let found = lab.gc_over(&line, true).await.unwrap();
        let writes = (line.count(Op::Put, ""), line.count(Op::Delete, ""));
        assert_eq!(writes, (0, 0));
        let swept = lab.gc().await.unwrap();
        assert_eq!((found.deleted, swept.deleted), (0, 2 * u64::from(old)));
        assert_eq!(found.retained_recent, swept.retained_recent);
        assert_eq!(
            (&found.snapshots, &found.packlets),
            (&swept.snapshots, &swept.packlets)
        );
        assert_eq!(swept.snapshots.len(), usize::from(old));
        assert_eq!(swept.retained_recent, 2 * u64::from(!old));
        assert_eq!(stored(&lab, &garbage).await, 2 * usize::from(!old));
        for key in &garbage {
            lab.delete(key).await;
        }
        lab.clock.advance(2);
    }
    let expected = files(&[("kept.bin", &content(1))]);
    assert_eq!(lab.committed_files().await, Ok(expected));
    host.stop().await;
}

/// Whatever is committed after the records were read must count as recent, so the age is the one
/// before that.
#[tokio::test]
async fn an_object_that_reaches_the_retention_age_during_a_run_is_kept() {
    let lab = Lab::new(0xBD).await;
    let garbage = put_garbage(&lab, 1).await;
    lab.clock.advance(GC_RETENTION_SECONDS - 1);
    let (line, clock) = (lab.line(), Arc::clone(&lab.clock));
    line.before_each(move |request| {
        if request.op == Op::List {
            clock.advance(1);
        }
        std::future::ready(Act::Go)
    });
    let collected = lab.gc_over(&line, false).await.unwrap();
    assert_eq!((collected.deleted, collected.retained_recent), (0, 2));
    assert_eq!(stored(&lab, &garbage).await, 2);
}

/// Number of `keys` that are stored.
async fn stored(lab: &Lab, keys: &[String]) -> usize {
    let mut count = 0;
    for key in keys {
        count += usize::from(lab.disk.get(key).await.unwrap().is_some());
    }
    count
}

/// Both forms of `gc` must stop, name `key`, and delete nothing.
async fn assert_stops(lab: &Lab, key: &str, case: &str) {
    for dry_run in [true, false] {
        let line = lab.line();
        let err = lab.gc_over(&line, dry_run).await.unwrap_err();
        assert!(
            matches!(err, SpaceError::GcStopped { deleted: 0, .. }),
            "{case}: {err}"
        );
        assert!(err.to_string().contains(key), "{case}: {err}");
        assert!(err.to_string().contains(RECOVER_HINT), "{case}: {err}");
        assert_eq!(line.count(Op::Delete, ""), 0, "{case}");
        // Let the lock that the run has just released expire.
        lab.clock.advance(2);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gc_stops_before_deleting() {
    let lab = Lab::new(0xB3).await;
    let host = lab.host().await;
    host.hold(false).await;
    // A workspace that was never flushed names the empty workspace, and there are no Git refs.
    lab.gc().await.unwrap();
    host.write("agent-1/kept.bin", &content(1)).await;
    let snapshot = host.flush().await.unwrap();
    let garbage = put_garbage(&lab, 3).await;
    let old_packlet = lab.packlet_with(&content(1)).await;
    lab.clock.advance(3 * DAY);

    let any = PutCondition::Unconditional;
    let garbled = || b"not what it should be, by some way".to_vec();
    let snapshot_key = s3_keys::snapshot(&snapshot);
    for key in [&snapshot_key, &old_packlet, &lab.lease_key(&lab.ws)] {
        let object = lab.disk.get(key).await.unwrap().unwrap().bytes;
        let stored_at = lab.disk.list(key).await.unwrap()[0].stored_at_unix;
        lab.disk.put(key, garbled(), any.clone()).await.unwrap();
        lab.disk.set_stored_at(key, stored_at).unwrap();
        assert_stops(&lab, key, "garbled").await;
        if *key == snapshot_key {
            lab.delete(key).await;
            assert_stops(&lab, key, "missing").await;
        }
        lab.disk.put(key, object, any.clone()).await.unwrap();
        lab.disk.set_stored_at(key, stored_at).unwrap();
    }
    for key in ["roots/coord.sealed", "quarantine/unknown.sealed"] {
        lab.disk.put(key, garbled(), any.clone()).await.unwrap();
        assert_stops(&lab, key, "garbled record").await;
        lab.delete(key).await;
    }

    // A slice root that verifies, but whose snapshot is not there.
    let gone = Blake3Digest::hash(b"gone");
    let (root, id) = (&lab.auth.root, lab.auth.config.space_id);
    let (now, member) = (lab.clock.now_unix(), IrohEndpointId::from_bytes([1; 32]));
    let slice = sign_slice_root(root, id, SliceKind::Coord, 1, gone, now, member, None).unwrap();
    let (disk, keys, key) = (lab.disk.as_ref(), &lab.auth.keys, "roots/coord.sealed");
    put_sealed(disk, keys, key, SLICE_ROOT_AAD, &slice, any)
        .await
        .unwrap();
    assert_stops(&lab, &s3_keys::snapshot(&gone), "missing root").await;
    lab.delete(key).await;

    // Whichever request fails, nothing is deleted before the scan is complete.
    let line = lab.line();
    lab.gc_over(&line, true).await.unwrap();
    lab.delete(s3_keys::git_lock()).await;
    for number in 0..line.requests().len() {
        line.before_each(move |request| async move {
            if request.number == number {
                Act::Fail
            } else {
                Act::Go
            }
        });
        let err = lab.gc_over(&line, false).await.unwrap_err();
        let code = error_code(&err);
        assert_eq!(code, SpaceIpcErrorCode::Io, "request {number}: {err}");
        assert!(!err.to_string().contains(RECOVER_HINT), "{err}");
        assert_eq!(line.count(Op::Delete, ""), 0, "request {number}: {err}");
        lab.delete(s3_keys::git_lock()).await;
    }
    assert_eq!(lab.gc().await.unwrap().deleted, 2);
    assert_eq!(stored(&lab, &garbage).await, 0);
    host.stop().await;
}

/// Snapshot named by the only quarantine record.
async fn quarantined(lab: &Lab) -> Blake3Digest {
    let keys = lab.keys("quarantine/").await;
    assert_eq!(keys.len(), 1);
    let sealed = lab.disk.get(&keys[0]).await.unwrap().unwrap().bytes;
    let record: QuarantineRecord =
        open_record(&lab.auth.keys, &keys[0], QUARANTINE_AAD, &sealed).unwrap();
    record.orphaned_snapshot
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gc_keeps_recently_replaced_snapshot() {
    // Age of the replacement when the fenced host learns of it, and whether files that it had
    // not modified are sure to be there.
    for (seed, age, all_kept) in [(0xB4, 16 * HOUR, true), (0xB5, 2 * DAY, false)] {
        let lab = Lab::new(seed).await;
        let (mut a, b) = (lab.host().await, lab.host().await);
        a.hold(false).await;
        a.write("agent-1/dropped.bin", &content(1)).await;
        a.flush().await.unwrap();
        a.rehydrate().await;
        lab.clock.advance(2 * DAY);

        // The other host takes over and drops a file that the first has not modified.
        b.hold(true).await;
        b.remove("agent-1/dropped.bin").await;
        b.flush().await.unwrap();
        lab.clock.advance(age);
        lab.gc().await.unwrap();

        a.write("agent-1/edited.bin", &content(2)).await;
        let err = a.flush().await.unwrap_err();
        assert!(matches!(err, SpaceError::LeaseFenced { .. }), "{err}");
        let (dropped, edited) = (content(1), content(2));
        for collect in [false, true] {
            if collect {
                lab.clock.advance(2 * DAY);
                lab.gc().await.unwrap();
            }
            let read = lab.files_of(&quarantined(&lab).await).await;
            if all_kept {
                let all = [("dropped.bin", &*dropped), ("edited.bin", &*edited)];
                assert_eq!(read, Ok(files(&all)));
            } else {
                assert_eq!(read, Err("a chunk of dropped.bin is gone".into()));
            }
            let digest = Blake3Digest::hash(&edited);
            assert!(lab.chunks().await.contains_key(&digest));
        }
        a.stop().await;
        b.stop().await;
    }
}

#[tokio::test(start_paused = true)]
async fn gc_renews_its_lock_in_time() {
    let lab = Lab::new(0xB6).await;
    // Time that passes during a request, and whether the lock is then renewed.
    for (seconds, renewed) in [
        (GIT_LOCK_RENEW_SECONDS - 1, false),
        (GIT_LOCK_RENEW_SECONDS, true),
        (GIT_LOCK_RENEW_SECONDS + 1, true),
    ] {
        put_garbage(&lab, 10 + seconds).await;
        lab.clock.advance(DAY);
        let (line, clock) = (lab.line(), Arc::clone(&lab.clock));
        line.before_each(move |request| {
            let clock = Arc::clone(&clock);
            async move {
                if request.is(Op::Get, s3_keys::git_refs_snap()) {
                    clock.advance(seconds);
                    tokio::time::advance(Duration::from_secs(seconds)).await;
                }
                Act::Go
            }
        });
        assert_eq!(lab.gc_over(&line, false).await.unwrap().deleted, 2);
        // Afterwards it is written once more, to release it.
        let requests = line.requests();
        let mut later = requests.iter();
        later.find(|request| request.is(Op::Get, s3_keys::git_refs_snap()));
        let puts = later.filter(|request| request.is(Op::Put, s3_keys::git_lock()));
        assert_eq!(puts.count(), 1 + usize::from(renewed), "{seconds} s");
    }
}

#[tokio::test(start_paused = true)]
async fn gc_ends_with_its_grant() {
    for (age, finishes) in [
        (GC_GRANT_TTL_SECONDS - 1, true),
        (GC_GRANT_TTL_SECONDS, false),
        (GC_GRANT_TTL_SECONDS + 1, false),
    ] {
        let lab = Lab::new(0xB7).await;
        put_garbage(&lab, 1).await;
        lab.clock.advance(2 * DAY);
        let started = lab.clock.now_unix();
        let (line, clock) = (lab.line(), Arc::clone(&lab.clock));
        line.before_each(move |request| {
            let clock = Arc::clone(&clock);
            async move {
                // The lock is due for renewal before anything is deleted.
                if request.is(Op::Get, s3_keys::git_refs_snap()) {
                    clock.set(started + age);
                    tokio::time::advance(Duration::from_secs(GIT_LOCK_RENEW_SECONDS)).await;
                }
                Act::Go
            }
        });
        let result = lab.gc_over(&line, false).await;
        if finishes {
            assert_eq!(result.unwrap().deleted, 2);
            continue;
        }
        let err = result.unwrap_err();
        assert!(
            matches!(err, SpaceError::GcStopped { deleted: 0, .. }),
            "{err}"
        );
        assert_eq!(line.count(Op::Delete, ""), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn a_lock_taken_over_during_deletion_stops_gc_and_stays() {
    let lab = Lab::new(0xB8).await;
    put_garbage(&lab, 1).await;
    lab.clock.advance(2 * DAY);
    let (line, disk) = (lab.line(), Arc::clone(&lab.disk));
    line.before_each(move |request| {
        let disk = Arc::clone(&disk);
        async move {
            if request.is(Op::Delete, "") {
                let any = PutCondition::Unconditional;
                let successor = b"lock of a successor".to_vec();
                disk.put(s3_keys::git_lock(), successor, any).await.unwrap();
                tokio::time::advance(Duration::from_secs(GIT_LOCK_RENEW_SECONDS)).await;
            }
            Act::Go
        }
    });
    let err = lab.gc_over(&line, false).await.unwrap_err();
    assert!(
        matches!(err, SpaceError::GcStopped { deleted: 1, .. }),
        "{err}"
    );
    assert!(err.to_string().contains("after deleting 1 object"), "{err}");
    assert_eq!(line.count(Op::Delete, ""), 1);
    let lock = lab.disk.get(s3_keys::git_lock()).await.unwrap().unwrap();
    assert_eq!(lock.bytes, b"lock of a successor");
}

#[tokio::test(start_paused = true)]
async fn the_lock_is_kept_during_a_request_that_outlasts_it() {
    for (op, prefix, seed) in [
        (Op::List, "packlets/", 0xB9),
        (Op::Range, "packlets/", 0xBA),
        (Op::Delete, "snapshots/", 0xBB),
    ] {
        let lab = Lab::new(seed).await;
        put_garbage(&lab, 1).await;
        lab.clock.advance(2 * DAY);
        let (line, clock) = (lab.line(), Arc::clone(&lab.clock));
        let slow = Mutex::new(true);
        line.before_each(move |request| {
            let clock = Arc::clone(&clock);
            let slow = request.is(op, prefix) && std::mem::take(&mut *slow.lock().unwrap());
            async move {
                for _ in 0..if slow { 60 } else { 0 } {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    clock.advance(1);
                }
                Act::Go
            }
        });
        let (rival_line, rival_lab) = (lab.line(), Arc::clone(&lab));
        let rival = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(40)).await;
            rival_lab.gc_over(&rival_line, false).await
        });
        let collected = lab.gc_over(&line, false).await;
        assert_eq!(collected.unwrap().deleted, 2, "{op:?}");
        let refused = rival.await.unwrap().unwrap_err();
        assert!(matches!(refused, SpaceError::Conflict { .. }), "{refused}");
        assert!(line.count(Op::Put, s3_keys::git_lock()) >= 10, "{op:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn old_packlet_headers_are_read_side_by_side() {
    const PACKLETS: u64 = 3 * RECOVER_READS_MAX as u64;
    let lab = Lab::new(0xBC).await;
    let mut garbage = Vec::new();
    for seed in 0..PACKLETS {
        garbage.extend(put_garbage(&lab, seed).await);
    }
    lab.clock.advance(2 * DAY);
    let line = lab.line();
    let reading = Arc::new(Mutex::new((0_usize, 0_usize)));
    let seen = Arc::clone(&reading);
    line.before_each(move |request| {
        let reading = Arc::clone(&reading);
        async move {
            if request.is(Op::Range, "packlets/") {
                {
                    let mut reading = reading.lock().unwrap();
                    reading.0 += 1;
                    reading.1 = reading.1.max(reading.0);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
                reading.lock().unwrap().0 -= 1;
            }
            Act::Go
        }
    });
    let started = tokio::time::Instant::now();
    let collected = lab.gc_over(&line, false).await.unwrap();
    // Two requests for each header.
    assert_eq!(started.elapsed(), Duration::from_millis(3 * 2 * 50));
    assert_eq!(seen.lock().unwrap().1, RECOVER_READS_MAX);
    // The report is in order, whichever header was read first.
    assert!(collected.packlets.is_sorted());
    assert_eq!(collected.packlets.len() as u64, PACKLETS);
    assert_eq!(stored(&lab, &garbage).await, 0);
}
