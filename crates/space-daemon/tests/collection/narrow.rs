//! Grants that permit fewer workspaces than the ones that they replace. What a program has
//! written to a workspace that is left out is stored before, or stays on the host.

use super::{
    claims::{claim, grant, listed, look, release, try_grant},
    *,
};
use space_core::model::{SpaceGrant, WorkspaceDurability};
use space_nfs::proto::NfsStat3;

const FILE: &str = "agent-1/file.bin";

fn content(byte: u8) -> Vec<u8> {
    vec![byte; 100]
}

/// A host with an unlimited grant that holds `agent-1`.
async fn holder(seed: u8) -> (Arc<Lab>, Host) {
    let lab = Lab::new(seed).await;
    let host = lab.host().await;
    host.hold(false).await;
    (lab, host)
}

/// The grant that `host` says it has, and what it says of the workspace of the lab.
async fn status(host: &Host) -> (Option<SpaceGrant>, Option<WorkspaceDurability>) {
    let ipc_version = IPC_VERSION_V1;
    let answer = host.ipc(SpaceIpcRequest::Status { ipc_version }).await;
    let SpaceIpcResponse::Status {
        grant, durability, ..
    } = answer
    else {
        panic!("expected a status, got {answer:?}");
    };
    let mut known = durability.unwrap().workspaces.into_iter();
    let own = known.find(|status| status.workspace == host.lab.ws);
    (grant.map(|grant| *grant), own)
}

/// What another host finds in the file after it has taken the workspace.
async fn stored_content(lab: &Arc<Lab>) -> Option<Vec<u8>> {
    let other = lab.host().await;
    other.hold(true).await;
    let found = other.read(FILE).await;
    other.stop().await;
    found
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_narrower_grant_stores_the_edits_of_a_workspace_that_it_leaves_out() {
    let (lab, host) = holder(0x01).await;
    let (before, _) = status(&host).await;
    assert!(before.unwrap().allows_shared_write());
    host.write(FILE, &content(1)).await;

    grant(&host, &["agent-2"], HOUR).await;
    let (now, held) = status(&host).await;
    assert_eq!(
        now.unwrap().workspaces,
        [WorkspaceName::new("agent-2").unwrap()]
    );
    let held = held.unwrap();
    assert_eq!(held.state, WorkspaceFlushState::Clean, "{held:?}");
    assert!(host.holds().await && host.is_read_only().await);
    assert_eq!(host.read(FILE).await, Some(content(1)));

    // It goes on where it was, with the files that are never stored.
    grant(&host, &["agent-2", "agent-1"], HOUR).await;
    assert!(!host.is_read_only().await);
    host.write(FILE, &content(2)).await;
    grant(&host, &["agent-2"], HOUR).await;
    assert_eq!(stored_content(&lab).await, Some(content(2)));

    lab.clock.advance(HOUR);
    host.daemon().daemon().evict_ended_grant_if_needed().await;
    assert_eq!(status(&host).await.0, None);
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_that_cannot_be_stored_wait_for_a_grant_that_permits_it() {
    let (lab, host) = holder(0x02).await;
    host.write(FILE, &content(1)).await;
    host.line.before_each(|request| async move {
        if request.is(Op::Put, "snapshots/") {
            Act::Fail
        } else {
            Act::Go
        }
    });
    grant(&host, &["agent-2"], HOUR).await;
    host.line.clear();
    let held = status(&host).await.1.unwrap();
    assert!(held.has_unflushed_edits() && held.last_error.is_some());
    assert!(host.is_read_only().await);
    assert!(host.flush().await.is_err());
    let refused = host.unmount().await;
    let SpaceIpcResponse::Error { code, reason } = refused else {
        panic!("edits would be lost, but got {refused:?}");
    };
    assert_eq!(code, SpaceIpcErrorCode::Unauthorized, "{reason}");
    assert!(reason.contains("agent-1"), "{reason}");

    grant(&host, &["agent-1"], HOUR).await;
    host.flush().await.unwrap();
    assert_eq!(stored_content(&lab).await, Some(content(1)));
    host.stop().await;
}

/// Whoever works in a workspace that both grants permit notices nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_new_grant_leaves_a_workspace_that_it_permits_as_it_is() {
    let (_lab, host) = holder(0x06).await;
    let unflushed = || async { status(&host).await.1.unwrap().has_unflushed_edits() };
    host.write(FILE, &content(1)).await;
    grant(&host, &["agent-1"], HOUR).await;
    assert!(unflushed().await && !host.is_read_only().await);
    assert_eq!(status(&host).await.1.unwrap().last_error, None);
    host.stop().await;
}

/// A store that takes long does not keep the new grant away.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_narrower_grant_does_not_wait_for_ever_for_the_edits() {
    let (lab, host) = holder(0x03).await;
    host.write(FILE, &content(1)).await;
    host.line.before_each(|request| async move {
        if request.is(Op::Put, "snapshots/") {
            std::future::pending::<()>().await;
        }
        Act::Go
    });
    grant(&host, &["agent-2"], HOUR).await;
    host.line.clear();
    assert!(status(&host).await.1.unwrap().has_unflushed_edits());
    grant(&host, &["agent-1"], HOUR).await;
    host.flush().await.unwrap();
    assert_eq!(stored_content(&lab).await, Some(content(1)));
    host.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workspace_that_is_left_out_without_edits_does_not_hold_up_an_unmount() {
    let (lab, host) = holder(0x04).await;
    host.write(FILE, &content(1)).await;
    grant(&host, &["agent-2"], HOUR).await;
    let unmounted = host.unmount().await;
    let SpaceIpcResponse::Unmounted {
        store_retained,
        durability,
        ..
    } = unmounted
    else {
        panic!("nothing is missing from the bucket, but got {unmounted:?}");
    };
    assert!(!store_retained, "{durability:?}");
    assert_eq!(stored_content(&lab).await, Some(content(1)));
    host.stop().await;
}

/// The claim belongs to the workspace, and nobody else may take it before its grant ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_claim_stays_with_its_workspace_when_that_is_left_out() {
    let (lab, host) = holder(0x05).await;
    let other = lab.host().await;
    claim(&host, "task").await.unwrap();
    grant(&host, &["agent-2"], DAY).await;
    look(&host).await;
    assert_eq!(release(&host, "task").await, Err(NfsStat3::Acces));
    look(&other).await;
    assert_eq!(listed(&other).await, ["task"]);

    grant(&host, &["agent-1"], DAY).await;
    look(&host).await;
    release(&host, "task").await.unwrap();
    look(&other).await;
    assert_eq!(listed(&other).await, Vec::<String>::new());
    other.stop().await;
    host.stop().await;
}

/// The code and the reason of a request that was refused.
fn refusal(answer: SpaceIpcResponse) -> (SpaceIpcErrorCode, String) {
    match answer {
        SpaceIpcResponse::Error { code, reason } => (code, reason),
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// A new grant arrives, and the Space is about to be unmounted before that has taken effect. The
/// unmount fails as well, so the Space goes on under the old grant with all that this permits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grant_that_does_not_take_effect_leaves_every_workspace_as_it_was() {
    let (lab, host) = holder(0x07).await;
    host.write(FILE, &content(1)).await;
    let (steps, mut begun) = tokio::sync::mpsc::unbounded_channel();
    let go = Arc::new(tokio::sync::Semaphore::new(0));
    let allowed = Arc::clone(&go);
    host.line.before_each(move |request| {
        let (steps, allowed) = (steps.clone(), Arc::clone(&allowed));
        async move {
            if request.is(Op::Put, "snapshots/") {
                steps.send(()).unwrap();
                allowed.acquire().await.unwrap().forget();
                return Act::Fail;
            }
            Act::Go
        }
    });
    let (code, stopping) = (SpaceIpcErrorCode::Unauthorized, "is stopping");
    let meanwhile = async {
        begun.recv().await.unwrap();
        // Nothing makes it writable again before the new grant takes effect.
        let (refused, reason) = refusal(host.attach(&lab.ws, false).await);
        assert_eq!(refused, code, "{reason}");
        assert!(host.is_read_only().await);
        let unmount = async {
            let refused = refusal(host.unmount().await).1;
            assert!(!refused.contains(stopping), "{refused}");
        };
        let grant_first = async {
            while !refusal(host.attach(&lab.ws, false).await)
                .1
                .contains(stopping)
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            go.add_permits(1);
        };
        tokio::join!(unmount, grant_first);
    };
    let narrowed = async {
        let reason = refusal(try_grant(&host, &["agent-2"], HOUR).await).1;
        assert!(reason.contains(stopping), "{reason}");
        // The flush of the unmount fails only now.
        go.add_permits(1);
    };
    tokio::join!(narrowed, meanwhile);
    host.line.clear();

    let (now, held) = status(&host).await;
    assert!(now.unwrap().allows_shared_write());
    assert!(held.unwrap().has_unflushed_edits());
    assert!(!host.is_read_only().await);
    host.write(FILE, &content(2)).await;
    host.flush().await.unwrap();
    assert_eq!(stored_content(&lab).await, Some(content(2)));
    host.stop().await;
}

/// A grant that arrives while another one takes effect waits for it. Otherwise a program could
/// edit what the other one has just stored, and leaves out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grant_waits_until_the_one_before_it_has_taken_effect() {
    let (lab, host) = holder(0x08).await;
    host.write(FILE, &content(1)).await;
    let (steps, mut begun) = tokio::sync::mpsc::unbounded_channel();
    let go = Arc::new(tokio::sync::Semaphore::new(0));
    let allowed = Arc::clone(&go);
    host.line.before_each(move |request| {
        let (steps, allowed) = (steps.clone(), Arc::clone(&allowed));
        async move {
            if request.is(Op::Put, "snapshots/") {
                let _ = steps.send(());
                let _ = allowed.acquire().await.unwrap();
            }
            Act::Go
        }
    });
    let narrowed = grant(&host, &["agent-2"], HOUR);
    let widened = async {
        begun.recv().await.unwrap();
        let mut widened = Box::pin(grant(&host, &["agent-1"], HOUR));
        let early = tokio::time::timeout(Duration::from_millis(500), &mut widened).await;
        assert!(early.is_err() && host.is_read_only().await);
        go.add_permits(1);
        widened.await;
    };
    tokio::join!(narrowed, widened);
    host.line.clear();

    let (now, held) = status(&host).await;
    assert_eq!(now.unwrap().workspaces, std::slice::from_ref(&lab.ws));
    assert_eq!(held.unwrap().state, WorkspaceFlushState::Clean);
    host.write(FILE, &content(2)).await;
    host.flush().await.unwrap();
    assert_eq!(stored_content(&lab).await, Some(content(2)));
    host.stop().await;
}
