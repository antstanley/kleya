//! Claims whose callers go away, come back or overlap, and requests that arrive when another
//! host has the name.

use super::*;
use std::sync::atomic::AtomicBool;
use tokio::sync::Notify;

const GUARDED: CreateHow3 = CreateHow3::Guarded(SAttr3 {
    mode: None,
    uid: None,
    gid: None,
    size: None,
    atime: None,
    mtime: None,
});
/// Longer than anything here takes, apart from an answer that a test holds back.
const SOON: Duration = Duration::from_millis(300);

/// Answer each `PUT` of a claim only after a second.
fn answer_puts_late(host: &Host) {
    host.line.before_each(|request| async move {
        if request.is(Op::Put, CLAIMS) {
            Act::AnswerAfter(1)
        } else {
            Act::Go
        }
    });
}

async fn holder(lab: &Lab, name: &str) -> Option<IrohEndpointId> {
    let record = record(lab, name).await?;
    (record.state == ClaimState::Held).then_some(record.author_endpoint)
}

/// Wait until the store has a record of `name` with `wanted`.
async fn comes_to(lab: &Lab, name: &str, wanted: ClaimState) {
    let stored = async {
        while state(lab, name).await != Some(wanted) {
            tokio::task::yield_now().await;
        }
    };
    let limit = Duration::from_secs(CLAIM_TIMEOUT_SECONDS);
    timeout(limit, stored).await.expect(name);
}

/// Let no `PUT` of a claim through until the returned [`Notify`] says so.
fn hold_puts(host: &Host) -> Arc<Notify> {
    let go_on = Arc::new(Notify::new());
    let held = Arc::clone(&go_on);
    host.line.before_each(move |request| {
        let held = Arc::clone(&held);
        async move {
            if request.is(Op::Put, CLAIMS) {
                held.notified().await;
            }
            Act::Go
        }
    });
    go_on
}

/// Poll `future` once, so that it begins, and not again until it is awaited.
async fn begin<F: Future + Unpin>(future: &mut F) {
    let first = std::future::poll_fn(|cx| Poll::Ready(Pin::new(&mut *future).poll(cx))).await;
    assert!(first.is_pending());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_second_program_never_gets_the_outcome_of_one_that_still_waits() {
    let lab = Lab::new(0x21).await;
    let host = lab.host().await;
    let go_on = hold_puts(&host);
    // The first program is about to be answered when the second one asks.
    let mut first = Box::pin(create_as(&host, "task", GUARDED));
    begin(&mut first).await;
    go_on.notify_one();
    comes_to(&lab, "task", ClaimState::Held).await;
    let second = create_as(&host, "task", GUARDED).await;
    first.await.unwrap();
    assert_eq!(second, Err(NfsStat3::Exist));

    let mut first = Box::pin(release(&host, "task"));
    begin(&mut first).await;
    go_on.notify_one();
    comes_to(&lab, "task", ClaimState::Released).await;
    let second = release(&host, "task").await;
    first.await.unwrap();
    assert_eq!(second, Err(NfsStat3::NoEnt));
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claim_that_is_asked_for_again_in_time_is_not_released() {
    let lab = Lab::new(0x22).await;
    let host = lab.host().await;
    let how = CreateHow3::Exclusive(verifier());
    for name in ["first", "second"] {
        answer_puts_late(&host);
        assert!(timeout(SOON, create_as(&host, name, how)).await.is_err());
        // Once this is refused, the creation has ended.
        assert_eq!(claim(&host, name).await, Err(NfsStat3::Exist));
    }
    host.line.clear();
    lab.clock.advance(CLAIM_REPEAT_LIMIT.as_secs());
    // While one of them is being released, the program that wants the other comes back.
    let (arrived, go_on) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
    let (is_there, released) = (Arc::clone(&arrived), Arc::clone(&go_on));
    host.line.before_each(move |request| {
        let (is_there, released) = (Arc::clone(&is_there), Arc::clone(&released));
        async move {
            if request.is(Op::Put, CLAIMS) {
                is_there.notify_one();
                released.notified().await;
            }
            Act::Go
        }
    });
    let come_back = async {
        arrived.notified().await;
        create_as(&host, "second", how).await.unwrap();
        host.line.clear();
        go_on.notify_one();
    };
    tokio::join!(look(&host), come_back);
    assert_eq!(state(&lab, "first").await, Some(ClaimState::Released));
    assert_eq!(state(&lab, "second").await, Some(ClaimState::Held));
    look(&host).await;
    assert_eq!(listed(&host).await, ["second"]);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_is_not_taken_because_its_end_was_estimated_too_early() {
    let lab = Lab::new(0x23).await;
    let host = limited_host(&lab, &[], HOUR).await;
    let other = lab.host().await;
    claim(&host, "task").await.unwrap();
    look(&other).await;
    // One answer of the store has a time that is far ahead.
    let now = lab.clock.now_unix();
    lab.clock.advance(HOUR);
    assert!(other.poll().await);
    assert_eq!(listed(&other).await, Vec::<String>::new());
    lab.clock.set(now);
    assert_eq!(claim(&other, "task").await, Err(NfsStat3::Exist));
    assert_eq!(listed(&other).await, ["task"]);
    assert_eq!(holder(&lab, "task").await, Some(host.endpoint()));

    // `O_CREAT` without `O_EXCL` opens it.
    lab.clock.advance(HOUR);
    assert!(other.poll().await);
    assert_eq!(listed(&other).await, Vec::<String>::new());
    lab.clock.set(now);
    let any = CreateHow3::Unchecked(SAttr3::default());
    create_as(&other, "task", any).await.unwrap();

    // Nor does it stay hidden if nobody asks for it.
    lab.clock.advance(HOUR);
    assert!(other.poll().await);
    assert_eq!(listed(&other).await, Vec::<String>::new());
    lab.clock.set(now);
    assert!(other.poll().await);
    look(&other).await;
    assert_eq!(listed(&other).await, ["task"]);
    stop_all([host, other]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removal_never_reaches_the_claim_that_another_host_made_meanwhile() {
    let lab = Lab::new(0x24).await;
    let (host, other) = (lab.host().await, Arc::new(lab.host().await));
    claim(&host, "task").await.unwrap();
    // The answer to the release is lost, and the other host is faster than the next attempt.
    let (next, was_lost) = (Arc::clone(&other), Arc::new(AtomicBool::new(false)));
    host.line.before_each(move |request| {
        let (next, was_lost) = (Arc::clone(&next), Arc::clone(&was_lost));
        let step: Step = Box::pin(async move {
            if request.is(Op::Put, CLAIMS) {
                was_lost.store(true, Ordering::SeqCst);
                return Act::LoseAnswer;
            }
            if was_lost.swap(false, Ordering::SeqCst) {
                look(&next).await;
                claim(&next, "task").await.unwrap();
            }
            Act::Go
        });
        step
    });
    // `NFS3ERR_STALE` would make the client look the name up, and remove what it finds.
    assert_eq!(release(&host, "task").await, Err(NfsStat3::NoEnt));
    host.line.clear();
    assert_eq!(holder(&lab, "task").await, Some(other.endpoint()));
    release(&other, "task").await.unwrap();

    // The connection ends during a removal, and the client repeats it on another one.
    claim(&host, "again").await.unwrap();
    answer_puts_late(&host);
    assert!(timeout(SOON, release(&host, "again")).await.is_err());
    look(&other).await;
    claim(&other, "again").await.unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    host.line.clear();
    look(&host).await;
    assert_eq!(listed(&host).await, ["again"]);
    release(&host, "again").await.unwrap();
    assert_eq!(holder(&lab, "again").await, Some(other.endpoint()));

    // Another host has released the claim and made its own, which this one has not seen. A
    // program that ignores `NFS3ERR_NOENT` would take the name for free.
    claim(&host, "taken").await.unwrap();
    look(&other).await;
    release(&other, "taken").await.unwrap();
    claim(&other, "taken").await.unwrap();
    assert_eq!(release(&host, "taken").await, Err(NfsStat3::Io));
    assert_eq!(holder(&lab, "taken").await, Some(other.endpoint()));
    host.stop().await;
    let other = Arc::into_inner(other).unwrap();
    other.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_over_an_old_record_counts_only_once_it_was_seen_under_the_git_lock() {
    let lab = Lab::new(0x25).await;
    let host = lab.host().await;
    claim(&host, "task").await.unwrap();
    release(&host, "task").await.unwrap();
    lab.clock.advance(CLAIM_REUSE_LOCK_SECONDS);
    assert!(host.poll().await);
    // Neither the answer to the creation nor what is read back at once arrives.
    let (step, clock) = (Arc::new(AtomicU64::new(0)), Arc::clone(&lab.clock));
    host.line.before_each(move |request| {
        let (step, clock) = (Arc::clone(&step), Arc::clone(&clock));
        async move {
            let is_put = request.is(Op::Put, CLAIMS);
            if is_put && step.swap(1, Ordering::SeqCst) == 0 {
                return Act::LoseAnswer;
            }
            let is_read = request.is(Op::Get, CLAIMS);
            if !is_read {
                return Act::Go;
            }
            match step.load(Ordering::SeqCst) {
                1 => {
                    step.store(2, Ordering::SeqCst);
                    Act::Fail
                }
                2 => {
                    step.store(3, Ordering::SeqCst);
                    // The released lock is free again in the next second.
                    clock.advance(1);
                    Act::Go
                }
                _ => Act::Go,
            }
        }
    });
    claim(&host, "task").await.unwrap();
    assert_eq!(host.line.count(Op::Put, CLAIMS), 1);
    // The last thing before the program is told.
    let mut requests = host.line.requests();
    requests.retain(|request| matches!(request.op, Op::Get | Op::Put));
    let last: Vec<bool> = requests[requests.len() - 3..]
        .iter()
        .map(|request| request.key == s3_keys::git_lock())
        .collect();
    assert_eq!(last, [true, false, true]);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unmount_leaves_no_claim_whose_program_has_gone() {
    let lab = Lab::new(0x26).await;
    for (seconds, name) in [(0, "going on"), (2, "ended")] {
        let host = lab.host().await;
        let name = name.replace(' ', "-");
        answer_puts_late(&host);
        assert!(timeout(SOON, claim(&host, &name)).await.is_err());
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        let ended = host.unmount().await;
        assert!(matches!(ended, SpaceIpcResponse::Unmounted { .. }));
        assert_eq!(state(&lab, &name).await, Some(ClaimState::Released));
        host.stop().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_store_that_hangs_holds_an_unmount_up_once_and_not_for_each_claim() {
    let lab = Lab::new(0x27).await;
    let host = lab.host().await;
    cut_claims(&host, true);
    let names = ["a", "b", "c", "d"];
    let failed = all_at_once(names.iter().map(|name| claim(&host, name))).await;
    assert_eq!(failed, [Err(NfsStat3::Io); 4]);
    host.line.before_each(|request| async move {
        if request.key.starts_with(CLAIMS) {
            std::future::pending::<()>().await;
        }
        Act::Go
    });
    let begun = Instant::now();
    let ended = host.unmount().await;
    assert!(matches!(ended, SpaceIpcResponse::Unmounted { .. }));
    assert!(begun.elapsed() < Duration::from_secs(2 * CLAIM_TIMEOUT_SECONDS));
    host.line.clear();
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_creation_with_a_size_is_one_change() {
    let lab = Lab::new(0x28).await;
    let host = lab.host().await;
    let sized = |size| SAttr3 {
        size: Some(size),
        ..SAttr3::default()
    };
    let guarded = CreateHow3::Guarded(sized(3));
    let file = create_as(&host, "task", guarded).await.unwrap();
    assert_eq!(host.line.count(Op::Put, CLAIMS), 1);
    assert_eq!(shown(&host, "task").await.unwrap(), [0; 3]);
    // One that is there already is cut off or filled up.
    let any = CreateHow3::Unchecked(sized(5));
    assert_eq!(create_as(&host, "task", any).await, Ok(file));
    assert_eq!(shown(&host, "task").await.unwrap(), [0; 5]);
    assert_eq!(host.line.count(Op::Put, CLAIMS), 2);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attached_space_shows_the_claims_of_others_from_the_beginning() {
    let lab = Lab::new(0x29).await;
    let host = lab.host().await;
    claim(&host, "task").await.unwrap();
    let mut other = lab.host().await;
    // Nobody has asked this daemon to look.
    assert_eq!(listed(&other).await, ["task"]);
    other.crash().await;
    release(&host, "task").await.unwrap();
    claim(&host, "next").await.unwrap();
    other.start().await;
    assert_eq!(listed(&other).await, ["next"]);
    stop_all([host, other]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_after_an_unmount_is_undecided_and_not_refused() {
    let lab = Lab::new(0x2A).await;
    let host = lab.host().await;
    let vfs = vfs(&host).await;
    let dir = claims_dir(&vfs);
    claim(&host, "task").await.unwrap();
    // Clients see from this time that the listing is new.
    let changed = vfs.getattr(dir).unwrap().mtime;
    assert_eq!(u64::from(changed.seconds), lab.clock.now_unix());
    // A claim is signed again only with a new grant.
    host.line.clear();
    look(&host).await;
    assert_eq!(host.line.count(Op::Put, CLAIMS), 0);
    let ended = host.unmount().await;
    assert!(matches!(ended, SpaceIpcResponse::Unmounted { .. }));
    // Without the access record, nothing says that the claims still count.
    assert_eq!(vfs.lookup(dir, "task").unwrap_err().0, NfsStat3::NoEnt);
    // The grant goes on, so `NFS3ERR_ACCES` would be wrong.
    let how = CreateHow3::Exclusive(verifier());
    let late = vfs.create(dir, "late", how).await;
    assert_eq!(late.unwrap_err().0, NfsStat3::Io);
    // Nor does the unmount release what a program has.
    assert_eq!(state(&lab, "task").await, Some(ClaimState::Held));
    host.stop().await;
}

/// Wait until `host` shows the claims `wanted`, for less than `SHARED_POLL_SECONDS`.
async fn comes_to_show(host: &Host, wanted: &[&str]) {
    let shown = async {
        while listed(host).await != wanted {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let limit = Duration::from_secs(SHARED_POLL_SECONDS / 2);
    timeout(limit, shown).await.expect("not looked at");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_looks_by_itself_with_a_new_grant_and_once_the_store_is_back() {
    let lab = Lab::new(0x2B).await;
    let other = lab.host().await;
    let mut host = lab.idle_host().await;
    host.beats_by_itself = true;
    host.start().await;
    comes_to_show(&host, &[]).await;
    claim(&other, "one").await.unwrap();
    grant(&host, &[], HOUR).await;
    comes_to_show(&host, &["one"]).await;

    host.line.before_each(|_| async { Act::Fail });
    assert!(!host.poll().await);
    claim(&other, "two").await.unwrap();
    host.line.clear();
    assert!(host.poll().await);
    comes_to_show(&host, &["one", "two"]).await;

    // A peer has stored something, whatever it is.
    claim(&other, "three").await.unwrap();
    host.daemon().daemon().content().announced().notify_one();
    comes_to_show(&host, &["one", "three", "two"]).await;
    stop_all([host, other]).await;
}
