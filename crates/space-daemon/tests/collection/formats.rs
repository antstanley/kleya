//! A Space that some hosts use with a newer Kleya than others. What is newer here is the daemon
//! whose [`Host::format`] is higher: it stores nothing else than the others, so every check below
//! is about the rule and not about what an old program cannot read.

use super::{
    claims::{all_at_once, claim, listed, look, release},
    names::Ask,
    recover_shared::Ask as Roots,
    *,
};
use space_core::{
    authority::PEER_PRESENCE_AAD,
    crypto::sign_space_format,
    model::{PeerPresence, SharedPublicationState, SharedPublicationStatus, SpaceFormat},
};
use space_daemon::{limits::DAEMON_REVISION, service::error_code};
use space_nfs::proto::NfsStat3;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The format that the newer hosts know.
const NEWER: u32 = SPACE_FORMAT + 1;
const COORD: SharedSlice = SharedSlice::Coord;
const BOTH: [SharedSlice; 2] = [SharedSlice::UnionCas, COORD];

fn format_of(lab: &Lab, format: u32) -> SpaceFormat {
    sign_space_format(&lab.auth.root, format).unwrap()
}

/// Do what `kleya` does before it gives a newer host a grant.
async fn raise(lab: &Lab, record: Option<u32>) -> Result<u32> {
    raise_over(lab, &lab.line(), lab.operator.path(), record).await
}

async fn raise_over(lab: &Lab, line: &Arc<Line>, state: &Path, record: Option<u32>) -> Result<u32> {
    let request = WorkerRequest::RaiseFormat {
        config: Box::new(lab.auth.config.clone()),
        subkeys: lab.subkeys(),
        record: record.map(|format| Box::new(format_of(lab, format))),
    };
    let store = Arc::clone(line) as Arc<dyn ObjectStore>;
    match Box::pin(execute_worker(request, Some(store), state)).await? {
        WorkerResponse::FormatState { format } => Ok(format),
        other => panic!("expected format-state, got {other:?}"),
    }
}

async fn put_record(lab: &Lab, format: u32) {
    let bytes = serde_json::to_vec(&format_of(lab, format)).unwrap();
    let any = PutCondition::Unconditional;
    let put = lab.disk.put(s3_keys::format_record(), bytes, any);
    put.await.unwrap();
}

/// Objects that hosts share, with their content and `ETag`.
async fn stored(lab: &Lab, prefix: &str) -> Vec<(String, String)> {
    let listed = lab.disk.list(prefix).await.unwrap();
    let mut found = Vec::new();
    for meta in listed {
        let object = lab.disk.get(&meta.key).await.unwrap().unwrap();
        found.push((meta.key, object.etag));
    }
    found
}

async fn newer_host(lab: &Arc<Lab>) -> Host {
    let mut host = lab.idle_host().await;
    host.format = NEWER;
    host.start().await;
    host
}

async fn stop_all(hosts: impl IntoIterator<Item = Host>) {
    for host in hosts {
        host.stop().await;
    }
}

impl Host {
    async fn shared(&self) -> SharedPublicationStatus {
        let ipc_version = IPC_VERSION_V1;
        match self.ipc(SpaceIpcRequest::Status { ipc_version }).await {
            SpaceIpcResponse::Status { durability, .. } => durability.unwrap().shared,
            other => panic!("expected a status, got {other:?}"),
        }
    }

    /// Look at the shared data once, whatever comes of it.
    async fn try_exchange(&self) -> Result<()> {
        Box::pin(self.daemon().daemon().publish_shared()).await
    }

    /// The message of a host that is outdated, which it has to be by now.
    async fn says_outdated(&self) -> String {
        let shared = self.shared().await;
        assert_eq!(shared.state, SharedPublicationState::Outdated, "{shared:?}");
        shared.last_error.unwrap()
    }

    async fn unmount_as(&self, offline: bool) -> SpaceIpcResponse {
        self.ipc(SpaceIpcRequest::Unmount {
            ipc_version: IPC_VERSION_V1,
            force: false,
            offline,
            discard: false,
        })
        .await
    }

    /// Start a daemon that knows `format` on the files of the last one, which has ended.
    async fn start_as(&mut self, format: u32) {
        self.format = format;
        self.start().await;
    }
}

#[track_caller]
fn invalid(answer: SpaceIpcResponse) -> String {
    match answer {
        SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Invalid,
            reason,
        } => reason,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// What the newer host does while the older one waits.
type Meanwhile = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Before request `number` of the older host, raise the format and do `newer`. Returns whether that
/// request was made.
fn interrupt(
    host: &Host,
    number: usize,
    newer: impl FnOnce() -> Meanwhile + Send + 'static,
) -> Arc<AtomicBool> {
    let is_reached = Arc::new(AtomicBool::new(false));
    let (reached, lab) = (Arc::clone(&is_reached), Arc::clone(&host.lab));
    host.line.before(number, move || async move {
        raise(&lab, Some(NEWER)).await.unwrap();
        newer().await;
        reached.store(true, Ordering::SeqCst);
    });
    is_reached
}

/// Objects as [`stored`] gives them.
type Objects = Vec<(String, String)>;

/// How one order of the requests of two hosts ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Order {
    /// The older host had no request with that number.
    None,
    /// It was first, or had nothing more to store.
    Harmless,
    Refused,
}

/// Run `round` for each request of the older host, some of them at once. Returns how many were
/// refused.
async fn in_every_order<F: Future<Output = Order>>(round: impl Fn(usize) -> F) -> usize {
    const AT_ONCE: usize = 10;
    let mut refused = 0;
    for first in (0..).step_by(AT_ONCE) {
        let orders = all_at_once((first..first + AT_ONCE).map(&round)).await;
        refused += orders.iter().filter(|it| **it == Order::Refused).count();
        if orders.contains(&Order::None) {
            break;
        }
    }
    refused
}

/// Two hosts with both roots, on which `older` and `newer` have then edited a file each.
async fn two_versions(seed: u8) -> (Arc<Lab>, Host, Host) {
    let lab = Lab::new(seed).await;
    let (older, newer) = (lab.host().await, newer_host(&lab).await);
    older.put("shared/file", b"of both").await;
    older.put("artifacts/file", b"of both").await;
    older.exchange().await;
    newer.exchange().await;
    for (host, name) in [(&older, "older"), (&newer, "newer")] {
        host.put(&format!("shared/{name}"), name.as_bytes()).await;
        let artifact = format!("artifacts/{name}");
        host.put(&artifact, name.as_bytes()).await;
    }
    (lab, older, newer)
}

/// Publish what `host` has, and note the roots afterwards.
fn publish_and_note(host: &Host) -> (Arc<Mutex<Objects>>, impl FnOnce() -> Meanwhile + Send) {
    let noted = Arc::new(Mutex::new(Objects::new()));
    let daemon = Arc::clone(host.daemon().daemon());
    let (lab, seen) = (Arc::clone(&host.lab), Arc::clone(&noted));
    let publish = move || -> Meanwhile {
        Box::pin(async move {
            Box::pin(daemon.publish_shared()).await.unwrap();
            let roots = stored(&lab, "roots/").await;
            *seen.lock().unwrap() = roots;
        })
    };
    (noted, publish)
}

/// In no order does an older host replace a root of a newer one. If it was first, the newer one has
/// merged with data of a format that it knows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_that_is_publishing_replaces_no_root_of_a_newer_one() {
    let refused = in_every_order(|number| async move {
        let (lab, older, newer) = two_versions(0x60).await;
        let (by_newer, publish) = publish_and_note(&newer);
        let is_reached = interrupt(&older, number, publish);
        let outcome = older.try_exchange().await;
        let mut turn = Order::None;
        if is_reached.load(Ordering::SeqCst) {
            assert_eq!(stored(&lab, "roots/").await, *by_newer.lock().unwrap());
            // From its next look on it says so, and still changes nothing.
            older.line.clear();
            assert!(older.try_exchange().await.is_err());
            older.says_outdated().await;
            assert_eq!(stored(&lab, "roots/").await, *by_newer.lock().unwrap());
            let own = older.content_at("shared/older").await;
            assert_eq!(own, Some(b"older".into()));
            turn = Order::Harmless;
        }
        if turn == Order::None {
            outcome.unwrap();
        } else if outcome.is_err() {
            turn = Order::Refused;
        }
        stop_all([older, newer]).await;
        turn
    });
    assert!(refused.await > BOTH.len());
}

/// The same for a change of names in `shared/`, which the store decides at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_change_of_names_replaces_no_root_of_a_newer_host() {
    let refused = in_every_order(|number| async move {
        let (lab, older, newer) = two_versions(0x61).await;
        let (by_newer, publish) = publish_and_note(&newer);
        let is_reached = interrupt(&older, number, publish);
        let outcome = older.rename_shared("shared/file", "shared/moved").await;
        let mut turn = Order::None;
        if is_reached.load(Ordering::SeqCst) {
            assert_eq!(stored(&lab, "roots/").await, *by_newer.lock().unwrap());
            // Now also what it could decide by the root that it has seen last.
            older.line.clear();
            let made = older.ask(Ask::MakeDir("shared/dir")).await;
            assert_eq!(made, Err(NfsStat3::RoFs));
            turn = Order::Harmless;
        }
        match outcome {
            Ok(()) => {}
            Err(stat) => {
                assert_eq!((stat, turn), (NfsStat3::RoFs, Order::Harmless));
                turn = Order::Refused;
            }
        }
        stop_all([older, newer]).await;
        turn
    });
    assert!(refused.await > 0);
}

/// The same for a claim, whose record another host may have stored in a later format.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_claim_is_not_written_over_one_of_a_newer_host() {
    let refused = in_every_order(|number| async move {
        let lab = Lab::new(0x62).await;
        let (older, newer) = (lab.host().await, newer_host(&lab).await);
        // Both know the name as released, so its key is there already.
        claim(&newer, "task").await.unwrap();
        release(&newer, "task").await.unwrap();
        for host in [&older, &newer] {
            look(host).await;
        }
        let newer = Arc::new(newer);
        let by_newer = Arc::new(Mutex::new(Objects::new()));
        let (host, seen) = (Arc::clone(&newer), Arc::clone(&by_newer));
        let is_reached = interrupt(&older, number, move || {
            Box::pin(async move {
                let _ = claim(&host, "task").await;
                let claims = stored(&host.lab, "refs/claims/").await;
                *seen.lock().unwrap() = claims;
            })
        });
        let outcome = claim(&older, "task").await;
        let mut turn = Order::None;
        if is_reached.load(Ordering::SeqCst) {
            let now = stored(&lab, "refs/claims/").await;
            assert_eq!(now, *by_newer.lock().unwrap(), "{number}");
            older.line.clear();
            let later = claim(&older, "other").await;
            assert_eq!(later, Err(NfsStat3::RoFs));
            turn = Order::Harmless;
        }
        match outcome {
            Ok(_) => {}
            Err(stat) => {
                assert!([NfsStat3::RoFs, NfsStat3::Exist].contains(&stat));
                assert_eq!(turn, Order::Harmless);
                turn = Order::Refused;
            }
        }
        older.stop().await;
        Arc::into_inner(newer).unwrap().stop().await;
        turn
    });
    assert!(refused.await > 0);
}

/// With a mark, the data and an unlimited grant, a host repairs roots that it refuses. What an
/// outdated one refuses is newer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_outdated_host_repairs_no_root_that_it_cannot_read() {
    for is_outdated in [false, true] {
        let lab = Lab::new(0x63).await;
        let host = lab.host().await;
        host.put("shared/file", b"file").await;
        host.put("artifacts/out", b"out").await;
        host.exchange().await;
        if is_outdated {
            raise(&lab, Some(NEWER)).await.unwrap();
        }
        let mut unreadable = Vec::new();
        for slice in BOTH {
            let any = PutCondition::Unconditional;
            let put = lab
                .disk
                .put(slice.root_key(), b"of a later format".into(), any);
            unreadable.push((slice.root_key().to_owned(), put.await.unwrap()));
        }
        unreadable.sort_unstable();
        lab.clock.advance(HOUR);
        let _ = host.try_exchange().await;
        let _ = host.try_exchange().await;
        let roots = stored(&lab, "roots/").await;
        assert_eq!(roots == unreadable, is_outdated, "{roots:?}");
        assert_eq!(host.content_at("shared/file").await, Some(b"file".into()));
        host.stop().await;
    }
}

/// Only what the others share waits. The rest of the host's work goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_outdated_host_goes_on_with_its_own_workspaces() {
    let lab = Lab::new(0x64).await;
    let (mut older, newer) = (lab.host().await, newer_host(&lab).await);
    older.hold(false).await;
    older.write("agent-1/file", b"one").await;
    older.put("shared/plan", b"base").await;
    older.exchange().await;
    newer.exchange().await;
    let mine = claim(&older, "mine").await.unwrap();
    let theirs = released_by(&newer).await;

    raise(&lab, Some(NEWER)).await.unwrap();
    newer.put("shared/plan", b"of the newer").await;
    newer.put("shared/later", b"later").await;
    newer.exchange().await;
    older.put("shared/plan", b"of the older").await;
    assert!(older.try_exchange().await.is_err());
    let message = older.says_outdated().await;
    let begins = format!(
        "this host is outdated: the Space is used with a newer Kleya, whose shared branches and \
         files this one could damage (format {NEWER}, this host has {SPACE_FORMAT}). Your edits \
         and commits here are kept. "
    );
    let ends = "run: kleya space unmount alpha --offline, and mount it again";
    assert!(
        message.starts_with(&begins) && message.ends_with(ends),
        "{message}"
    );
    // It applies nothing either.
    assert_eq!(older.shared_names().await, ["plan"]);

    older.write("agent-1/file", b"two").await;
    older.flush().await.unwrap();
    assert_eq!(lab.committed_files().await.unwrap()["file"], b"two");
    lab.clock.advance(HOUR);
    assert_eq!(older.heartbeat().await, 1);
    // A workspace that nobody has stored anything in is no danger.
    let empty = WorkspaceName::new("agent-3").unwrap();
    assert_eq!(older.attach(&empty, false).await, SpaceIpcResponse::Ok);
    assert_eq!(older.ipc(ws_release(&empty)).await, SpaceIpcResponse::Ok);
    // One that exists is refused, and stays as it is.
    let before = stored(&lab, "leases/").await;
    for takeover in [false, true] {
        let refused = invalid(older.attach(&theirs, takeover).await);
        assert!(refused.contains(&begins), "{refused}");
    }
    assert_eq!(stored(&lab, "leases/").await, before);
    // What it claimed before is its own.
    let vfs = older.daemon().daemon().vfs().await.unwrap();
    assert!(vfs.write(mine, 0, b"note").await.is_ok());
    drop(vfs);
    release(&older, "mine").await.unwrap();

    let refused = io_error(older.unmount_as(false).await);
    assert!(
        refused.contains(&begins) && refused.contains(ends),
        "{refused}"
    );
    let left = older.unmount_as(true).await;
    let SpaceIpcResponse::Unmounted { store_retained, .. } = left else {
        panic!("expected an unmount, got {left:?}");
    };
    assert!(store_retained);
    older.daemon.take().unwrap().shutdown().await.unwrap();

    older.start_as(NEWER).await;
    has_both_plans(&older, &newer).await;
    assert_eq!(older.shared().await.state, SharedPublicationState::Clean);
    older.hold(false).await;
    assert_eq!(older.read("agent-1/file").await, Some(b"two".into()));
    assert_eq!(older.attach(&theirs, false).await, SpaceIpcResponse::Ok);
    stop_all([older, newer]).await;
}

/// A workspace that `host` has stored something in, and holds no more.
async fn released_by(host: &Host) -> WorkspaceName {
    let workspace = WorkspaceName::new("agent-2").unwrap();
    assert_eq!(host.attach(&workspace, false).await, SpaceIpcResponse::Ok);
    host.write("agent-2/file", b"theirs").await;
    let flushed = host.daemon().daemon();
    Box::pin(flushed.flush_workspace(&workspace)).await.unwrap();
    assert_eq!(host.ipc(ws_release(&workspace)).await, SpaceIpcResponse::Ok);
    workspace
}

/// After an update the host goes on as after a break: both edits of the file are kept.
async fn has_both_plans(updated: &Host, newer: &Host) {
    updated.exchange().await;
    newer.exchange().await;
    let files = newer.shared_files().await;
    assert_eq!(files, updated.shared_files().await);
    assert_eq!(files["later"], Some(b"later".into()));
    let plans = files.iter().filter(|(path, _)| path.starts_with("plan"));
    let mut plans: Vec<_> = plans.filter_map(|(_, content)| content.clone()).collect();
    plans.sort_unstable();
    assert_eq!(plans, [&b"of the newer"[..], b"of the older"]);
}

fn ws_release(workspace: &WorkspaceName) -> SpaceIpcRequest {
    SpaceIpcRequest::WsRelease {
        ipc_version: IPC_VERSION_V1,
        workspace: workspace.clone(),
    }
}

/// A release stores the workspace, and names what is left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_outdated_host_without_shared_changes_unmounts_as_usual() {
    let lab = Lab::new(0x65).await;
    let host = lab.host().await;
    host.hold(false).await;
    host.write("agent-1/file", b"one").await;
    raise(&lab, Some(NEWER)).await.unwrap();
    assert!(host.try_exchange().await.is_err());
    let message = host.says_outdated().await;
    assert!(!message.contains("--offline"), "{message}");
    assert_eq!(host.ipc(ws_release(&lab.ws)).await, SpaceIpcResponse::Ok);
    assert_eq!(lab.committed_files().await.unwrap()["file"], b"one");
    let answer = host.unmount_as(false).await;
    assert!(
        matches!(answer, SpaceIpcResponse::Unmounted { .. }),
        "{answer:?}"
    );
    host.stop().await;
}

/// The state says that changes wait also before the next pass over the shared data, which holds them
/// back: `kleya` names the command that keeps them by it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn changes_wait_as_soon_as_a_host_knows_that_it_is_outdated() {
    let lab = Lab::new(0xDA).await;
    let (host, newer) = (lab.host().await, newer_host(&lab).await);
    let theirs = released_by(&newer).await;
    host.put("shared/plan", b"of the older").await;
    raise(&lab, Some(NEWER)).await.unwrap();
    // It has not looked at the shared data since, and learns of the format in another way.
    let refused = invalid(host.attach(&theirs, false).await);
    assert!(refused.contains("unmount alpha --offline"), "{refused}");
    let shared = host.shared().await;
    assert_eq!(shared.state, SharedPublicationState::Outdated);
    assert!(shared.is_pending(), "{shared:?}");
    stop_all([host, newer]).await;
}

/// A host whose grant is limited publishes nothing for all, but its commits and artifacts wait for
/// the next flush all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_outdated_host_with_a_limited_grant_says_what_it_has_not_contributed() {
    let lab = Lab::new(0xDB).await;
    let host = lab.contributor().await;
    host.hold(false).await;
    host.put("artifacts/out", b"out").await;
    raise(&lab, Some(NEWER)).await.unwrap();
    assert!(host.try_exchange().await.is_err());
    host.says_outdated().await;
    assert!(host.shared().await.is_pending());
    host.flush().await.unwrap();
    host.says_outdated().await;
    assert!(!host.shared().await.is_pending());
    host.stop().await;
}

/// What an outdated host cannot read is newer. If it is the manifest, the Space cannot be attached
/// there, and only an update helps.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_attach_that_cannot_read_the_manifest_says_that_the_host_is_outdated() {
    for is_outdated in [false, true] {
        let lab = Lab::new(0xDC).await;
        if is_outdated {
            put_record(&lab, NEWER).await;
        }
        let any = PutCondition::Unconditional;
        let put = lab
            .disk
            .put(s3_keys::manifest(), b"of a later format".into(), any);
        put.await.unwrap();
        let mut host = lab.idle_host().await;
        host.spawn();
        let SpaceIpcResponse::Error { reason, .. } = host.deliver_grant().await else {
            panic!("attached without the manifest");
        };
        let says_so = reason.contains("this host is outdated");
        assert_eq!(says_so, is_outdated, "{reason}");
        host.stop().await;
    }
}

/// A Node usually has a grant for its workspaces only. It publishes nothing for all, so its data
/// is seen only where somebody looks at the workspace itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_owners_older_mount_does_not_take_over_what_a_newer_node_holds() {
    let lab = Lab::new(0x66).await;
    let owner = lab.host().await;
    owner.exchange().await;
    let mut node = lab.idle_host().await;
    node.format = NEWER;
    node.limited_to = vec![lab.ws.clone()];
    raise(&lab, Some(NEWER)).await.unwrap();
    node.start().await;
    node.hold(false).await;
    node.write("agent-1/file", b"of the node").await;
    node.flush().await.unwrap();
    let leases = stored(&lab, "leases/").await;

    // It has not looked since.
    let refused = invalid(owner.attach(&lab.ws, true).await);
    assert!(refused.contains("this host is outdated"), "{refused}");
    assert!(!owner.holds().await);
    assert_eq!(owner.read("agent-1/file").await, None);
    assert_eq!(stored(&lab, "leases/").await, leases);
    owner.says_outdated().await;
    node.write("agent-1/file", b"more").await;
    node.flush().await.unwrap();
    stop_all([owner, node]).await;
}

/// What a host does on its own that was away while the others went on with a newer Kleya.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_that_was_away_keeps_its_work_until_it_is_updated() {
    let lab = Lab::new(0x67).await;
    let mut older = lab.host().await;
    older.hold(false).await;
    older.write("agent-1/file", b"stored").await;
    older.flush().await.unwrap();
    older.put("shared/plan", b"base").await;
    older.exchange().await;
    claim(&older, "mine").await.unwrap();
    older.write("agent-1/file", b"unstored").await;
    older.put("shared/plan", b"of the older").await;
    older.crash().await;

    raise(&lab, Some(NEWER)).await.unwrap();
    let newer = newer_host(&lab).await;
    newer.exchange().await;
    newer.hold(true).await;
    newer.write("agent-1/file", b"of the newer").await;
    newer.flush().await.unwrap();
    let (leases, roots) = (stored(&lab, "leases/").await, stored(&lab, "roots/").await);

    // It gets a grant, because edits wait there.
    older.start().await;
    assert!(older.try_exchange().await.is_err());
    older.says_outdated().await;
    look(&older).await;
    invalid_or_fenced(&older.attach_again(true).await);
    assert_eq!(stored(&lab, "leases/").await, leases);
    assert_eq!(stored(&lab, "roots/").await, roots);
    // It had this one before, and can go on with it.
    look(&newer).await;
    assert_eq!(listed(&newer).await, ["mine"]);
    let kept = older.quarantined_files().await;
    assert_eq!(kept, [files(&[("file", b"unstored")])]);
    assert_eq!(
        older.content_at("shared/plan").await,
        Some(b"of the older".into())
    );
    older.unmount_as(true).await;
    older.daemon.take().unwrap().shutdown().await.unwrap();

    older.start_as(NEWER).await;
    older.exchange().await;
    newer.exchange().await;
    assert_eq!(
        newer.content_at("shared/plan").await,
        Some(b"of the older".into())
    );
    assert_eq!(listed(&older).await, ["mine"]);
    assert_eq!(older.quarantined_files().await.len(), 1);
    stop_all([older, newer]).await;
}

#[track_caller]
fn invalid_or_fenced(answer: &SpaceIpcResponse) {
    let SpaceIpcResponse::Error { code, .. } = answer else {
        panic!("expected a refusal, got {answer:?}");
    };
    assert!(
        matches!(code, SpaceIpcErrorCode::Invalid | SpaceIpcErrorCode::Fenced),
        "{answer:?}"
    );
}

/// The record is as good as the copies of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_puts_a_lost_record_back() {
    let lab = Lab::new(0x68).await;
    let mut host = lab.idle_host().await;
    host.format = NEWER;
    host.start().await;
    host.exchange().await;
    raise(&lab, Some(NEWER)).await.unwrap();
    host.exchange().await;
    lab.delete(s3_keys::format_record()).await;
    host.exchange().await;
    assert_eq!(raise(&lab, None).await.unwrap(), NEWER);
    // Also one that an attacker, or a restored backup, has put back.
    put_record(&lab, SPACE_FORMAT).await;
    host.crash().await;
    host.start().await;
    host.exchange().await;
    assert_eq!(raise(&lab, None).await.unwrap(), NEWER);
    host.stop().await;
}

#[tokio::test]
async fn the_format_of_a_space_only_goes_up() {
    let lab = Lab::new(0x69).await;
    assert_eq!(raise(&lab, None).await.unwrap(), 1);
    assert_eq!(lab.keys(s3_keys::format_record()).await, [""; 0]);
    for (wanted, expected) in [
        (Some(2), 2),
        (Some(2), 2),
        (Some(4), 4),
        (Some(3), 4),
        (None, 4),
    ] {
        assert_eq!(raise(&lab, wanted).await.unwrap(), expected, "{wanted:?}");
    }
    // Nothing is stored if nothing is higher.
    let line = lab.line();
    let state = crate::short_tmp();
    let raised = raise_over(&lab, &line, state.path(), Some(4)).await;
    assert_eq!(raised.unwrap(), 4);
    assert_eq!(line.count(Op::Put, ""), 0);
}

#[tokio::test]
async fn two_commands_that_raise_the_format_leave_the_higher_one() {
    for (first, second) in [(3, 4), (4, 3), (3, 3)] {
        for was_there in [false, true] {
            let lab = Lab::new(0x6A).await;
            if was_there {
                put_record(&lab, 2).await;
            }
            let (line, state) = (lab.line(), crate::short_tmp());
            // The other one stores its record between the read and the write.
            let (other, is_first) = (Arc::clone(&lab), Arc::new(AtomicBool::new(true)));
            line.before_each(move |request| {
                let is_due = request.op == Op::Put && is_first.swap(false, Ordering::SeqCst);
                let lab = Arc::clone(&other);
                async move {
                    if is_due {
                        raise(&lab, Some(second)).await.unwrap();
                    }
                    Act::Go
                }
            });
            let raised = raise_over(&lab, &line, state.path(), Some(first)).await;
            let highest = first.max(second);
            assert_eq!(raised.unwrap(), highest);
            assert_eq!(raise(&lab, None).await.unwrap(), highest);
        }
    }
}

/// `kleya` then signs no grant.
#[tokio::test]
async fn a_format_that_cannot_be_raised_is_an_error() {
    let lab = Lab::new(0x6B).await;
    let (line, state) = (lab.line(), crate::short_tmp());
    raise_over(&lab, &line, state.path(), Some(2))
        .await
        .unwrap();
    let requests = line.requests().len();
    lab.delete(s3_keys::format_record()).await;
    for number in 0..requests {
        line.before_each(move |request| async move {
            if request.number == number {
                Act::Fail
            } else {
                Act::Go
            }
        });
        let failed = raise_over(&lab, &line, state.path(), Some(2)).await;
        let failed = failed.unwrap_err();
        assert_eq!(error_code(&failed), SpaceIpcErrorCode::Io, "{failed}");
        lab.delete(s3_keys::format_record()).await;
    }
}

fn is_refused<T: std::fmt::Debug>(outcome: Result<T>) {
    let refused = outcome.unwrap_err();
    assert!(
        matches!(
            refused,
            SpaceError::OutdatedCommand {
                format: NEWER,
                known: SPACE_FORMAT,
                ..
            }
        ),
        "{refused}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn worker_commands_of_an_outdated_kleya_change_nothing() {
    let lab = Lab::new(0x6C).await;
    let host = lab.host().await;
    host.hold(false).await;
    for text in [b"one", b"two"] {
        host.write("agent-1/file", text).await;
        host.put("shared/file", text).await;
        host.flush().await.unwrap();
        host.exchange().await;
        lab.clock.advance(1);
    }
    // Something to delete, and something to repair.
    let lease = lab.stored_lease().await.unwrap();
    lab.delete(&s3_keys::snapshot(&lease.root_snapshot)).await;
    let root = lab.root(COORD).await;
    lab.delete(&s3_keys::snapshot(&root.root_snapshot)).await;
    host.stop().await;
    lab.clock.advance(3 * DAY);
    let mut machine = super::access::Machine::new(&lab);
    machine.read(true, None).await.unwrap();

    put_record(&lab, NEWER).await;
    let before = lab.backup().await;
    for dry_run in [true, false] {
        is_refused(lab.gc_over(&lab.line(), dry_run).await);
    }
    let lossy = Options {
        accept_loss: true,
        ..Options::default()
    };
    is_refused(lab.ask(lossy, None).await);
    is_refused(
        lab.ask_roots_over(&lab.line(), Roots::default(), None)
            .await,
    );
    is_refused(machine.publish(None, true).await);
    assert!(before == lab.backup().await, "something was changed");
    // What changes nothing goes on, so that the user can look.
    assert_ne!(lab.recover_check().await, []);
    machine.read(true, None).await.unwrap();
}

/// The format can be raised while a collection runs. Nothing is deleted then for the reason that an
/// older program does not see who needs it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_collection_deletes_nothing_once_a_newer_host_may_have_stored_something() {
    let garbage = || async {
        let lab = Lab::new(0x6D).await;
        let bytes = content(9);
        let entries: &[(&str, &[u8])] = &[("old", &bytes)];
        let old = lab.draft(1, entries);
        lab.put_snapshot(&old).await;
        lab.clock.advance(3 * DAY);
        lab
    };
    let lab = garbage().await;
    let line = lab.line();
    let collected = lab.gc_over(&line, false).await.unwrap();
    assert!(collected.deleted > 0);
    let requests = line.requests();
    let is_delete = |request: &Request| request.op == Op::Delete && !is_lock(request);
    let first = requests.iter().position(is_delete).unwrap();
    // The last look at the format before the first deletion.
    let looks = |request: &Request| request.is(Op::Access, s3_keys::format_record());
    let checked = requests[..first].iter().rposition(looks).unwrap();
    assert!(checked > 0);
    for number in 0..=checked {
        let lab = garbage().await;
        let (line, other) = (lab.line(), Arc::clone(&lab));
        line.before(
            number,
            move || async move { put_record(&other, NEWER).await },
        );
        is_refused(lab.gc_over(&line, false).await);
        let deleted = line.requests().iter().filter(|it| is_delete(it)).count();
        assert_eq!(deleted, 0, "{number}");
    }
}

fn is_lock(request: &Request) -> bool {
    request.key == s3_keys::git_lock()
}

/// An idle host asks for the record with each pass, and gets it only if it has changed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pass_costs_one_more_request() {
    let lab = Lab::new(0x6E).await;
    raise(&lab, Some(SPACE_FORMAT)).await.unwrap();
    let host = lab.host().await;
    host.exchange().await;
    host.exchange().await;
    let asked = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&asked);
    host.line.before_each(move |request| {
        let is_it = request.key == s3_keys::format_record();
        count.fetch_add(usize::from(is_it), Ordering::SeqCst);
        async { Act::Go }
    });
    host.exchange().await;
    assert_eq!(asked.load(Ordering::SeqCst), 1);
    host.stop().await;
}

/// A machine with the root key shows it, and other hosts still take the presence.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_stores_its_build_and_format_in_its_presence() {
    let lab = Lab::new(0xD8).await;
    let (host, newer) = (lab.host().await, newer_host(&lab).await);
    for (host, format) in [(&host, SPACE_FORMAT), (&newer, NEWER)] {
        let key = s3_keys::peer_presence(&lab.auth.keys, &host.endpoint());
        let bytes = lab.disk.get(&key).await.unwrap().unwrap().bytes;
        let presence: PeerPresence =
            open_record(&lab.auth.keys, &key, PEER_PRESENCE_AAD, &bytes).unwrap();
        assert_eq!(presence.revision.as_deref(), Some(DAEMON_REVISION));
        assert_eq!(presence.format, Some(format));
        // `kleya` raises the format to this one before it signs a grant.
        let ipc_version = IPC_VERSION_V1;
        let enrolled = host.ipc(SpaceIpcRequest::EnrollInfo { ipc_version }).await;
        let SpaceIpcResponse::EnrollInfo { format: said, .. } = enrolled else {
            panic!("expected enroll-info, got {enrolled:?}");
        };
        assert_eq!(said, Some(format));
    }
    stop_all([host, newer]).await;
}

/// Only a host whose copy is newer than the store writes the record.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_that_has_nothing_newer_only_reads_the_record() {
    let lab = Lab::new(0xD9).await;
    let mut host = newer_host(&lab).await;
    let line = Arc::clone(&host.line);
    let writes = || {
        let requests = line.requests();
        let on_record = requests
            .iter()
            .filter(|it| it.key == s3_keys::format_record());
        on_record.filter(|it| it.op == Op::Put).count()
    };
    for format in [None, Some(SPACE_FORMAT), Some(NEWER)] {
        raise(&lab, format).await.unwrap();
        for _ in 0..2 {
            host.exchange().await;
        }
        assert_eq!(writes(), 0, "{format:?}");
    }
    // Also when it starts with a copy that says the same.
    let left = host.unmount_as(false).await;
    assert!(
        matches!(left, SpaceIpcResponse::Unmounted { .. }),
        "{left:?}"
    );
    host.daemon.take().unwrap().shutdown().await.unwrap();
    host.start_as(NEWER).await;
    host.exchange().await;
    assert_eq!(writes(), 0);
    lab.disk.delete(s3_keys::format_record()).await.unwrap();
    host.exchange().await;
    assert_eq!(writes(), 1);
    host.stop().await;
}
