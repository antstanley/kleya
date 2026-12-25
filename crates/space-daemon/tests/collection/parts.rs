//! Snapshots of workspaces that are stored in parts: what other hosts read of them, and that
//! nothing which is missing ever looks as if its writer had removed it.

use super::*;
use space_core::{
    limits::{CONTRIBUTION_TAIL_BYTES, FLUSH_COMMIT_SECONDS_MAX},
    model::worker::PlanSource,
};
use std::sync::atomic::{AtomicU32, Ordering};

/// So many small artifacts have to become a part of the contribution.
const ARTIFACTS_OF_A_PART: u64 = 30;
/// Bytes of a small artifact, which a listing holds itself.
const SMALL_BYTES: usize = 1_000;
const _: () =
    assert!(ARTIFACTS_OF_A_PART * SMALL_BYTES as u64 * 4 / 3 > CONTRIBUTION_TAIL_BYTES as u64);

/// Small artifacts by their key.
fn small(seeds: std::ops::Range<u64>) -> Files {
    let bytes = |seed| content(seed)[..SMALL_BYTES].to_vec();
    seeds
        .map(|seed| (format!("{seed:04}.txt"), bytes(seed)))
        .collect()
}

/// The same as a snapshot lists them.
fn linked(artifacts: &Files) -> Files {
    let artifacts = artifacts.iter();
    artifacts
        .map(|(key, bytes)| (format!("artifacts/{key}"), bytes.clone()))
        .collect()
}

impl Lab {
    /// A host with a grant for the workspace of the lab, so that it contributes its artifacts.
    pub(super) async fn contributor(self: &Arc<Self>) -> Host {
        let mut host = self.idle_host().await;
        host.limited_to = vec![self.ws.clone()];
        let mountpoint = host.node.tmp.path().join("mnt");
        host.mountpoint = Some(mountpoint.display().to_string());
        Box::pin(host.start()).await;
        host
    }

    /// What the stored lease contributes.
    pub(super) async fn contributed(&self) -> std::result::Result<Files, String> {
        let lease = self.stored_lease().await.ok_or("no lease")?;
        linked_files_of(self.disk.as_ref(), &self.seen(), &lease.root_snapshot).await
    }

    /// The object that the stored lease names.
    async fn top(&self) -> SnapshotBundle {
        let lease = self.stored_lease().await.unwrap();
        let top = listing_of(self.disk.as_ref(), &self.seen(), &lease.root_snapshot).await;
        top.unwrap()
    }

    /// Keys of all objects of the snapshot that the lease names, itself first.
    async fn objects(&self) -> Vec<String> {
        let digest = self.stored_lease().await.unwrap().root_snapshot;
        let top = self.top().await;
        let all = [&digest].into_iter().chain(top.header.all_parts());
        all.map(s3_keys::snapshot).collect()
    }
}

impl Host {
    pub(super) async fn put_all(&self, artifacts: &Files) {
        for (key, bytes) in artifacts {
            self.put(&format!("artifacts/{key}"), bytes).await;
        }
    }

    /// Artifacts of the workspace of the lab, as another host shows them.
    async fn shown(&self) -> Files {
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        let root = format!("artifacts/.ws/{}", self.lab.ws);
        let Some(root) = vfs.lookup_rel_path(&root).unwrap() else {
            return Files::new();
        };
        let mut shown = Files::new();
        for (name, inode) in vfs.store().get_dirents(root).unwrap() {
            let read = vfs.read(inode, 0, 1 << 20).await.unwrap();
            shown.insert(name, read.data);
        }
        shown
    }

    /// Apply what other hosts have contributed, and return why something was not.
    async fn follow(&self) -> Option<String> {
        self.daemon().daemon().apply_contributions().await;
        self.publication().await.last_error
    }

    /// Snapshots that this host has read from the bucket.
    fn snapshots_read(&self) -> BTreeSet<String> {
        let requests = self.line.requests();
        let read = requests.into_iter();
        let read = read.filter(|request| request.is(Op::Get, "snapshots/"));
        read.map(|request| request.key).collect()
    }
}

/// A host whose contribution has two parts and some files that the snapshot lists itself.
async fn two_parts(seed: u8) -> (Arc<Lab>, Host, Files) {
    let lab = Lab::new(seed).await;
    let host = lab.contributor().await;
    host.hold(false).await;
    host.write("agent-1/file.bin", &content(1)).await;
    let mut all = Files::new();
    for seeds in [
        100..100 + ARTIFACTS_OF_A_PART,
        200..200 + ARTIFACTS_OF_A_PART,
        300..303,
    ] {
        let more = small(seeds);
        host.put_all(&more).await;
        host.flush().await.unwrap();
        all.extend(more);
    }
    let header = lab.top().await.header;
    assert_eq!(
        (header.parts.len(), header.listed_tree.is_some()),
        (2, true)
    );
    assert_eq!(lab.contributed().await, Ok(linked(&all)));
    (lab, host, all)
}

/// A holder that has not taken over the contribution of the last one loses the workspace. What it
/// puts into quarantine does not say that there was no contribution, as a repair could use it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quarantine_says_that_it_lacks_the_contribution_of_the_last_holder() {
    let (lab, mut first, all) = two_parts(0xAA).await;
    first.crash().await;
    // It cannot show or take over anything without a mount.
    let second = lab.host().await;
    second.hold(true).await;
    second.write("agent-1/file.bin", &content(2)).await;
    let third = lab.contributor().await;
    third.hold(true).await;
    let fenced = second.flush().await.unwrap_err();
    assert!(matches!(fenced, SpaceError::LeaseFenced { .. }), "{fenced}");
    let digest = gc::quarantined(&lab).await;
    let top = listing_of(lab.disk.as_ref(), &lab.seen(), &digest).await;
    let header = top.unwrap().header;
    assert!(header.lacks_contribution);
    assert_eq!((header.linked_tree, header.parts.len()), (None, 0));
    assert_eq!(lab.contributed().await, Ok(linked(&all)));
    second.stop().await;
    third.stop().await;
    first.start().await;
    first.stop().await;
}

/// A host that knows the last contribution reads what is new in the next one, and never the list
/// of the files of the workspace, which is most of a snapshot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_follower_reads_what_is_new_of_a_contribution_and_nothing_else() {
    let (lab, mut host, mut all) = two_parts(0xA1).await;
    // A host that has just started has nothing in memory that others could read instead.
    host.crash().await;
    host.start().await;
    let other = lab.contributor().await;
    assert_eq!(other.follow().await, None);
    assert_eq!(other.shown().await, all);
    let objects = |lab: Arc<Lab>| async move {
        let files_part = s3_keys::snapshot(&lab.top().await.header.files_part.unwrap());
        let all: BTreeSet<_> = lab.objects().await.into_iter().collect();
        assert!(all.contains(&files_part));
        (all, files_part)
    };
    let (mut before, files_part) = objects(Arc::clone(&lab)).await;
    before.remove(&files_part);
    assert_eq!(other.snapshots_read(), before);

    // A few artifacts, then so many that they become a part, and then only files.
    let few = small(303..305);
    let many = small(305..305 + ARTIFACTS_OF_A_PART);
    for (more, new) in [(few, 1), (many, 2), (Files::new(), 1)] {
        host.put_all(&more).await;
        host.write("agent-1/file.bin", &content(2_000 + more.len() as u64))
            .await;
        host.flush().await.unwrap();
        host.crash().await;
        host.start().await;
        all.extend(more);
        other.line.clear();
        assert_eq!(other.follow().await, None);
        assert_eq!(other.shown().await, all);
        let (now, files_part) = objects(Arc::clone(&lab)).await;
        let read = other.snapshots_read();
        assert_eq!(read.len(), new, "{read:?}");
        assert!(read.is_subset(&now) && !read.contains(&files_part));
        assert_eq!(other.line.count(Op::Range, "packlets/"), 0);
    }
    host.stop().await;
    other.stop().await;
}

/// Ways in which an object of a snapshot is not what its key says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Damage {
    Gone,
    Garbled,
    /// The content of another object of the same snapshot.
    Swapped,
    /// The store does not answer.
    Unanswered,
}

const DAMAGES: [Damage; 4] = [
    Damage::Gone,
    Damage::Garbled,
    Damage::Swapped,
    Damage::Unanswered,
];

/// Damage the object `key` on the way to `line`.
async fn damage(lab: &Lab, line: &Line, key: &str, how: Damage) {
    let any = PutCondition::Unconditional;
    match how {
        Damage::Gone => lab.delete(key).await,
        Damage::Garbled => {
            let mut bytes = lab.disk.get(key).await.unwrap().unwrap().bytes;
            let middle = bytes.len() / 2;
            bytes[middle] ^= 1;
            lab.disk.put(key, bytes, any).await.unwrap();
        }
        Damage::Swapped => {
            let objects = lab.objects().await;
            let other = objects.iter().find(|other| *other != key).unwrap();
            let bytes = lab.disk.get(other).await.unwrap().unwrap().bytes;
            lab.disk.put(key, bytes, any).await.unwrap();
        }
        Damage::Unanswered => {
            let key = key.to_owned();
            line.before_each(move |request| {
                let is_it = request.key == key;
                async move {
                    if is_it {
                        Act::Fail
                    } else {
                        Act::Go
                    }
                }
            });
        }
    }
}

/// A host goes on to show what it had, or nothing, until it can read all of a contribution.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_contribution_that_cannot_be_read_in_full_changes_nothing_on_other_hosts() {
    let (lab, mut host, mut all) = two_parts(0xA2).await;
    let (earlier, before) = (lab.backup().await, all.clone());
    let had = lab.objects().await;
    let more = small(400..400 + ARTIFACTS_OF_A_PART);
    host.put_all(&more).await;
    host.flush().await.unwrap();
    all.extend(more);
    assert_eq!(lab.contributed().await, Ok(linked(&all)));
    // Nobody can read it from there instead.
    host.crash().await;

    let backup = lab.backup().await;
    let files_part = s3_keys::snapshot(&lab.top().await.header.files_part.unwrap());
    let objects = lab.objects().await;
    assert_eq!(objects.len(), 5, "the snapshot, the files and three parts");
    for key in &objects {
        for how in DAMAGES {
            for knows in [false, true] {
                let other = lab.contributor().await;
                if knows {
                    lab.restore(&earlier).await;
                    assert_eq!(other.follow().await, None);
                    assert_eq!(other.shown().await, before);
                    lab.restore(&backup).await;
                }
                damage(&lab, &other.line, key, how).await;
                let error = other.follow().await;
                let shown = other.shown().await;
                // Nobody misses what only the next holder needs, or what is known already.
                if *key == files_part || knows && had.contains(key) {
                    assert_eq!((error, &shown), (None, &all), "{key} {how:?}");
                } else {
                    assert!(error.is_some(), "{key} {how:?}");
                    let expected = if knows { &before } else { &Files::new() };
                    assert_eq!(shown, *expected, "{key} {how:?}");
                }
                other.line.clear();
                lab.restore(&backup).await;
                other.stop().await;
            }
        }
    }
    host.start().await;
    host.stop().await;
}

/// The next holder of a workspace needs all of a snapshot, and gets nothing of it otherwise.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_is_only_taken_over_with_all_parts_of_its_snapshot() {
    let (lab, mut host, all) = two_parts(0xA3).await;
    host.crash().await;
    let backup = lab.backup().await;
    let snapshot = lab.stored_lease().await.unwrap().root_snapshot;
    let objects = lab.objects().await;
    assert_eq!(objects.len(), 4, "the snapshot, the files and two parts");
    for key in &objects {
        for how in DAMAGES {
            let next = lab.contributor().await;
            damage(&lab, &next.line, key, how).await;
            let refused = next.attach(&lab.ws, true).await;
            let is_refused = matches!(refused, SpaceIpcResponse::Error { .. });
            assert!(is_refused, "{key} {how:?}: {refused:?}");
            let lease = lab.stored_lease().await.unwrap();
            assert_eq!((lease.root_snapshot, lease.holder), (snapshot, None));
            assert!(!next.holds().await);
            next.line.clear();
            lab.restore(&backup).await;
            next.stop().await;
        }
    }

    let next = lab.contributor().await;
    next.hold(true).await;
    assert_eq!(next.read("agent-1/file.bin").await, Some(content(1)));
    next.write("agent-1/file.bin", &content(2)).await;
    next.flush().await.unwrap();
    assert_eq!(
        lab.committed_files().await,
        Ok(files(&[("file.bin", &content(2))]))
    );
    assert_eq!(lab.contributed().await, Ok(linked(&all)));
    next.stop().await;
    host.start().await;
    host.stop().await;
}

/// A collection deletes nothing while any object of a snapshot that a lease names cannot be read,
/// and the check of the bucket names that lease.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_collection_stops_at_every_damaged_part() {
    let (lab, host, all) = two_parts(0xA4).await;
    lab.clock.advance(2 * DAY);
    let backup = lab.backup().await;
    for key in lab.objects().await {
        for how in DAMAGES {
            let line = lab.line();
            damage(&lab, &line, &key, how).await;
            let stopped = lab.gc_over(&line, false).await.unwrap_err();
            assert_eq!(line.count(Op::Delete, "snapshots/"), 0, "{stopped}");
            assert_eq!(line.count(Op::Delete, "packlets/"), 0, "{stopped}");
            if how != Damage::Unanswered {
                let is_named = matches!(stopped, SpaceError::GcStopped { .. });
                assert!(is_named, "{key} {how:?}: {stopped}");
                assert!(stopped.to_string().contains(&key), "{key}: {stopped}");
                let failures = lab.recover_check().await;
                let expected = (lab.lease_key(&lab.ws), RecordFailureReason::Incomplete);
                assert_eq!(failures, [expected], "{key} {how:?}");
            }
            lab.restore(&backup).await;
        }
    }
    assert_eq!(lab.recover_check().await, []);
    lab.gc().await.unwrap();
    assert_eq!(lab.contributed().await, Ok(linked(&all)));
    host.stop().await;
}

/// The parts of a snapshot are kept for as long as one that names them may be committed: each
/// collection runs before another request of a flush, after everything stored earlier has reached
/// the retention age.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_collection_beside_a_flush_keeps_the_parts_that_both_snapshots_have() {
    let (lab, host, mut all) = two_parts(0xA5).await;
    let mut parts_kept = 0;
    for round in 0.. {
        lab.clock.advance(DAY);
        let had: BTreeSet<_> = lab.top().await.header.parts.into_iter().collect();
        let collecting = Arc::clone(&lab);
        host.line.before_each(move |request| {
            let lab = Arc::clone(&collecting);
            async move {
                if request.number == round {
                    // What the flush has uploaded is older than the collection.
                    lab.clock.advance(100);
                    lab.gc().await.unwrap();
                } else if request.number > round {
                    // Not even for a moment does the lease name something incomplete.
                    let checked = lab.check_committed().await;
                    assert_eq!(checked, Ok(()), "gc before request {round}: {request:?}");
                }
                Act::Go
            }
        });
        // Every other round stores a new part, so that small ones are also put together.
        let more = 1 + ARTIFACTS_OF_A_PART * (round as u64 % 2);
        let more = small(1_000 + 100 * round as u64..1_000 + 100 * round as u64 + more);
        host.put_all(&more).await;
        host.write("agent-1/file.bin", &content(5_000 + round as u64))
            .await;
        host.flush().await.unwrap();
        let requests = host.line.requests().len();
        host.line.clear();
        all.extend(more);
        assert_eq!(lab.contributed().await, Ok(linked(&all)), "round {round}");
        let has: BTreeSet<_> = lab.top().await.header.parts.into_iter().collect();
        parts_kept += had.intersection(&has).count();
        if round >= requests {
            assert!(round > 10, "{round}");
            break;
        }
    }
    assert!(parts_kept > 20, "{parts_kept}");
    host.stop().await;
}

/// A lease that arrived too late is refused, and a collection has deleted what its snapshot has.
/// The next flush cannot name any of these parts, but stores them again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parts_of_a_refused_lease_are_stored_again() {
    let (lab, host, mut all) = two_parts(0xA6).await;
    let more = small(500..500 + ARTIFACTS_OF_A_PART);
    host.put_all(&more).await;
    all.extend(more);
    let (collecting, sent) = (Arc::clone(&lab), Arc::new(AtomicU32::new(0)));
    host.line.before_each(move |request| {
        let is_lease = request.is(Op::Put, "leases/");
        let earlier = sent.fetch_add(u32::from(is_lease), Ordering::SeqCst);
        let lab = Arc::clone(&collecting);
        async move {
            if earlier > 0 {
                return Act::Fail;
            }
            if is_lease {
                lab.clock.advance(FLUSH_COMMIT_SECONDS_MAX + 2 * DAY);
                assert!(lab.gc().await.unwrap().deleted > 0);
            }
            Act::Go
        }
    });
    host.flush().await.unwrap_err();
    host.line.clear();
    assert!(lab.contributed().await.is_err());
    assert!(!lab.lease_is_in_time().await);

    host.flush().await.unwrap();
    assert_eq!(lab.recover_check().await, []);
    assert_eq!(lab.contributed().await, Ok(linked(&all)));
    lab.clock.advance(2 * DAY);
    lab.gc().await.unwrap();
    assert_eq!(lab.contributed().await, Ok(linked(&all)));
    assert_eq!(
        lab.committed_files().await,
        Ok(files(&[("file.bin", &content(1))]))
    );
    host.stop().await;
}

/// A repair tells how many parts are lost, and stores what is left in new objects.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repair_leaves_out_lost_parts_and_says_so() {
    let (lab, mut host, all) = two_parts(0xA7).await;
    host.crash_and_lose_the_store().await;
    lab.clock.advance(1);
    let header = lab.top().await.header;
    let (disk, keys, chunks) = (lab.disk.as_ref(), lab.seen(), lab.chunks().await);
    let mut parts = Vec::new();
    for digest in &header.parts {
        let part = listing_of(disk, &keys, digest).await.unwrap();
        let files = read_files(&part, &part.header.root_tree, &chunks).unwrap();
        assert_eq!(files.len() as u64, ARTIFACTS_OF_A_PART);
        parts.push((s3_keys::snapshot(digest), files));
    }
    parts.sort_by(|(_, a), (_, b)| a.keys().cmp(b.keys()));
    let (second, (newer, lost)) = (parts.remove(0).0, parts.remove(0));
    lab.delete(&newer).await;

    // The first snapshot has only the older part, and is complete.
    let plan = lab.plan(Options::default()).await;
    assert_eq!(plan.source, PlanSource::Other);
    let others = lab.keys("snapshots/").await.into_iter();
    let named = lab.objects().await;
    for other in others.filter(|other| !named.contains(other)) {
        lab.delete(&other).await;
    }
    let plan = lab.plan(Options::default()).await;
    assert_eq!(plan.source, PlanSource::None);
    assert_eq!((plan.lost_parts, plan.lost_files_total), (1, 0));

    // What was agreed to is not what has happened if one more is lost.
    let options = Options {
        accept_loss: true,
        ..Options::default()
    };
    let plan = lab.plan(options).await;
    let bytes = lab.disk.get(&second).await.unwrap().unwrap().bytes;
    lab.delete(&second).await;
    let changed = lab.ask(options, Some(plan.confirmed())).await.unwrap_err();
    assert!(changed.to_string().contains("what is lost"), "{changed}");
    let any = PutCondition::Unconditional;
    lab.disk.put(&second, bytes, any).await.unwrap();
    lab.clock.advance(1);

    into_recovered(lab.repair(options).await.unwrap());
    let mut left = linked(&all);
    left.retain(|path, _| !lost.contains_key(path));
    assert_eq!(lab.contributed().await, Ok(left));
    assert_eq!(
        lab.committed_files().await,
        Ok(files(&[("file.bin", &content(1))]))
    );
    assert_eq!(lab.recover_check().await, []);
    host.stop().await;
}

/// Without the list of the files, nothing tells what the workspace had. A repair then uses another
/// snapshot, or leaves the workspace empty if the user agrees.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_snapshot_without_the_list_of_its_files_is_not_restored() {
    let (lab, mut host, _) = two_parts(0xA8).await;
    host.crash_and_lose_the_store().await;
    lab.clock.advance(1);
    let named = lab.objects().await;
    for other in lab.keys("snapshots/").await {
        if !named.contains(&other) {
            lab.delete(&other).await;
        }
    }
    let files_part = lab.top().await.header.files_part.unwrap();
    lab.delete(&s3_keys::snapshot(&files_part)).await;
    let plan = lab.plan(Options::default()).await;
    assert_eq!((plan.source, plan.base_snapshot), (PlanSource::None, None));
    let options = Options {
        accept_loss: true,
        ..Options::default()
    };
    assert_eq!(lab.plan(options).await.source, PlanSource::Empty);
    host.stop().await;
}
