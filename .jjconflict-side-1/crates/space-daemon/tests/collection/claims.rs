//! Files in `shared/claims/`, which the bucket decides about. Every host here has a line of its
//! own to the bucket, and looks at the claims of others only when a test says so.

use super::{access::Machine, *};
use space_core::{
    authority::CLAIM_AAD,
    limits::{
        CLAIMS_PER_WORKSPACE_MAX, CLAIM_RETENTION_SECONDS, CLAIM_REUSE_LOCK_SECONDS,
        CLAIM_TIMEOUT_SECONDS, GIT_LOCK_TTL_SECONDS, SHARED_POLL_SECONDS,
    },
    model::{ClaimName, ClaimRecord, ClaimState},
};
use space_daemon::limits::CLAIM_REPEAT_LIMIT;
use space_nfs::proto::NfsStat3;
use std::{
    sync::atomic::{AtomicU64, Ordering},
    task::Poll,
};
use tokio::{
    sync::Semaphore,
    time::{timeout, Instant},
};

mod races;

const CLAIMS: &str = "refs/claims/";

type Outcome<T> = std::result::Result<T, NfsStat3>;

/// Verifier of an exclusive `CREATE`. Each call gives another one.
fn verifier() -> [u8; 8] {
    static LAST: AtomicU64 = AtomicU64::new(0);
    LAST.fetch_add(1, Ordering::Relaxed).to_be_bytes()
}

fn claim_key(lab: &Lab, name: &str) -> String {
    s3_keys::claim(&lab.auth.keys, &ClaimName::new(name).unwrap())
}

/// The record at the key of `name`, whether or not it counts.
async fn record(lab: &Lab, name: &str) -> Option<ClaimRecord> {
    let key = claim_key(lab, name);
    let stored = lab.disk.get(&key).await.unwrap()?;
    open_record(&lab.seen(), &key, CLAIM_AAD, &stored.bytes).ok()
}

async fn state(lab: &Lab, name: &str) -> Option<ClaimState> {
    record(lab, name).await.map(|record| record.state)
}

async fn vfs(host: &Host) -> Arc<SpaceVfs> {
    host.daemon().daemon().vfs().await.unwrap()
}

fn claims_dir(vfs: &SpaceVfs) -> u64 {
    let shared = vfs.lookup_rel_path("shared").unwrap().unwrap();
    vfs.lookup(shared, "claims").unwrap().0
}

async fn create_as(host: &Host, name: &str, how: CreateHow3) -> Outcome<u64> {
    let vfs = vfs(host).await;
    let dir = claims_dir(&vfs);
    let created = vfs.create(dir, name, how).await;
    created.map(|made| made.ino).map_err(|(stat, _)| stat)
}

/// Claim `name` as `open` with `O_CREAT | O_EXCL` does.
pub(super) async fn claim(host: &Host, name: &str) -> Outcome<u64> {
    create_as(host, name, CreateHow3::Exclusive(verifier())).await
}

pub(super) async fn release(host: &Host, name: &str) -> Outcome<()> {
    let vfs = vfs(host).await;
    let dir = claims_dir(&vfs);
    let removed = vfs.remove(dir, name).await;
    removed.map(drop).map_err(|(stat, _)| stat)
}

async fn write(host: &Host, file: u64, bytes: &[u8]) -> Outcome<()> {
    let written = vfs(host).await.write(file, 0, bytes).await;
    written.map(drop).map_err(|(stat, _)| stat)
}

/// Content of a claim as `host` shows it.
async fn shown(host: &Host, name: &str) -> Option<Vec<u8>> {
    let vfs = vfs(host).await;
    let (file, attr, _) = vfs.lookup(claims_dir(&vfs), name).ok()?;
    let read = vfs.read(file, 0, 1 << 20).await.ok()?;
    assert!(read.eof && read.data.len() as u64 == attr.size);
    Some(read.data)
}

/// Names in `shared/claims/` as `host` shows them.
pub(super) async fn listed(host: &Host) -> Vec<String> {
    let vfs = vfs(host).await;
    let listed = vfs.readdir(claims_dir(&vfs), 0).unwrap();
    let names = listed.entries.into_iter().map(|entry| entry.name);
    let mut names: Vec<String> = names.filter(|name| !name.starts_with('.')).collect();
    names.sort_unstable();
    names
}

pub(super) async fn look(host: &Host) {
    Box::pin(host.daemon().daemon().poll_claims()).await;
}

/// Attach the Space on `host` with a grant for `workspaces` that ends after `seconds`.
pub(super) async fn grant(host: &Host, workspaces: &[&str], seconds: u64) {
    let attached = try_grant(host, workspaces, seconds).await;
    assert_eq!(attached, SpaceIpcResponse::Ok);
}

pub(super) async fn try_grant(host: &Host, workspaces: &[&str], seconds: u64) -> SpaceIpcResponse {
    let ipc_version = IPC_VERSION_V1;
    let enroll = host.ipc(SpaceIpcRequest::EnrollInfo { ipc_version }).await;
    let now = host.lab.clock.now_unix();
    let workspaces = workspaces.iter();
    let workspaces = workspaces.map(|ws| WorkspaceName::new(*ws).unwrap());
    let (auth, role) = (&host.lab.auth, GrantRole::Writer);
    let until = now + seconds;
    let attach = build_custom_attach_request(auth, &enroll, role, workspaces.collect(), now, until);
    host.ipc(attach).await
}

async fn limited_host(lab: &Arc<Lab>, workspaces: &[&str], seconds: u64) -> Host {
    let mut host = lab.idle_host().await;
    host.spawn();
    grant(&host, workspaces, seconds).await;
    host
}

async fn stop_all(hosts: impl IntoIterator<Item = Host>) {
    for host in hosts {
        host.stop().await;
    }
}

/// Await every one of `claims` side by side.
pub(super) async fn all_at_once<F: Future>(claims: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    let mut open: Vec<_> = claims
        .into_iter()
        .map(|claim| Some(Box::pin(claim)))
        .collect();
    let mut done: Vec<_> = open.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        for (claim, outcome) in open.iter_mut().zip(&mut done) {
            if let Some(Poll::Ready(ended)) = claim.as_mut().map(|it| it.as_mut().poll(cx)) {
                *outcome = Some(ended);
                *claim = None;
            }
        }
        if open.iter().any(Option::is_some) {
            return Poll::Pending;
        }
        Poll::Ready(())
    })
    .await;
    done.into_iter().map(Option::unwrap).collect()
}

/// Two programs on each of `hosts` ask for the same name at once. Returns the file of the one that gets it.
async fn contend(hosts: &[Host], name: &str) -> (usize, u64) {
    let claims = hosts.iter().map(|host| async {
        let pair = tokio::join!(claim(host, name), claim(host, name));
        [pair.0, pair.1]
    });
    let outcomes = all_at_once(claims).await;
    let mut won = Vec::new();
    for (number, outcome) in outcomes.into_iter().enumerate() {
        for outcome in outcome {
            match outcome {
                Ok(file) => won.push((number, file)),
                Err(stat) => assert_eq!(stat, NfsStat3::Exist),
            }
        }
    }
    assert_eq!(won.len(), 1, "{name} was claimed by {won:?}");
    won[0]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_of_many_claimants_gets_a_name_each_time() {
    let lab = Lab::new(0x10).await;
    let mut hosts = Vec::new();
    for _ in 0..5 {
        hosts.push(lab.host().await);
    }
    for round in 0..20_u32 {
        // Every second round asks for a name that was released before.
        let name = format!("task-{}", round / 2);
        let (winner, file) = contend(&hosts, &name).await;
        let host = &hosts[winner];
        write(host, file, name.as_bytes()).await.unwrap();
        for other in &hosts {
            look(other).await;
            assert_eq!(shown(other, &name).await.unwrap(), name.as_bytes());
        }
        release(host, &name).await.unwrap();
        assert_eq!(shown(host, &name).await, None);
        assert_eq!(state(&lab, &name).await, Some(ClaimState::Released));
        assert_eq!(write(host, file, b"late").await, Err(NfsStat3::Stale));
    }
    assert_eq!(lab.keys(CLAIMS).await.len(), 10);
    // A release is seen everywhere, although nobody asked for the name again.
    look(&hosts[0]).await;
    assert_eq!(listed(&hosts[0]).await, Vec::<String>::new());
    stop_all(hosts).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repeated_creation_gets_the_file_of_the_first() {
    let lab = Lab::new(0x11).await;
    let host = lab.host().await;
    let how = CreateHow3::Exclusive(verifier());
    let file = create_as(&host, "task", how).await.unwrap();
    host.line.clear();
    assert_eq!(create_as(&host, "task", how).await, Ok(file));
    write(&host, file, b"mine").await.unwrap();
    assert_eq!(create_as(&host, "task", how).await, Ok(file));
    assert_eq!(host.line.count(Op::Put, CLAIMS), 1);
    // Another program has another verifier.
    assert_eq!(claim(&host, "task").await, Err(NfsStat3::Exist));
    let guarded = CreateHow3::Guarded(SAttr3::default());
    assert_eq!(
        create_as(&host, "task", guarded).await,
        Err(NfsStat3::Exist)
    );
    // Without `O_EXCL` the file is opened, and `O_TRUNC` empties it.
    let any = CreateHow3::Unchecked(SAttr3::default());
    assert_eq!(create_as(&host, "task", any).await, Ok(file));
    assert_eq!(shown(&host, "task").await.unwrap(), b"mine");
    let emptied = CreateHow3::Unchecked(SAttr3 {
        size: Some(0),
        ..SAttr3::default()
    });
    assert_eq!(create_as(&host, "task", emptied).await, Ok(file));
    assert_eq!(shown(&host, "task").await.unwrap(), b"");
    release(&host, "task").await.unwrap();
    let again = create_as(&host, "task", how).await.unwrap();
    assert_ne!(again, file);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_caller_that_has_gone_finds_what_became_of_its_request() {
    let lab = Lab::new(0x12).await;
    let host = lab.host().await;
    let slow_puts = |request: Request| async move {
        if request.is(Op::Put, CLAIMS) {
            Act::AnswerAfter(1)
        } else {
            Act::Go
        }
    };
    let exclusive = CreateHow3::Exclusive(verifier());
    let guarded = CreateHow3::Guarded(SAttr3::default());
    let soon = Duration::from_millis(300);
    for (name, how) in [("exclusive", exclusive), ("guarded", guarded)] {
        host.line.before_each(slow_puts);
        // The connection to the client is cut.
        assert!(timeout(soon, create_as(&host, name, how)).await.is_err());
        // The client repeats the request while the first one is still going on.
        create_as(&host, name, how).await.unwrap();
        assert_eq!(host.line.count(Op::Put, CLAIMS), 1, "{name}");
        assert_eq!(state(&lab, name).await, Some(ClaimState::Held));

        assert!(timeout(soon, release(&host, name)).await.is_err());
        release(&host, name).await.unwrap();
        assert_eq!(host.line.count(Op::Put, CLAIMS), 2, "{name}");
        assert_eq!(state(&lab, name).await, Some(ClaimState::Released));
        // It is answered now, so this is another request.
        assert_eq!(release(&host, name).await, Err(NfsStat3::NoEnt));
        host.line.clear();
        create_as(&host, name, guarded).await.unwrap();
        let taken = create_as(&host, name, guarded).await;
        assert_eq!(taken, Err(NfsStat3::Exist));
    }
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_whose_creator_has_gone_for_good_is_released() {
    let lab = Lab::new(0x20).await;
    let host = lab.host().await;
    claim(&host, "answered").await.unwrap();
    host.line.before_each(|request| async move {
        if request.is(Op::Put, CLAIMS) {
            Act::AnswerAfter(1)
        } else {
            Act::Go
        }
    });
    let soon = Duration::from_millis(300);
    assert!(timeout(soon, claim(&host, "task")).await.is_err());
    // Another program waits for its turn, so the creation has ended after this.
    assert_eq!(claim(&host, "task").await, Err(NfsStat3::Exist));
    host.line.clear();
    lab.clock.advance(CLAIM_REPEAT_LIMIT.as_secs() - 1);
    look(&host).await;
    assert_eq!(listed(&host).await, ["answered", "task"]);
    lab.clock.advance(1);
    look(&host).await;
    assert_eq!(listed(&host).await, ["answered"]);
    assert_eq!(state(&lab, "task").await, Some(ClaimState::Released));
    // No program has asked for that, so none is told that it succeeded.
    assert_eq!(release(&host, "task").await, Err(NfsStat3::NoEnt));
    host.stop().await;
}

/// Claim, change and release a name while `act` happens to request `number` of each step.
/// Returns whether there were as many.
async fn go_through(host: &Host, name: &str, act: Act, number: usize) -> bool {
    let mut was_reached = false;
    let mut disturb = || {
        was_reached |= host.line.requests().len() > number;
        host.line.before_each(move |request| async move {
            if request.number == number {
                act
            } else {
                Act::Go
            }
        });
    };
    let case = format!("{act:?} at request {number}");
    disturb();
    let file = claim(host, name).await.expect(&case);
    disturb();
    write(host, file, case.as_bytes()).await.expect(&case);
    assert_eq!(shown(host, name).await.unwrap(), case.as_bytes());
    disturb();
    release(host, name).await.expect(&case);
    disturb();
    host.line.clear();
    assert_eq!(state(&host.lab, name).await, Some(ClaimState::Released));
    was_reached
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_request_that_fails_at_any_step_changes_no_outcome() {
    let lab = Lab::new(0x13).await;
    let (host, other) = (lab.host().await, lab.host().await);
    host.line.clear();
    for act in [Act::Fail, Act::LoseAnswer, Act::RefuseRepetition] {
        let mut number = 0;
        while go_through(&host, "task", act, number).await {
            number += 1;
            look(&other).await;
            assert_eq!(shown(&other, "task").await, None);
        }
        assert!(number >= 2, "{act:?} was tried {number} times");
    }
    // None of them is left to be undone later.
    claim(&other, "task").await.unwrap();
    look(&host).await;
    assert_eq!(state(&lab, "task").await, Some(ClaimState::Held));
    stop_all([host, other]).await;
}

/// Lose the answers about `refs/claims/` from now on, or the requests as well.
fn cut_claims(host: &Host, are_stored: bool) {
    host.line.before_each(move |request| async move {
        match request.op {
            Op::Put if request.key.starts_with(CLAIMS) && are_stored => Act::LoseAnswer,
            _ if request.key.starts_with(CLAIMS) => Act::Fail,
            _ => Act::Go,
        }
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_creation_that_fails_leaves_no_claim_behind() {
    let lab = Lab::new(0x14).await;
    let (mut host, other) = (lab.host().await, lab.host().await);
    let (stored, unsent) = (lab.host().await, lab.host().await);
    // Without an edit that is not flushed, the teardown would delete the local store.
    host.hold(false).await;
    host.write("agent-1/file", b"edit").await;
    cut_claims(&host, true);
    cut_claims(&stored, true);
    cut_claims(&unsent, false);
    let begun = Instant::now();
    let failed = tokio::join!(
        claim(&host, "restarted"),
        claim(&stored, "stored"),
        claim(&unsent, "unsent"),
    );
    assert!(begun.elapsed() >= Duration::from_secs(CLAIM_TIMEOUT_SECONDS));
    let io = Err(NfsStat3::Io);
    assert_eq!(failed, (io, io, io));
    for name in ["restarted", "stored"] {
        assert_eq!(state(&lab, name).await, Some(ClaimState::Held));
        assert_eq!(claim(&other, name).await, Err(NfsStat3::Exist));
    }
    assert_eq!(state(&lab, "unsent").await, None);

    // As soon as the store can be reached, with or without a crash in between.
    host.crash().await;
    host.start().await;
    for host in [&stored, &unsent] {
        host.line.clear();
        look(host).await;
    }
    for name in ["restarted", "stored", "unsent"] {
        // One that has not arrived cannot do so any more either.
        assert_eq!(state(&lab, name).await, Some(ClaimState::Released));
        claim(&other, name).await.unwrap();
    }
    // That is not undone.
    for host in [&host, &stored, &unsent] {
        look(host).await;
    }
    for name in ["restarted", "stored", "unsent"] {
        assert_eq!(state(&lab, name).await, Some(ClaimState::Held));
    }
    stop_all([host, other, stored, unsent]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unmount_undoes_a_creation_that_has_failed() {
    let lab = Lab::new(0x15).await;
    let host = lab.host().await;
    cut_claims(&host, true);
    assert_eq!(claim(&host, "task").await, Err(NfsStat3::Io));
    host.line.clear();
    let ended = host.unmount().await;
    assert!(matches!(ended, SpaceIpcResponse::Unmounted { .. }));
    assert_eq!(state(&lab, "task").await, Some(ClaimState::Released));
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_in_the_directory_changes_while_the_store_cannot_be_reached() {
    let lab = Lab::new(0x16).await;
    let host = lab.host().await;
    let file = claim(&host, "held").await.unwrap();
    write(&host, file, b"mine").await.unwrap();
    host.line.before_each(|_| async { Act::Fail });
    assert!(!host.poll().await);
    host.line.before_each(|_| async { Act::Fail });
    let begun = Instant::now();
    assert_eq!(claim(&host, "new").await, Err(NfsStat3::Io));
    assert_eq!(write(&host, file, b"other").await, Err(NfsStat3::Io));
    assert_eq!(release(&host, "held").await, Err(NfsStat3::Io));
    assert!(begun.elapsed() < Duration::from_secs(CLAIM_TIMEOUT_SECONDS));
    assert_eq!(host.line.requests(), vec![]);
    assert_eq!(shown(&host, "held").await.unwrap(), b"mine");
    host.line.clear();
    assert!(host.poll().await);
    claim(&host, "new").await.unwrap();
    release(&host, "held").await.unwrap();
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_lapses_with_its_grant_and_goes_on_with_a_new_one() {
    let lab = Lab::new(0x17).await;
    let host = limited_host(&lab, &[], HOUR).await;
    let other = lab.host().await;
    let file = claim(&host, "kept").await.unwrap();
    write(&host, file, b"mine").await.unwrap();
    lab.clock.advance(HOUR / 2);
    grant(&host, &[], HOUR).await;
    look(&host).await;
    // The new grant ends half an hour after the old one.
    let expires_at = record(&lab, "kept").await.unwrap().grant.expires_at;
    assert_eq!(expires_at, lab.clock.now_unix() + HOUR);
    assert_eq!(shown(&host, "kept").await.unwrap(), b"mine");
    write(&host, file, b"still mine").await.unwrap();

    lab.clock.advance(HOUR - 1);
    look(&other).await;
    assert!(other.poll().await);
    assert_eq!(claim(&other, "kept").await, Err(NfsStat3::Exist));
    assert_eq!(shown(&other, "kept").await.unwrap(), b"still mine");
    lab.clock.advance(1);
    assert!(other.poll().await);
    // It is gone before anyone asks for it, and no request was needed for that.
    assert_eq!(listed(&other).await, Vec::<String>::new());
    let file = claim(&other, "kept").await.unwrap();
    write(&other, file, b"theirs").await.unwrap();

    // Its former holder does not take it back.
    grant(&host, &[], HOUR).await;
    look(&host).await;
    assert_eq!(shown(&host, "kept").await.unwrap(), b"theirs");
    assert_eq!(claim(&host, "kept").await, Err(NfsStat3::Exist));
    stop_all([host, other]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_ends_when_its_host_is_revoked() {
    let lab = Lab::new(0x18).await;
    let (host, other) = (lab.host().await, lab.host().await);
    claim(&host, "task").await.unwrap();
    look(&other).await;
    assert_eq!(listed(&other).await, ["task"]);
    // Taken now, because the host may find out by itself, and suspend the Space, at any time.
    let open = vfs(&host).await;
    let dir = claims_dir(&open);
    lab.clock.advance(1);
    let mut machine = Machine::new(&lab);
    machine.revoke(&host).await;
    // The other host has not read the new record yet, and finds that out while it claims.
    claim(&other, "task").await.unwrap();
    assert_eq!(listed(&other).await, ["task"]);
    let holder = record(&lab, "task").await.unwrap().author_endpoint;
    assert_eq!(holder, other.endpoint());
    let late = open.create(dir, "late", CreateHow3::Exclusive(verifier()));
    let late = late.await.map(drop).map_err(|(stat, _)| stat);
    assert_eq!(late, Err(NfsStat3::Acces));
    stop_all([host, other]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_that_the_end_of_the_grant_cuts_off_is_refused_as_such() {
    let lab = Lab::new(0x1a).await;
    let host = lab.host().await;
    let open = vfs(&host).await;
    let dir = claims_dir(&open);
    let mut machine = Machine::new(&lab);
    machine.revoke(&host).await;
    // The request finds out about the revocation, and the Space is suspended before it goes on.
    let suspended = async {
        while host.daemon().daemon().vfs().await.is_some() {
            host.daemon().daemon().evict_ended_grant_if_needed().await;
            tokio::task::yield_now().await;
        }
    };
    let create = |name| open.create(dir, name, CreateHow3::Exclusive(verifier()));
    let (cut_off, ()) = tokio::join!(create("late"), suspended);
    assert_eq!(
        cut_off.map(drop).map_err(|(stat, _)| stat),
        Err(NfsStat3::Acces)
    );
    let later = create("later").await;
    assert_eq!(
        later.map(drop).map_err(|(stat, _)| stat),
        Err(NfsStat3::Acces)
    );
    assert!(record(&lab, "late").await.is_none());
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_is_read_after_a_rotation_and_never_taken_for_damage() {
    let lab = Lab::new(0x19).await;
    let (host, other) = (lab.host().await, lab.host().await);
    let before = claim(&host, "before").await.unwrap();
    let mut machine = Machine::new(&lab);
    // A peer names the new keys to the other host soon, which then reads the record. Hold that up.
    let gate = Arc::new(Semaphore::new(0));
    let closed = Arc::clone(&gate);
    other.line.before_each(move |request| {
        let gate = Arc::clone(&closed);
        async move {
            if request.op == Op::Access {
                drop(gate.acquire().await.unwrap());
            }
            Act::Go
        }
    });
    machine.rotate().await;
    // This one is sealed with keys that the other host does not have yet.
    claim(&host, "after").await.unwrap();
    look(&other).await;
    assert_eq!(listed(&other).await, ["before"]);
    gate.add_permits(1);
    // It waits for the keys before it says anything.
    assert_eq!(claim(&other, "after").await, Err(NfsStat3::Exist));
    look(&other).await;
    assert_eq!(listed(&other).await, ["after", "before"]);
    write(&host, before, b"mine").await.unwrap();
    stop_all([host, other]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_limited_writer_changes_only_claims_of_its_workspaces() {
    let lab = Lab::new(0x1A).await;
    let limited = limited_host(&lab, &["agent-2", "agent-3"], DAY).await;
    let unlimited = lab.host().await;
    unlimited.hold(false).await;
    claim(&unlimited, "theirs").await.unwrap();
    claim(&limited, "own").await.unwrap();
    let workspace = |record: Option<ClaimRecord>| record.unwrap().workspace.unwrap().to_string();
    assert_eq!(workspace(record(&lab, "theirs").await), "agent-1");
    assert_eq!(workspace(record(&lab, "own").await), "agent-2");
    look(&limited).await;
    look(&unlimited).await;

    let acces = Err(NfsStat3::Acces);
    let any = CreateHow3::Unchecked(SAttr3::default());
    let theirs = create_as(&limited, "theirs", any).await.unwrap();
    assert_eq!(write(&limited, theirs, b"x").await, acces);
    assert_eq!(release(&limited, "theirs").await, acces);
    let allowed = vfs(&limited).await.access(theirs, access3::ALL_RW);
    assert_eq!(allowed.unwrap().0, access3::ALL_READ);

    // A change by another host keeps the workspace.
    let own = create_as(&unlimited, "own", any).await.unwrap();
    write(&unlimited, own, b"checked").await.unwrap();
    assert_eq!(workspace(record(&lab, "own").await), "agent-2");
    look(&limited).await;
    assert_eq!(shown(&limited, "own").await.unwrap(), b"checked");
    release(&limited, "own").await.unwrap();
    claim(&limited, "own").await.unwrap();
    look(&unlimited).await;
    release(&unlimited, "own").await.unwrap();
    assert_eq!(state(&lab, "own").await, Some(ClaimState::Released));
    stop_all([limited, unlimited]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_is_no_claim_neither_shows_nor_holds_a_name() {
    let lab = Lab::new(0x1B).await;
    let (host, other) = (lab.host().await, lab.host().await);
    claim(&other, "real").await.unwrap();
    let real = lab.disk.get(&claim_key(&lab, "real")).await.unwrap();
    let any = PutCondition::Unconditional;
    for (name, bytes) in [
        ("noise", b"noise".to_vec()),
        ("large", vec![7; 1 << 20]),
        ("empty", vec![]),
        // A true claim of another name.
        ("copied", real.unwrap().bytes),
    ] {
        let key = claim_key(&lab, name);
        lab.disk.put(&key, bytes, any.clone()).await.unwrap();
    }
    look(&host).await;
    assert_eq!(listed(&host).await, ["real"]);
    for name in ["noise", "large", "empty", "copied"] {
        let file = claim(&host, name).await.unwrap();
        write(&host, file, name.as_bytes()).await.unwrap();
    }
    look(&other).await;
    let all = ["copied", "empty", "large", "noise", "real"];
    assert_eq!(listed(&other).await, all);
    // Someone deletes the object of a claim. Whoever holds it can go on.
    lab.disk.delete(&claim_key(&lab, "noise")).await.unwrap();
    look(&other).await;
    assert!(!listed(&other).await.contains(&"noise".to_owned()));
    claim(&other, "noise").await.unwrap();
    stop_all([host, other]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_has_no_more_than_its_number_of_claims_for_a_workspace() {
    let lab = Lab::new(0x1C).await;
    let (host, other) = (lab.host().await, lab.host().await);
    let names: Vec<String> = (0..=CLAIMS_PER_WORKSPACE_MAX)
        .map(|number| format!("task-{number}"))
        .collect();
    let claims = names.iter().map(|name| claim(&host, name));
    let outcomes = all_at_once(claims).await;
    let held = outcomes.iter().filter(|outcome| outcome.is_ok()).count();
    assert_eq!(held, CLAIMS_PER_WORKSPACE_MAX);
    let refused = outcomes.iter().position(Result::is_err).unwrap();
    assert_eq!(outcomes[refused], Err(NfsStat3::DQuot));
    assert_eq!(state(&lab, &names[refused]).await, None);
    let held = names[usize::from(refused == 0)].as_str();
    release(&host, held).await.unwrap();
    claim(&host, &names[refused]).await.unwrap();
    assert_eq!(claim(&host, "more").await, Err(NfsStat3::DQuot));
    // Another host, or the same one for another workspace, has claims of its own.
    claim(&other, held).await.unwrap();
    host.hold(false).await;
    claim(&host, "more").await.unwrap();
    stop_all([host, other]).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claim_over_an_old_record_outlasts_the_collection_that_runs_beside_it() {
    let lab = Lab::new(0x1D).await;
    let (host, collector) = (lab.host().await, lab.line());
    let mut number = 0;
    loop {
        assert_eq!(host.deliver_grant().await, SpaceIpcResponse::Ok);
        claim(&host, "task").await.unwrap();
        release(&host, "task").await.unwrap();
        lab.clock.advance(CLAIM_RETENTION_SECONDS);
        assert!(host.poll().await);
        let (begin, has_begun) = tokio::sync::oneshot::channel();
        let begin = Mutex::new(Some(begin));
        collector.before(number, move || async move {
            let _ = begin.lock().unwrap().take().unwrap().send(());
            // Time for the claim to be made now, unless the lock keeps it from that.
            tokio::time::sleep(Duration::from_millis(300)).await;
        });
        let claimed = async {
            if has_begun.await.is_err() {
                return None;
            }
            Some(claim(&host, "task").await)
        };
        let collected = async {
            let collected = lab.gc_over(&collector, false).await;
            collector.clear();
            collected
        };
        let (claimed, collected) = tokio::join!(claimed, collected);
        let Some(claimed) = claimed else {
            break;
        };
        // While one of them has the lock, the other waits or fails.
        assert!(claimed.is_ok() || collected.is_ok(), "request {number}");
        if claimed.is_ok() {
            assert_eq!(
                state(&lab, "task").await,
                Some(ClaimState::Held),
                "request {number}"
            );
            lab.clock.advance(GIT_LOCK_TTL_SECONDS);
            lab.gc_over(&lab.line(), false).await.unwrap();
            assert_eq!(state(&lab, "task").await, Some(ClaimState::Held));
            release(&host, "task").await.unwrap();
        }
        number += 1;
        lab.clock.advance(GIT_LOCK_TTL_SECONDS);
        assert!(host.poll().await);
    }
    assert!(number >= 10, "a collection makes {number} requests");
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_old_record_is_replaced_only_with_the_git_lock() {
    let lab = Lab::new(0x1E).await;
    let host = lab.host().await;
    let lock = s3_keys::git_lock();
    for (age, needs_lock) in [
        (CLAIM_REUSE_LOCK_SECONDS - 1, false),
        (CLAIM_REUSE_LOCK_SECONDS, true),
    ] {
        claim(&host, "task").await.unwrap();
        release(&host, "task").await.unwrap();
        lab.clock.advance(age);
        assert!(host.poll().await);
        host.line.clear();
        claim(&host, "task").await.unwrap();
        // It is taken and released.
        let expected = if needs_lock { 2 } else { 0 };
        assert_eq!(host.line.count(Op::Put, lock), expected, "{age}");
        release(&host, "task").await.unwrap();
    }
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claims_need_no_workspace_and_are_no_part_of_a_flush() {
    let lab = Lab::new(0x1F).await;
    let host = lab.host().await;
    claim(&host, "task").await.unwrap();
    assert_eq!(record(&lab, "task").await.unwrap().workspace, None);
    host.hold(false).await;
    host.write("agent-1/file", b"data").await;
    host.flush().await.unwrap();
    let expected = files(&[("file", b"data")]);
    assert_eq!(lab.committed_files().await, Ok(expected));
    // They are no edits that would keep the local store.
    let ended = host.unmount().await;
    let SpaceIpcResponse::Unmounted { store_retained, .. } = ended else {
        panic!("not unmounted: {ended:?}");
    };
    assert!(!store_retained);
    // The claim outlasts the mount.
    assert_eq!(state(&lab, "task").await, Some(ClaimState::Held));
    host.stop().await;
}
