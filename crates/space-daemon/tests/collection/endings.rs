//! Grants that end while something of the shared slices is under way.

use super::{claims::grant, *};
use space_core::model::SharedPublicationState;
use space_nfs::proto::NfsStat3;
use tokio::{sync::Notify, time::sleep};

const COORD: &str = "roots/coord.sealed";
/// Longer than anything here may wait for an answer that never comes.
const NEVER_SECONDS: u64 = 3_600;

/// Where a grant ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Point {
    /// What is uploaded is not in the bucket yet.
    Upload,
    /// The root is not replaced yet.
    Root,
    /// The root is replaced, and this host does not know.
    Answer,
}

const POINTS: [Point; 3] = [Point::Upload, Point::Root, Point::Answer];

impl Host {
    /// A host whose grant for everything ends in an hour.
    async fn for_an_hour(lab: &Arc<Lab>) -> Self {
        let mut host = lab.idle_host().await;
        host.spawn();
        grant(&host, &[], HOUR).await;
        host
    }

    /// Stop the first request of the kind of `point`, which then never ends. Returns what says so.
    fn stall_at(&self, point: Point) -> Arc<Notify> {
        let reached = Arc::new(Notify::new());
        let at = Arc::clone(&reached);
        self.line.before_each(move |request| {
            let stalls = match point {
                Point::Upload => request.is(Op::Put, "packlets/"),
                Point::Root | Point::Answer => request.is(Op::Put, COORD),
            };
            let at = Arc::clone(&at);
            async move {
                if !stalls {
                    return Act::Go;
                }
                at.notify_one();
                if point == Point::Answer {
                    return Act::AnswerAfter(NEVER_SECONDS);
                }
                std::future::pending().await
            }
        });
        reached
    }

    /// End the grant of this host once `reached` says so, and give it a new one.
    async fn end_grant_at(&self, reached: &Notify) {
        reached.notified().await;
        // The root is replaced in memory by then.
        sleep(Duration::from_millis(20)).await;
        self.lab.clock.advance(HOUR);
        let daemon = self.daemon().daemon();
        daemon.evict_ended_grant_if_needed().await;
        assert!(!daemon.has_live_subkeys().await);
    }

    async fn is_all_shared(&self) -> bool {
        let ipc_version = IPC_VERSION_V1;
        match self.ipc(SpaceIpcRequest::Status { ipc_version }).await {
            SpaceIpcResponse::Status { durability, .. } => {
                durability.unwrap().shared.state == SharedPublicationState::Clean
            }
            other => panic!("expected a status, got {other:?}"),
        }
    }
}

/// Both hosts have exactly `names` in `shared/` after `a` has gone on with a new grant.
async fn assert_agree(a: Host, b: Host, names: &[&str], what: &str) {
    a.exchange().await;
    b.exchange().await;
    a.exchange().await;
    for host in [&a, &b] {
        assert_eq!(host.shared_names().await, names, "{what}");
        assert!(host.is_all_shared().await, "{what}");
    }
    assert_eq!(a.shared_files().await, b.shared_files().await, "{what}");
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pass_that_the_end_of_the_grant_stops_is_made_up_for_once() {
    for point in POINTS {
        let lab = Lab::new(0xC0).await;
        let (a, b) = (Host::for_an_hour(&lab).await, lab.host().await);
        a.put("shared/file", b"one").await;
        a.exchange().await;
        b.exchange().await;
        a.put("shared/file", &content(1)).await;
        a.put("shared/new", b"new").await;
        let before = lab.disk.get(COORD).await.unwrap().unwrap().bytes;
        let reached = a.stall_at(point);
        let daemon = a.daemon().daemon();
        let (passed, ()) = tokio::join!(
            Box::pin(daemon.publish_shared()),
            Box::pin(a.end_grant_at(&reached))
        );
        assert!(passed.is_err(), "{point:?}");
        let after = lab.disk.get(COORD).await.unwrap().unwrap().bytes;
        assert_eq!(after != before, point == Point::Answer, "{point:?}");
        a.line.clear();
        grant(&a, &[], HOUR).await;
        assert_agree(a, b, &["file", "new"], &format!("{point:?}")).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_name_that_the_end_of_the_grant_leaves_open_is_the_same_on_all_hosts() {
    for point in [Point::Root, Point::Answer] {
        let lab = Lab::new(0xC1).await;
        let (a, b) = (Host::for_an_hour(&lab).await, lab.host().await);
        a.put("shared/old", b"old").await;
        a.exchange().await;
        b.exchange().await;
        let reached = a.stall_at(point);
        let (renamed, ()) = tokio::join!(
            a.rename_shared("shared/old", "shared/name"),
            Box::pin(a.end_grant_at(&reached))
        );
        // The program does not learn what has become of it, and never that it is done.
        assert_eq!(renamed, Err(NfsStat3::Io), "{point:?}");
        a.line.clear();
        grant(&a, &[], HOUR).await;
        let name = if point == Point::Answer {
            "name"
        } else {
            "old"
        };
        assert_agree(a, b, &[name], &format!("{point:?}")).await;
    }
}

/// The old grant ends while what it alone permits is stored.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_narrower_grant_that_comes_too_late_loses_nothing() {
    for point in POINTS {
        let lab = Lab::new(0xC2).await;
        let (a, b) = (Host::for_an_hour(&lab).await, lab.host().await);
        a.hold(false).await;
        a.put("shared/file", &content(1)).await;
        a.write("agent-1/file.bin", b"edit").await;
        let reached = a.stall_at(point);
        let (attached, ()) = tokio::join!(
            Box::pin(super::claims::try_grant(&a, &["agent-2"], 2 * HOUR)),
            Box::pin(a.end_grant_at(&reached))
        );
        a.line.clear();
        if attached != SpaceIpcResponse::Ok {
            let is_retried = matches!(
                &attached,
                SpaceIpcResponse::Error { code, .. } if *code == SpaceIpcErrorCode::Io
            );
            assert!(is_retried, "{point:?}: {attached:?}");
            grant(&a, &["agent-2"], HOUR).await;
        }
        // It may not store them now, and says so.
        assert!(a.is_read_only().await, "{point:?}");
        assert_eq!(a.read("agent-1/file.bin").await, Some(b"edit".to_vec()));
        assert_eq!(a.shared_names().await, ["file"], "{point:?}");
        grant(&a, &[], HOUR).await;
        a.hold(false).await;
        assert!(!a.is_read_only().await, "{point:?}");
        a.flush().await.unwrap();
        assert_agree(a, b, &["file"], &format!("{point:?}")).await;
    }
}
