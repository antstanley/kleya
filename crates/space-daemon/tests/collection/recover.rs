//! `kleya space recover --ws` for workspaces whose stored snapshots have lost objects.

use super::*;
use space_core::{
    limits::{FLUSH_COMMIT_SECONDS_MAX, RECOVER_LOST_FILES_MAX},
    model::worker::{LeaseFailureReason, PlanSource},
};
use space_daemon::service::error_code;
use std::sync::atomic::{AtomicBool, Ordering};

/// A workspace whose lease names its second snapshot. Each file has its own packlet.
struct Damaged {
    lab: Arc<Lab>,
    host: Host,
    first: Blake3Digest,
    second: Blake3Digest,
    /// Mark of the lease that names `second`.
    mark: LeaseMark,
}

impl Damaged {
    /// `first` holds `a.bin`, and `second` holds `a.bin` and `b.bin`.
    async fn new(seed: u8) -> Self {
        let lab = Lab::new(seed).await;
        let mut host = lab.host().await;
        host.hold(false).await;
        host.write("agent-1/a.bin", &content(1)).await;
        let first = host.flush().await.unwrap();
        host.rehydrate().await;
        lab.clock.advance(10);
        host.write("agent-1/b.bin", &content(2)).await;
        let second = host.flush().await.unwrap();
        lab.clock.advance(10);
        let mark = LeaseMark::of(&lab.stored_lease().await.unwrap());
        Self {
            lab,
            host,
            first,
            second,
            mark,
        }
    }

    fn first_files() -> Files {
        files(&[("a.bin", &content(1))])
    }

    fn all_files() -> Files {
        files(&[("a.bin", &content(1)), ("b.bin", &content(2))])
    }
}

fn marked(mark: LeaseMark) -> Options {
    Options {
        mark: Some(mark),
        accept_loss: false,
    }
}

const ACCEPT_LOSS: Options = Options {
    mark: None,
    accept_loss: true,
};

/// Assert that the worker would report `err` with code `io`, and return its message.
fn worker_io(err: &SpaceError) -> String {
    assert_eq!(error_code(err), SpaceIpcErrorCode::Io, "{err}");
    err.to_string()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_check_lists_leases_whose_snapshot_is_not_complete() {
    let d = Damaged::new(0xD1).await;
    let lab = &d.lab;
    // A workspace that was attached and never flushed is complete.
    let fresh = WorkspaceName::new("fresh").unwrap();
    assert_eq!(d.host.attach(&fresh, false).await, SpaceIpcResponse::Ok);
    lab.put_snapshot(&lab.draft(1, &[("x.bin", &content(9))]))
        .await;
    assert_eq!(lab.recover_check().await, []);

    let backup = lab.backup().await;
    let incomplete = vec![(lab.lease_key(&lab.ws), RecordFailureReason::Incomplete)];
    for (key, expected) in [
        (s3_keys::snapshot(&d.second), &incomplete),
        (lab.packlet_with(&content(1)).await, &incomplete),
        (lab.packlet_with(&content(2)).await, &incomplete),
        (lab.packlet_with(&content(9)).await, &Vec::new()),
    ] {
        lab.delete(&key).await;
        assert_eq!(&lab.recover_check().await, expected, "{key}");
        // A cut-off or garbled object is no better than a missing one.
        let (_, bytes) = backup.iter().find(|(meta, _)| meta.key == key).unwrap();
        for damaged in [bytes[..bytes.len() - 1].to_vec(), vec![0; bytes.len()]] {
            let any = PutCondition::Unconditional;
            lab.disk.put(&key, damaged, any).await.unwrap();
            assert_eq!(&lab.recover_check().await, expected, "{key}");
        }
        lab.restore(&backup).await;
    }
    assert_eq!(lab.recover_check().await, []);
    let untouched = lab.ask(Options::default(), None).await.unwrap();
    assert_eq!(untouched, WorkerResponse::Ok);
    d.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recover_restores_a_complete_snapshot() {
    let d = Damaged::new(0xD2).await;
    let lab = &d.lab;
    let backup = lab.backup().await;
    let key = lab.lease_key(&lab.ws);
    let any = PutCondition::Unconditional;

    // The marked snapshot, if the lease is missing or cannot be verified.
    for garbled in [false, true] {
        lab.delete(&key).await;
        if garbled {
            let bytes = b"no lease".to_vec();
            lab.disk.put(&key, bytes, any.clone()).await.unwrap();
        }
        let done = lab.repair(marked(d.mark)).await.unwrap();
        let expected = (d.mark.epoch + 1, d.second, RecoveredSource::Mark, 0);
        assert_eq!(into_recovered(done), expected);
        assert_eq!(lab.committed_files().await, Ok(Damaged::all_files()));
        lab.restore(&backup).await;
    }

    // The snapshot of the stored lease, if the marked one is gone.
    let gone = LeaseMark {
        epoch: d.mark.epoch + 3,
        updated_at: d.mark.updated_at,
        root_snapshot: Blake3Digest::hash(b"gone"),
    };
    let done = lab.repair(marked(gone)).await.unwrap();
    let expected = (gone.epoch + 1, d.second, RecoveredSource::Store, 0);
    assert_eq!(into_recovered(done), expected);
    d.host.stop().await;
}

/// Without the marked and the leased snapshot, another one is used, but none that breaks a rule.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recover_skips_snapshots_that_no_flush_can_have_committed() {
    let d = Damaged::new(0xDA).await;
    let lab = &d.lab;
    lab.delete(&s3_keys::snapshot(&d.second)).await;
    let files = [("wrong.bin", &*content(8))];
    let elsewhere = WorkspaceName::new("agent-2").unwrap();
    let valid = lab.draft(9, &files);
    let mut foreign = valid.clone();
    foreign.ws = &elsewhere;
    let mut expired = valid.clone();
    expired.grant_until = expired.created_at;
    lab.put_snapshot(&foreign).await;
    lab.put_snapshot(&expired).await;
    let late = lab.put_snapshot(&valid).await;
    let longest = FLUSH_COMMIT_SECONDS_MAX + RECORD_TIME_SKEW_SECONDS;
    let stored_after = |seconds: u64| {
        let stored_at = valid.created_at + seconds;
        lab.disk
            .set_stored_at(&s3_keys::snapshot(&late), stored_at)
            .unwrap();
    };
    stored_after(longest);
    assert_eq!(lab.plan(Options::default()).await.base_snapshot, Some(late));
    stored_after(longest + 1);
    let plan = lab.plan(Options::default()).await;
    assert_eq!(plan.reason, LeaseFailureReason::Incomplete);
    assert_eq!(plan.source, PlanSource::Other);
    assert_eq!((plan.base_snapshot, plan.newer), (Some(d.first), None));

    let done = lab.repair(Options::default()).await.unwrap();
    let expected = (d.mark.epoch + 1, d.first, RecoveredSource::Other, 0);
    assert_eq!(into_recovered(done), expected);
    assert_eq!(
        lab.ask(Options::default(), None).await.unwrap(),
        WorkerResponse::Ok
    );
    d.host.hold(true).await;
    assert_eq!(d.host.read("agent-1/a.bin").await, Some(content(1)));
    lab.delete(&s3_keys::snapshot(&late)).await;
    lab.clock.advance(2 * DAY);
    lab.gc().await.unwrap();
    assert_eq!(lab.committed_files().await, Ok(Damaged::first_files()));
    d.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recover_names_a_newer_complete_snapshot() {
    let d = Damaged::new(0xD3).await;
    let lab = &d.lab;
    let epoch = d.mark.epoch;
    let old_mark = LeaseMark {
        epoch: epoch - 1,
        updated_at: d.mark.updated_at - 1,
        root_snapshot: d.first,
    };
    // The lease passes an old mark, so that mark does not lead back past newer work.
    let newest_files = [("new.bin", &*content(3))];
    let newest = lab.put_snapshot(&lab.draft(epoch, &newest_files)).await;
    lab.delete(&s3_keys::snapshot(&d.second)).await;
    let plan = lab.plan(marked(old_mark)).await;
    assert_eq!((plan.base_snapshot, plan.newer), (Some(newest), None));

    // Without a lease the mark is the only thing that is vouched for, so it comes first.
    lab.delete(&lab.lease_key(&lab.ws)).await;
    let plan = lab.plan(marked(old_mark)).await;
    assert_eq!(plan.source, PlanSource::Mark);
    assert_eq!(plan.base_snapshot, Some(d.first));
    let newer = plan.newer.unwrap();
    assert_eq!((newer.snapshot, newer.epoch), (newest, epoch));
    // The printed mark selects it, also on a machine with a newer mark of its own.
    let state = d.host.node.state_dir();
    let (line, options) = (lab.line(), marked(newer.mark));
    let chosen = lab.ask_over(&line, &state, options, None).await.unwrap();
    assert_eq!(into_plan(chosen).base_snapshot, Some(newest));
    let done = lab.repair(options).await.unwrap();
    let expected = (newer.mark.epoch + 1, newest, RecoveredSource::Mark, 0);
    assert_eq!(into_recovered(done), expected);
    d.host.hold(true).await;
    assert_eq!(d.host.read("agent-1/new.bin").await, Some(content(3)));
    d.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_workspace_is_restored_as_empty_from_its_mark() {
    let lab = Lab::new(0xD4).await;
    let host = lab.host().await;
    host.hold(false).await;
    let mark = LeaseMark::of(&lab.stored_lease().await.unwrap());
    let stopped_files = [("a.bin", &*content(1))];
    let stopped = lab.put_snapshot(&lab.draft(1, &stopped_files)).await;
    lab.delete(&lab.lease_key(&lab.ws)).await;
    let plan = lab.plan(marked(mark)).await;
    assert_eq!(plan.source, PlanSource::Mark);
    assert_eq!(plan.base_snapshot, Some(empty_workspace_digest()));
    assert_eq!((plan.base_epoch, plan.base_created_at), (None, None));
    assert_eq!(plan.base_author, None);
    assert_eq!(plan.newer.unwrap().snapshot, stopped);
    let done = lab.repair(marked(mark)).await.unwrap();
    assert_eq!(into_recovered(done).1, empty_workspace_digest());
    host.hold(true).await;
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recover_reports_lost_files() {
    let d = Damaged::new(0xD5).await;
    let lab = &d.lab;
    // Both snapshots need `a.bin`, so none is complete.
    lab.delete(&lab.packlet_with(&content(1)).await).await;
    let line = lab.line();
    let state = lab.operator.path();
    let options = Options::default();
    let plan = into_plan(lab.ask_over(&line, state, options, None).await.unwrap());
    assert_eq!((plan.source, plan.base_snapshot), (PlanSource::None, None));
    assert_eq!(plan.lost_from, Some(d.second));
    assert_eq!(
        (plan.lost_files_total, plan.lost_epoch),
        (1, Some(d.mark.epoch))
    );
    assert_eq!(plan.lost_files, ["a.bin"]);
    assert_eq!(line.count(Op::Put, ""), 0);
    // Applying such a plan changes nothing either.
    let err = lab.ask(options, Some(plan.confirmed())).await.unwrap_err();
    worker_io(&err);
    assert_eq!(lab.stored_lease().await.unwrap().root_snapshot, d.second);
    lab.clock.advance(1);

    let plan = lab.plan(ACCEPT_LOSS).await;
    assert_eq!(plan.source, PlanSource::Store);
    assert_eq!((plan.base_snapshot, plan.newer), (Some(d.second), None));
    let done = into_recovered(lab.repair(ACCEPT_LOSS).await.unwrap());
    assert_eq!((done.0, done.3), (d.mark.epoch + 1, 1));
    let rest = files(&[("b.bin", &content(2))]);
    assert_eq!(lab.committed_files().await, Ok(rest));
    d.host.hold(true).await;
    assert_eq!(d.host.read("agent-1/b.bin").await, Some(content(2)));
    assert_eq!(d.host.find("agent-1/a.bin").await, None);

    // Nothing can be read any more.
    for key in lab.keys("snapshots/").await {
        lab.delete(&key).await;
    }
    let plan = lab.plan(options).await;
    assert_eq!((plan.source, plan.lost_from), (PlanSource::None, None));
    let plan = lab.plan(ACCEPT_LOSS).await;
    assert_eq!((plan.source, plan.base_snapshot), (PlanSource::Empty, None));
    let done = into_recovered(lab.repair(ACCEPT_LOSS).await.unwrap());
    let expected = (empty_workspace_digest(), RecoveredSource::Empty, 0);
    assert_eq!((done.1, done.2, done.3), expected);
    d.host.stop().await;
}

/// More files than one plan lists, all with the same lost chunk, and one with another.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_list_of_lost_files_is_limited_and_its_digest_is_not() {
    let d = Damaged::new(0xD6).await;
    let lab = &d.lab;
    let names: Vec<String> = (0..RECOVER_LOST_FILES_MAX)
        .map(|n| format!("f{n:05}"))
        .collect();
    let (shared, last) = (content(4), content(5));
    let mut many: Vec<(&str, &[u8])> = names.iter().map(|name| (&**name, &*shared)).collect();
    many.push(("last", &last));
    let big = lab.put_snapshot(&lab.draft(d.mark.epoch, &many)).await;
    let last_packlet = lab.packlet_with(&last).await;
    let backup = lab.backup().await;
    for key in [
        s3_keys::snapshot(&d.first),
        s3_keys::snapshot(&d.second),
        lab.packlet_with(&shared).await,
        last_packlet.clone(),
    ] {
        lab.delete(&key).await;
    }
    let plan = lab.plan(ACCEPT_LOSS).await;
    assert_eq!((plan.base_snapshot, plan.lost_from), (Some(big), Some(big)));
    assert_eq!(plan.lost_files.len(), RECOVER_LOST_FILES_MAX);
    assert_eq!(plan.lost_files_total, RECOVER_LOST_FILES_MAX as u64 + 1);
    assert_eq!(plan.lost_files.last(), names.last());

    // Only a file that was not listed comes back before the repair.
    let (meta, bytes) = backup.iter().find(|(m, _)| m.key == last_packlet).unwrap();
    lab.put_back(meta, bytes).await;
    let err = lab.ask(ACCEPT_LOSS, Some(plan.confirmed())).await;
    let reason = worker_io(&err.unwrap_err());
    assert!(reason.contains("the list of lost files"), "{reason}");
    lab.clock.advance(1);
    lab.repair(ACCEPT_LOSS).await.unwrap();
    let expected = files(&[("last", &last)]);
    assert_eq!(lab.committed_files().await, Ok(expected));
    d.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recover_makes_the_plan_again() {
    let d = Damaged::new(0xD7).await;
    let lab = &d.lab;
    // A third snapshot that nothing names, older than the retention age like everything else.
    let third_files = [("c.bin", &*content(3))];
    let mut third = lab.draft(1, &third_files);
    third.created_at = T0 - 5;
    let third = lab.put_snapshot(&third).await;
    lab.clock.advance(2 * DAY);
    lab.delete(&s3_keys::snapshot(&d.second)).await;
    let backup = lab.backup().await;
    let options = Options::default();
    let plan = lab.plan(options).await;
    assert_eq!(plan.base_snapshot, Some(d.first));
    let confirmed = Some(plan.confirmed());

    for key in [
        s3_keys::snapshot(&d.first),
        lab.packlet_with(&content(1)).await,
    ] {
        lab.delete(&key).await;
        let line = lab.line();
        let state = lab.operator.path();
        let applied = lab.ask_over(&line, state, options, confirmed.clone());
        let reason = worker_io(&applied.await.unwrap_err());
        assert!(reason.contains("nothing was changed"), "{reason}");
        assert_eq!(line.count(Op::Put, "leases/"), 0);
        assert_eq!(line.count(Op::Put, "snapshots/"), 0);
        lab.clock.advance(1);
        // A new plan takes what is left.
        assert_eq!(lab.plan(options).await.base_snapshot, Some(third));
        lab.restore(&backup).await;
    }

    d.host.stop().await;
}

/// With files left out, one more is lost, or a lost one is back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recover_compares_the_list_of_lost_files() {
    let d = Damaged::new(0xDB).await;
    let lab = &d.lab;
    lab.delete(&s3_keys::snapshot(&d.second)).await;
    let options = Options {
        mark: Some(d.mark),
        accept_loss: true,
    };
    let both = [("a.bin", &*content(1)), ("b.bin", &*content(2))];
    let damaged = lab.put_snapshot(&lab.draft(d.mark.epoch, &both)).await;
    let all = lab.backup().await;
    let holds = |wanted: &'static str| {
        let digest = Blake3Digest::hash(&content(if wanted == "a" { 1 } else { 2 }));
        let packlets = all.iter().filter(|(m, _)| m.key.starts_with("packlets/"));
        let keys = packlets.filter(move |(_, bytes)| {
            let packlet = decode_full_packlet(&lab.auth.keys, bytes).unwrap();
            packlet.chunks.iter().any(|(chunk, _)| *chunk == digest)
        });
        keys.collect::<Vec<_>>()
    };
    for (lost_first, change_is_loss) in [("a", true), ("a", false)] {
        lab.restore(&all).await;
        for (meta, _) in holds(lost_first) {
            lab.delete(&meta.key).await;
        }
        let plan = lab.plan(options).await;
        assert_eq!(plan.base_snapshot, Some(damaged));
        assert_eq!(plan.lost_files, ["a.bin"]);
        if change_is_loss {
            for (meta, _) in holds("b") {
                lab.delete(&meta.key).await;
            }
        } else {
            for (meta, bytes) in holds("a") {
                lab.put_back(meta, bytes).await;
            }
        }
        let applied = lab.ask(options, Some(plan.confirmed())).await;
        let reason = worker_io(&applied.unwrap_err());
        assert!(reason.contains("the list of lost files"), "{reason}");
        lab.clock.advance(1);
    }
    d.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_collection_beside_a_repair_never_leaves_a_lease_reported_and_broken() {
    let d = Damaged::new(0xD8).await;
    let lab = &d.lab;
    lab.delete(&s3_keys::snapshot(&d.second)).await;
    lab.clock.advance(2 * DAY);
    let backup = lab.backup().await;
    let (state, options) = (lab.operator.path(), Options::default());
    let plan = lab.plan(options).await;
    let line = lab.line();
    let confirmed = Some(plan.confirmed());
    lab.ask_over(&line, state, options, confirmed.clone())
        .await
        .unwrap();
    let requests = line.requests();
    let written = requests.iter().position(|r| r.is(Op::Put, "leases/"));
    let written = written.unwrap();

    // Delete requests of a suspended collection arrive before any request of the repair.
    let victims = [
        s3_keys::snapshot(&d.first),
        lab.packlet_with(&content(1)).await,
    ];
    for victim in &victims {
        for number in 0..requests.len() {
            lab.clock.advance(1);
            lab.restore(&backup).await;
            lab.delete(s3_keys::git_lock()).await;
            let confirmed = Some(lab.plan(options).await.confirmed());
            let (disk, key) = (Arc::clone(&lab.disk), victim.clone());
            line.before(number, move || async move {
                disk.delete(&key).await.unwrap();
            });
            let result = lab.ask_over(&line, state, options, confirmed).await;
            let intact = lab.committed_files().await;
            match result {
                // It came after the last check, which only a lock that was lost allows.
                Ok(_) => assert!(number > written + 2, "{number} of {requests:?}"),
                Err(err) => {
                    let reason = worker_io(&err);
                    if intact.is_err() && line.count(Op::Put, "leases/") > 0 {
                        assert!(reason.contains("Repeat the repair"), "{reason}");
                    }
                }
            }
        }
        // The repair can be repeated for as long as something is left.
        lab.clock.advance(1);
        let left = lab.repair(ACCEPT_LOSS).await.unwrap();
        assert!(matches!(left, WorkerResponse::LeaseRecovered { .. }));
        lab.committed_files().await.unwrap();
    }
    d.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recover_changes_nothing_on_store_errors() {
    let d = Damaged::new(0xD9).await;
    let lab = &d.lab;
    let damage = s3_keys::snapshot(&d.second);
    lab.delete(&damage).await;
    let backup = lab.backup().await;
    let (state, options) = (lab.operator.path(), Options::default());
    let line = lab.line();
    let plan = into_plan(lab.ask_over(&line, state, options, None).await.unwrap());
    let planning = line.requests().len();
    let fail_at = |number: usize| {
        line.before_each(move |request| async move {
            if request.number == number {
                Act::Fail
            } else {
                Act::Go
            }
        });
    };
    let lease = lab.stored_lease().await;
    for number in 0..planning {
        fail_at(number);
        let answer = lab.ask_over(&line, state, options, None).await;
        if number + 1 == planning {
            // The last look for a newer access record. The plan stands without it.
            assert!(line.requests()[number].is(Op::Access, s3_keys::access()));
            into_plan(answer.unwrap());
        } else {
            worker_io(&answer.unwrap_err());
        }
        assert_eq!(line.count(Op::Put, ""), 0);
    }

    line.clear();
    let confirmed = Some(plan.confirmed());
    let applied = lab.ask_over(&line, state, options, confirmed);
    applied.await.unwrap();
    let requests = line.requests();
    let written = requests.iter().position(|r| r.is(Op::Put, "leases/"));
    for number in 0..requests.len() {
        lab.restore(&backup).await;
        lab.delete(s3_keys::git_lock()).await;
        let confirmed = Some(lab.plan(options).await.confirmed());
        fail_at(number);
        let result = lab.ask_over(&line, state, options, confirmed).await;
        if number + 1 == requests.len() || number + 2 == requests.len() {
            // Only the release of the lock may fail without consequence.
            result.unwrap();
            continue;
        }
        let reason = worker_io(&result.unwrap_err());
        if number <= written.unwrap() {
            assert_eq!(lab.stored_lease().await, lease, "{number}: {reason}");
        } else {
            assert!(reason.contains("Repeat the repair"), "{reason}");
            assert_eq!(lab.committed_files().await, Ok(Damaged::first_files()));
        }
    }

    d.host.stop().await;
}

/// The store took the lease of the repair, another host replaced it at once, and then the store
/// refused the repetition of the request. The repair must not say that it changed nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repair_whose_lease_was_replaced_at_once_does_not_deny_the_change() {
    let d = Damaged::new(0xDE).await;
    let lab = &d.lab;
    lab.delete(&s3_keys::snapshot(&d.second)).await;
    let options = Options::default();
    let confirmed = Some(lab.plan(options).await.confirmed());
    let line = lab.line();
    let (disk, stored) = (Arc::clone(&lab.disk), Arc::new(AtomicBool::new(false)));
    line.before_each(move |request| {
        let is_lease = request.is(Op::Put, "leases/");
        let is_next = stored.swap(is_lease, Ordering::SeqCst);
        let disk = Arc::clone(&disk);
        async move {
            if is_lease {
                return Act::RefuseRepetition;
            }
            if is_next {
                let key = disk.list("leases/").await.unwrap()[0].key.clone();
                let any = PutCondition::Unconditional;
                disk.put(&key, b"another".to_vec(), any).await.unwrap();
            }
            Act::Go
        }
    });
    let applied = lab.ask_over(&line, lab.operator.path(), options, confirmed);
    let reason = worker_io(&applied.await.unwrap_err());
    assert!(reason.contains("the stored lease has changed"), "{reason}");
    assert!(!reason.contains("nothing was changed"), "{reason}");
    assert_eq!(line.count(Op::Put, "leases/"), 1);
    d.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recover_leaves_a_lease_alone_that_passes_after_all() {
    let d = Damaged::new(0xDC).await;
    let lab = &d.lab;
    let whole = lab.backup().await;
    lab.delete(&s3_keys::snapshot(&d.second)).await;
    let backup = lab.backup().await;
    let (state, options) = (lab.operator.path(), Options::default());
    let line = lab.line();
    let lease = lab.stored_lease().await;

    // What was missing in the plan is there again.
    let confirmed = lab.plan(options).await.confirmed();
    lab.restore(&whole).await;
    let repaired = lab.ask(options, Some(confirmed)).await.unwrap();
    assert_eq!(repaired, WorkerResponse::Ok);
    assert_eq!(lab.stored_lease().await, lease);

    // A host takes the workspace over between the plan and the repair.
    lab.restore(&backup).await;
    lab.delete(s3_keys::git_lock()).await;
    let confirmed = lab.plan(options).await.confirmed();
    let (meta, bytes) = backup
        .iter()
        .find(|(meta, _)| meta.key.starts_with("leases/"))
        .unwrap();
    lab.put_back(meta, bytes).await;
    let err = lab.ask(options, Some(confirmed)).await.unwrap_err();
    assert!(worker_io(&err).contains("the stored lease"), "{err}");
    assert_eq!(lab.stored_lease().await, lease);

    // A second run after a repair writes nothing.
    lab.clock.advance(1);
    lab.repair(options).await.unwrap();
    let again = lab.ask_over(&line, state, options, None).await.unwrap();
    assert_eq!((again, line.count(Op::Put, "")), (WorkerResponse::Ok, 0));
    d.host.stop().await;
}

/// Files in `artifacts/` are in the linked tree of the snapshot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repair_keeps_contributions_and_lists_their_lost_files() {
    let lab = Lab::new(0xDF).await;
    let mut host = lab.idle_host().await;
    host.limited_to = vec![lab.ws.clone()];
    host.start().await;
    host.hold(false).await;
    // Each file has its own packlet.
    for (n, name) in [(1, "lost.bin"), (2, "kept.bin")] {
        host.write(&format!("agent-1/{name}"), &content(n)).await;
        let (from, to) = (format!("ws/agent-1/{name}"), format!("artifacts/{name}"));
        host.move_out(&from, &to).await;
        host.flush().await.unwrap();
    }
    host.crash_and_lose_the_store().await;
    lab.delete(&lab.packlet_with(&content(1)).await).await;
    lab.clock.advance(1);
    let plan = lab.plan(Options::default()).await;
    assert_eq!(plan.source, PlanSource::None);
    assert_eq!(plan.lost_files, ["artifacts/lost.bin"]);

    let done = into_recovered(lab.repair(ACCEPT_LOSS).await.unwrap());
    let key = s3_keys::snapshot(&done.1);
    let stored = lab.disk.get(&key).await.unwrap().unwrap();
    let mut bundle = decode_snapshot(&lab.seen(), &stored.bytes).unwrap();
    bundle.header.root_tree = bundle.header.linked_tree.expect("a linked tree");
    let rest = read_files(&bundle, &lab.chunks().await).unwrap();
    assert_eq!(rest, files(&[("artifacts/kept.bin", &content(2))]));
}
