//! `kleya space recover --shared`, on the roots and snapshots that real daemons have published.

use super::*;
use space_core::{
    authority::SLICE_ROOT_AAD,
    crypto::sign_slice_root,
    model::{
        root_plans_digest, worker::PlanSource, RootFailureReason as Reason, RootMark, RootMarks,
        RootPlan,
    },
    shared::RootPosition,
};

const BOTH: [SharedSlice; 2] = [SharedSlice::UnionCas, SharedSlice::Coord];
const COORD: SharedSlice = SharedSlice::Coord;
const UNION: SharedSlice = SharedSlice::UnionCas;
/// Time between two rounds of [`History::new`].
const ROUND: u64 = 600;

/// What the operator gives to one run of the command.
#[derive(Clone, Copy, Default)]
pub(super) struct Ask {
    marks: RootMarks,
    pub(super) accept_loss: bool,
}

const LOSSY: Ask = Ask {
    marks: RootMarks {
        union_cas: None,
        coord: None,
    },
    accept_loss: true,
};

fn marked(slice: SharedSlice, mark: RootMark) -> Ask {
    let mut ask = Ask::default();
    ask.marks.set(slice, Some(mark));
    ask
}

impl Lab {
    pub(super) async fn ask_roots_over(
        &self,
        line: &Arc<Line>,
        ask: Ask,
        apply: Option<Blake3Digest>,
    ) -> Result<WorkerResponse> {
        let request = WorkerRequest::RecoverRoots {
            config: Box::new(self.auth.config.clone()),
            subkeys: self.subkeys(),
            authority: self.lock(vec![]),
            marks: ask.marks,
            accept_loss: ask.accept_loss,
            apply,
        };
        request.validate().unwrap();
        let store = Arc::clone(line) as Arc<dyn ObjectStore>;
        let response = Box::pin(execute_worker(request, Some(store), self.operator.path())).await;
        // Let the lock that the run has released expire.
        self.clock.advance(1);
        response
    }

    pub(super) async fn root_plans(&self, ask: Ask) -> Vec<RootPlan> {
        match self.ask_roots_over(&self.line(), ask, None).await.unwrap() {
            WorkerResponse::Ok => Vec::new(),
            WorkerResponse::RecoverRootsPlan { roots } => roots,
            other => panic!("expected plans, got {other:?}"),
        }
    }

    /// Make plans and carry them out, as an operator who answers yes at once.
    pub(super) async fn repair_roots(&self, ask: Ask) -> Vec<RootPlan> {
        let plans = self.root_plans(ask).await;
        assert_ne!(plans, []);
        let confirmed = root_plans_digest(&plans).unwrap();
        let line = self.line();
        let repaired = self.ask_roots_over(&line, ask, Some(confirmed)).await;
        let WorkerResponse::RootsRecovered { roots } = repaired.unwrap() else {
            panic!("the roots were not repaired");
        };
        for plan in &plans {
            let root = self.root(plan.slice).await;
            assert_eq!(roots.get(plan.slice), Some(RootMark::of(&root)));
            assert_eq!(root.repaired_seq, Some(root.seq));
            assert!(plan.mark.is_none_or(|mark| root.seq > mark.seq));
        }
        self.assert_roots_pass(roots).await;
        plans
    }

    /// Both roots pass for a machine with `marks` and in the check of the bucket.
    async fn assert_roots_pass(&self, marks: RootMarks) {
        let ask = Ask {
            marks,
            accept_loss: false,
        };
        assert_eq!(self.root_plans(ask).await, []);
        let failures = self.recover_check().await;
        assert!(
            !failures.iter().any(|(key, _)| key.starts_with("roots/")),
            "{failures:?}"
        );
    }

    async fn root_mark(&self, slice: SharedSlice) -> RootMark {
        RootMark::of(&self.root(slice).await)
    }

    /// Lose the packlet that holds `content`.
    async fn lose(&self, content: &[u8]) {
        let key = self.packlet_with(content).await;
        self.delete(&key).await;
    }

    async fn sealed_root(&self, slice: SharedSlice) -> (Vec<u8>, u64) {
        let key = slice.root_key();
        let bytes = self.disk.get(key).await.unwrap().unwrap().bytes;
        (bytes, self.disk.list(key).await.unwrap()[0].stored_at_unix)
    }

    /// Put an object back at the key of a root as it was at some time.
    async fn put_root(&self, slice: SharedSlice, (bytes, stored_at): (Vec<u8>, u64)) {
        let any = PutCondition::Unconditional;
        self.disk.put(slice.root_key(), bytes, any).await.unwrap();
        self.disk
            .set_stored_at(slice.root_key(), stored_at)
            .unwrap();
    }
}

fn shared_file(round: u64) -> (String, Vec<u8>) {
    (format!("shared/round-{round}.bin"), content(100 + round))
}

fn artifact(round: u64) -> (String, Vec<u8>) {
    (format!("artifacts/round-{round}.bin"), content(200 + round))
}

/// Three publications of both slices, each with one more file, and one host that has them all.
struct History {
    lab: Arc<Lab>,
    host: Host,
    /// The marks of the roots after each round.
    marks: Vec<RootMarks>,
    /// Sealed roots after each round.
    roots: Vec<[(Vec<u8>, u64); 2]>,
}

impl History {
    async fn new(seed: u8) -> Self {
        let lab = Lab::new(seed).await;
        let host = lab.host().await;
        let (mut marks, mut roots) = (Vec::new(), Vec::new());
        for round in 0..3 {
            for (path, content) in [shared_file(round), artifact(round)] {
                host.put(&path, &content).await;
            }
            host.exchange().await;
            let mut now = RootMarks::default();
            for slice in BOTH {
                now.set(slice, Some(lab.root_mark(slice).await));
            }
            marks.push(now);
            roots.push([lab.sealed_root(UNION).await, lab.sealed_root(COORD).await]);
            lab.clock.advance(ROUND);
        }
        Self {
            lab,
            host,
            marks,
            roots,
        }
    }

    fn mark(&self, round: usize, slice: SharedSlice) -> RootMark {
        self.marks[round].get(slice).unwrap()
    }

    /// Lose the listing of a round.
    async fn lose_listing(&self, round: usize, slice: SharedSlice) {
        let digest = self.mark(round, slice).root_snapshot;
        self.lab.delete(&s3_keys::snapshot(&digest)).await;
    }

    /// Rounds whose files a host without a history finds.
    async fn assert_found(&self, shared: &[u64], artifacts: &[u64], case: &str) {
        let other = self.lab.host().await;
        other.exchange().await;
        for round in 0..3 {
            for (known, (path, content)) in
                [(shared, shared_file(round)), (artifacts, artifact(round))]
            {
                let expected = known.contains(&round).then_some(content);
                assert_eq!(other.find_content(&path).await, expected, "{case}: {path}");
            }
        }
        other.stop().await;
    }
}

impl Host {
    /// Content of a file anywhere in the Space, if there is one.
    async fn find_content(&self, path: &str) -> Option<Vec<u8>> {
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        vfs.lookup_rel_path(path).unwrap()?;
        self.content_at(path).await
    }
}

const ALL: [u64; 3] = [0, 1, 2];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn roots_that_pass_are_left_alone() {
    // A Space without shared data has nothing to repair, also not with a loss.
    let lab = Lab::new(0xD0).await;
    for ask in [Ask::default(), LOSSY] {
        assert_eq!(lab.root_plans(ask).await, []);
    }
    let history = History::new(0xD1).await;
    let lab = &history.lab;
    let before = lab.backup().await;
    let marks = history.marks[2];
    let with_marks = Ask {
        marks,
        accept_loss: true,
    };
    let older = Ask {
        marks: history.marks[0],
        accept_loss: false,
    };
    for ask in [Ask::default(), LOSSY, with_marks, older] {
        assert_eq!(lab.root_plans(ask).await, []);
        let any = Some(Blake3Digest::hash(b"an earlier plan"));
        let applied = lab.ask_roots_over(&lab.line(), ask, any).await.unwrap();
        assert_eq!(applied, WorkerResponse::Ok);
    }
    lab.delete(s3_keys::git_lock()).await;
    let keys = |backup: Vec<(ObjectMeta, Vec<u8>)>| -> Vec<_> {
        backup
            .into_iter()
            .map(|(meta, bytes)| (meta.key, bytes))
            .collect()
    };
    assert_eq!(keys(lab.backup().await), keys(before));
    history.host.stop().await;
}

/// Put something at the key of the root of `slice` that no host accepts.
async fn damage_root(history: &History, slice: SharedSlice, reason: Reason) {
    let (lab, key) = (&history.lab, slice.root_key());
    let (_, stored_at) = lab.sealed_root(slice).await;
    let any = PutCondition::Unconditional;
    let resigned = |workspaces: Vec<WorkspaceName>, seq: u64| {
        let lock = lab.lock(workspaces);
        let signer = HybridSigningKeyPair::from_seeds([0x31; 32], [0x32; 32]).unwrap();
        let place = RootPosition::new(seq, history.mark(2, slice).root_snapshot);
        let (id, now) = (lab.auth.config.space_id, lab.clock.now_unix());
        let (kind, grant) = (slice.kind(), Some(lock.grant.clone()));
        sign_slice_root(&signer, id, kind, place, now, lock.member, grant).unwrap()
    };
    match reason {
        Reason::Missing => lab.delete(key).await,
        Reason::Time => lab.disk.set_stored_at(key, stored_at + DAY).unwrap(),
        Reason::Multipart => lab.disk.set_multipart(key, true).unwrap(),
        Reason::Invalid => {
            let garbled = b"no root at all".to_vec();
            lab.disk.put(key, garbled, any).await.unwrap();
        }
        Reason::Grant => {
            // A host whose grant names workspaces replaces the root.
            let root = resigned(vec![lab.ws.clone()], 4);
            let (disk, keys) = (lab.disk.as_ref(), &lab.auth.keys);
            put_sealed(disk, keys, key, SLICE_ROOT_AAD, &root, any)
                .await
                .unwrap();
        }
        other => panic!("{other:?} is no damage of the object"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_root_that_does_not_count_is_replaced_without_a_loss() {
    let history = History::new(0xD2).await;
    let lab = &history.lab;
    let backup = lab.backup().await;
    let reasons = [
        Reason::Missing,
        Reason::Time,
        Reason::Multipart,
        Reason::Invalid,
        Reason::Grant,
    ];
    for reason in reasons {
        for damaged in [&BOTH[..1], &BOTH[1..], &BOTH] {
            let case = format!("{reason:?} {damaged:?}");
            for slice in damaged {
                damage_root(&history, *slice, reason).await;
            }
            // Without a mark the newest snapshot counts, and with the last one as well.
            let marks = Ask {
                marks: history.marks[2],
                accept_loss: false,
            };
            let source = |ask: Ask| {
                let has_mark = !ask.marks.is_empty();
                if has_mark {
                    PlanSource::Mark
                } else {
                    PlanSource::Other
                }
            };
            for ask in [Ask::default(), marks] {
                let plans = lab.root_plans(ask).await;
                let slices: Vec<SharedSlice> = plans.iter().map(|plan| plan.slice).collect();
                assert_eq!(slices, damaged, "{case}");
                for plan in &plans {
                    let last = history.mark(2, plan.slice);
                    assert_eq!((plan.reason, plan.source), (reason, source(ask)), "{case}");
                    assert_eq!(plan.base_snapshot, Some(last.root_snapshot), "{case}");
                    assert_eq!((plan.base_seq, &plan.newer), (Some(3), &None), "{case}");
                    assert_eq!(plan.mark, ask.marks.get(plan.slice), "{case}");
                    assert!(!plan.loses() && plan.is_plausible(), "{case}");
                }
            }
            lab.repair_roots(Ask::default()).await;
            for slice in damaged {
                assert_eq!(lab.root(*slice).await.seq, 4, "{case}");
            }
            history.assert_found(&ALL, &ALL, &case).await;
            lab.restore(&backup).await;
        }
    }
    history.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_root_that_was_rolled_back_is_noticed_with_a_mark() {
    let history = History::new(0xD3).await;
    let lab = &history.lab;
    for (slice, old) in BOTH.into_iter().zip(history.roots[0].clone()) {
        lab.put_root(slice, old).await;
    }
    // Nothing on this machine says that there were newer roots.
    assert_eq!(lab.root_plans(Ask::default()).await, []);
    let ask = Ask {
        marks: history.marks[2],
        accept_loss: false,
    };
    let plans = lab.repair_roots(ask).await;
    for plan in &plans {
        assert_eq!(
            (plan.reason, plan.source),
            (Reason::RolledBack, PlanSource::Mark)
        );
        assert_eq!(
            plan.base_snapshot,
            Some(history.mark(2, plan.slice).root_snapshot)
        );
        assert_eq!(lab.root(plan.slice).await.seq, 4);
    }
    assert_eq!(plans.len(), 2);
    history.assert_found(&ALL, &ALL, "rolled back").await;
    history.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_newer_snapshot_is_named_with_the_mark_that_selects_it() {
    let history = History::new(0xD4).await;
    let lab = &history.lab;
    lab.delete(COORD.root_key()).await;
    // An old mark, such as that of a machine which has not looked for some time.
    let plans = lab.root_plans(marked(COORD, history.mark(0, COORD))).await;
    let [plan] = &plans[..] else {
        panic!("{plans:?}")
    };
    assert_eq!((plan.source, plan.base_seq), (PlanSource::Mark, Some(1)));
    let newer = plan.newer.as_ref().unwrap();
    assert_eq!(
        newer.mark.root_snapshot,
        history.mark(2, COORD).root_snapshot
    );
    assert_eq!(newer.author, lab.root(UNION).await.author_endpoint);

    let plans = lab.repair_roots(marked(COORD, newer.mark)).await;
    assert_eq!((plans[0].base_seq, &plans[0].newer), (Some(3), &None));
    history.assert_found(&ALL, &ALL, "newer").await;
    history.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refs_do_not_stay_ahead_of_their_objects() {
    let history = History::new(0xD5).await;
    let lab = &history.lab;
    let intact = lab.backup().await;
    // Whether the last list of objects is gone, or one of its files.
    for is_listed in [false, true] {
        for loses_root in [false, true] {
            let case = format!("listed {is_listed}, root lost {loses_root}");
            if is_listed {
                lab.lose(&artifact(2).1).await;
            } else {
                history.lose_listing(2, UNION).await;
            }
            if loses_root {
                lab.delete(UNION.root_key()).await;
            }
            let ask = marked(UNION, history.mark(2, UNION));
            let plans = lab.repair_roots(ask).await;
            let [union_cas, coord] = &plans[..] else {
                panic!("{case}: {plans:?}")
            };
            let reason = if loses_root {
                Reason::Missing
            } else {
                Reason::Incomplete
            };
            assert_eq!(
                (union_cas.slice, union_cas.reason),
                (UNION, reason),
                "{case}"
            );
            assert_eq!(union_cas.base_seq, Some(2), "{case}");
            let lost = if is_listed {
                vec![artifact(2).0]
            } else {
                vec![]
            };
            assert_eq!(union_cas.lost_files, lost, "{case}");
            assert_eq!(
                (coord.slice, coord.reason),
                (COORD, Reason::OlderObjects),
                "{case}"
            );
            assert_eq!((coord.base_seq, coord.loses()), (Some(2), false), "{case}");
            history.assert_found(&ALL[..2], &ALL[..2], &case).await;
            lab.restore(&intact).await;
        }
    }
    history.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn lost_files_are_listed_and_left_out_only_when_accepted() {
    let history = History::new(0xD6).await;
    let lab = &history.lab;
    let intact = lab.backup().await;
    // A file that every snapshot has: none of them is complete.
    lab.lose(&shared_file(0).1).await;
    let before = lab.root(COORD).await;
    let plans = lab.root_plans(Ask::default()).await;
    let [plan] = &plans[..] else {
        panic!("{plans:?}")
    };
    assert_eq!(
        (plan.reason, plan.source),
        (Reason::Incomplete, PlanSource::None)
    );
    assert_eq!(
        (&plan.lost_files, plan.lost_files_total),
        (&vec![shared_file(0).0], 1)
    );
    assert_eq!(plan.lost_from, Some(before.root_snapshot));
    // Carrying out a plan that restores nothing changes nothing.
    let confirmed = root_plans_digest(&plans).unwrap();
    let refused = lab
        .ask_roots_over(&lab.line(), Ask::default(), Some(confirmed))
        .await;
    assert!(refused.unwrap_err().to_string().contains("is complete"));
    assert_eq!(lab.root(COORD).await, before);

    let plans = lab.repair_roots(LOSSY).await;
    assert_eq!(
        (plans[0].source, plans[0].base_seq),
        (PlanSource::Store, Some(3))
    );
    assert_eq!(plans[0].lost_files, [shared_file(0).0]);
    let header = lab.root_snapshot(COORD).await.header;
    assert_eq!(
        (header.seq, header.parent_snapshot),
        (4, plans[0].base_snapshot)
    );
    history.assert_found(&ALL[1..], &ALL, "one file lost").await;

    // A host that still has the file publishes it again.
    history.host.exchange().await;
    history
        .assert_found(&ALL, &ALL, "one file lost and found")
        .await;
    lab.restore(&intact).await;
    history.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slice_without_any_snapshot_becomes_empty_when_accepted() {
    let history = History::new(0xD7).await;
    let lab = &history.lab;
    let intact = lab.backup().await;
    for (slice, shared, artifacts) in [(UNION, &ALL[..], &ALL[..0]), (COORD, &ALL[..0], &ALL[..])] {
        for round in 0..3 {
            history.lose_listing(round, slice).await;
        }
        for loses_root in [false, true] {
            if loses_root {
                lab.delete(slice.root_key()).await;
            }
            let plans = lab.root_plans(Ask::default()).await;
            assert_eq!((plans[0].slice, plans[0].source), (slice, PlanSource::None));
            let reason = if loses_root {
                Reason::Missing
            } else {
                Reason::Incomplete
            };
            assert_eq!((plans[0].reason, plans[0].base_snapshot), (reason, None));
            assert_eq!(plans.len(), 1, "{plans:?}");
        }
        let plans = lab.repair_roots(LOSSY).await;
        assert_eq!(
            (plans[0].slice, plans[0].source),
            (slice, PlanSource::Empty)
        );
        // `shared/` is in the same snapshot as the refs, so that one stays.
        history
            .assert_found(shared, artifacts, "one slice empty")
            .await;
        // The host that has everything brings it back.
        history.host.exchange().await;
        history
            .assert_found(&ALL, &ALL, "one slice empty, then full")
            .await;
        lab.restore(&intact).await;
        history.host.rehydrate_shared().await;
    }

    for key in lab
        .keys("snapshots/")
        .await
        .into_iter()
        .chain(lab.keys("roots/").await)
    {
        lab.delete(&key).await;
    }
    let lost = Ask {
        marks: history.marks[2],
        accept_loss: true,
    };
    let plans = lab.repair_roots(lost).await;
    assert_eq!(plans.len(), 2);
    assert!(plans.iter().all(|plan| plan.source == PlanSource::Empty));
    history.assert_found(&[], &[], "nothing left").await;
    history.host.exchange().await;
    history.assert_found(&ALL, &ALL, "brought back").await;
    history.host.stop().await;
}

impl Host {
    /// Take over what the bucket has after it was put back to an earlier state, which marks
    /// refuse: the next root has to be newer than all that this host has seen.
    async fn rehydrate_shared(&self) {
        let lab = &self.lab;
        let mut marks = RootMarks::default();
        for slice in BOTH {
            let mut mark = lab.root_mark(slice).await;
            mark.seq += 100;
            marks.set(slice, Some(mark));
        }
        let ask = Ask {
            marks,
            accept_loss: false,
        };
        lab.repair_roots(ask).await;
        self.exchange().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn snapshots_that_nobody_may_have_written_do_not_count() {
    let history = History::new(0xD8).await;
    let lab = &history.lab;
    lab.delete(UNION.root_key()).await;
    lab.delete(COORD.root_key()).await;
    // Stored a day after they were made, as if someone had kept them back.
    let last = history.marks[2];
    for slice in BOTH {
        let key = s3_keys::snapshot(&last.get(slice).unwrap().root_snapshot);
        let late = lab.disk.list(&key).await.unwrap()[0].stored_at_unix + DAY;
        lab.disk.set_stored_at(&key, late).unwrap();
    }
    for plan in lab.root_plans(Ask::default()).await {
        assert_eq!((plan.source, plan.base_seq), (PlanSource::Other, Some(2)));
        assert_eq!(plan.newer, None);
    }
    // A mark vouches for the snapshot that it names, whenever it was stored.
    let ask = Ask {
        marks: last,
        accept_loss: false,
    };
    for plan in lab.root_plans(ask).await {
        assert_eq!((plan.source, plan.base_seq), (PlanSource::Mark, Some(3)));
    }
    // Damaged ones are passed over, and what belongs to the other slice as well.
    let any = PutCondition::Unconditional;
    for slice in BOTH {
        let key = s3_keys::snapshot(&last.get(slice).unwrap().root_snapshot);
        lab.disk
            .put(&key, b"garbled".to_vec(), any.clone())
            .await
            .unwrap();
    }
    for plan in lab.root_plans(ask).await {
        assert_eq!((plan.source, plan.base_seq), (PlanSource::Other, Some(2)));
    }
    let mut swapped = RootMarks::default();
    swapped.set(UNION, last.get(COORD));
    let ask = Ask {
        marks: swapped,
        accept_loss: false,
    };
    assert_eq!(lab.root_plans(ask).await[0].source, PlanSource::Other);
    history.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_what_was_confirmed_is_written() {
    let history = History::new(0xD9).await;
    let lab = &history.lab;
    lab.delete(COORD.root_key()).await;
    let plans = lab.root_plans(Ask::default()).await;
    let confirmed = Some(root_plans_digest(&plans).unwrap());
    // The snapshot is gone by the time the operator answers.
    let digest = history.mark(2, COORD).root_snapshot;
    let key = s3_keys::snapshot(&digest);
    let bytes = lab.disk.get(&key).await.unwrap().unwrap().bytes;
    let stored_at = lab.disk.list(&key).await.unwrap()[0].stored_at_unix;
    lab.delete(&key).await;
    let refused = lab
        .ask_roots_over(&lab.line(), Ask::default(), confirmed)
        .await;
    assert!(refused
        .unwrap_err()
        .to_string()
        .contains("nothing was changed"));
    assert_eq!(lab.keys(COORD.root_key()).await, [""; 0]);
    let any = PutCondition::Unconditional;
    lab.disk.put(&key, bytes, any).await.unwrap();
    lab.disk.set_stored_at(&key, stored_at).unwrap();

    // A host repairs the root between the last look and the write.
    let line = lab.line();
    let (host, writes) = (&history.host, Arc::new(Mutex::new(0)));
    let (disk, sealed) = (Arc::clone(&lab.disk), history.roots[2][1].clone());
    let counted = Arc::clone(&writes);
    line.before_each(move |request| {
        let (disk, sealed, counted) = (Arc::clone(&disk), sealed.clone(), Arc::clone(&counted));
        async move {
            if request.is(Op::Put, COORD.root_key()) {
                *counted.lock().unwrap() += 1;
                let any = PutCondition::Unconditional;
                disk.put(COORD.root_key(), sealed.0, any).await.unwrap();
                disk.set_stored_at(COORD.root_key(), sealed.1).unwrap();
            }
            Act::Go
        }
    });
    let refused = lab.ask_roots_over(&line, Ask::default(), confirmed).await;
    assert!(refused
        .unwrap_err()
        .to_string()
        .contains("has changed since"));
    assert_eq!(*writes.lock().unwrap(), 1);
    assert_eq!(lab.root_mark(COORD).await, history.mark(2, COORD));
    // By now both roots pass.
    let done = lab
        .ask_roots_over(&lab.line(), Ask::default(), confirmed)
        .await;
    assert_eq!(done.unwrap(), WorkerResponse::Ok);
    host.exchange().await;
    history.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repair_can_be_repeated_after_any_failure() {
    let history = History::new(0xDA).await;
    let lab = &history.lab;
    let ask = marked(UNION, history.mark(2, UNION));
    history.lose_listing(2, UNION).await;
    let damaged = lab.backup().await;
    let confirmed = Some(root_plans_digest(&lab.root_plans(ask).await).unwrap());
    let line = lab.line();
    let done = lab.ask_roots_over(&line, ask, confirmed).await.unwrap();
    assert!(
        matches!(done, WorkerResponse::RootsRecovered { .. }),
        "{done:?}"
    );
    let requests = line.requests().len();
    let is_write = |r: &Request| r.op == Op::Put && r.key.starts_with("roots/");
    let first_write = line.requests().iter().position(is_write).unwrap();
    let mut halves = 0;
    let failures = (0..requests).flat_map(|number| {
        // One request fails, or that one and all after it.
        [
            (number, Act::Fail, false),
            (number, Act::Fail, true),
            (number, Act::LoseAnswer, false),
        ]
    });
    for (number, act, all) in failures {
        let case = format!("{number} {act:?} {all}");
        lab.restore(&damaged).await;
        // The restored objects have other ETags.
        let confirmed = Some(root_plans_digest(&lab.root_plans(ask).await).unwrap());
        let line = lab.line();
        line.before_each(move |request| async move {
            if request.number == number || (all && request.number > number) {
                act
            } else {
                Act::Go
            }
        });
        let failed = lab.ask_roots_over(&line, ask, confirmed).await;
        if number < first_write {
            assert!(failed.is_err(), "{case}: {failed:?}");
        }
        lab.delete(s3_keys::git_lock()).await;
        // Nothing is ever left with new refs whose objects are lost: either both roots are as
        // before, or `coord` went back first, and the next run takes `union-cas` with it. That
        // needs no mark, because the damaged root is still there.
        let plans = lab.root_plans(Ask::default()).await;
        if let [plan] = &plans[..] {
            assert_eq!(
                (plan.slice, plan.reason),
                (UNION, Reason::Incomplete),
                "{case}"
            );
            assert_eq!(lab.root_snapshot(COORD).await.header.seq, 2, "{case}");
            halves += 1;
        }
        if !plans.is_empty() {
            lab.repair_roots(ask).await;
        }
        for slice in BOTH {
            assert_eq!(lab.root(slice).await.repaired_seq, Some(4), "{case}");
            assert_eq!(lab.root_snapshot(slice).await.header.seq, 2, "{case}");
        }
    }
    assert!(halves > 0);
    history.assert_found(&ALL[..2], &ALL[..2], "repeated").await;

    // What is published after a repair is not held against the root of `union-cas`.
    lab.clock.advance(ROUND);
    let other = lab.host().await;
    other.exchange().await;
    let (path, content) = shared_file(7);
    other.put(&path, &content).await;
    other.exchange().await;
    assert_eq!(lab.root_plans(Ask::default()).await, []);
    other.stop().await;
    history.host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repair_beside_hosts_loses_nothing_that_they_have() {
    let history = History::new(0xDB).await;
    let lab = &history.lab;
    let other = lab.host().await;
    other.exchange().await;
    // Unpublished changes on both hosts, and then the last round is lost.
    let (mine, theirs) = (shared_file(8), artifact(9));
    history.host.put(&mine.0, &mine.1).await;
    other.put(&theirs.0, &theirs.1).await;
    for slice in BOTH {
        lab.delete(slice.root_key()).await;
        history.lose_listing(2, slice).await;
    }
    let plans = lab.repair_roots(Ask::default()).await;
    assert!(
        plans.iter().all(|plan| plan.base_seq == Some(2)),
        "{plans:?}"
    );
    for host in [&history.host, &other, &history.host, &other] {
        host.exchange().await;
        lab.clock.advance(1);
    }
    let rounds = ALL
        .into_iter()
        .flat_map(|round| [shared_file(round), artifact(round)]);
    for (path, content) in rounds.chain([mine, theirs]) {
        for host in [&history.host, &other] {
            assert_eq!(
                host.find_content(&path).await.as_ref(),
                Some(&content),
                "{path}"
            );
        }
    }
    other.stop().await;
    history.host.stop().await;
}
