//! A crash while the edits of a quarantine are restored, or while it is deleted.

use super::*;
use space_core::model::{QuarantineContent, QuarantineInfo, RestoreReport};

impl Machine {
    async fn quarantines(&self) -> Vec<QuarantineInfo> {
        let request = SpaceIpcRequest::ListQuarantines {
            ipc_version: IPC_VERSION_V1,
            name: None,
            after: None,
        };
        match self.ask(request).await {
            SpaceIpcResponse::Quarantines {
                quarantines,
                more: false,
                refused_count: 0,
                ..
            } => quarantines,
            other => panic!("expected all quarantines, got {other:?}"),
        }
    }

    async fn restore(&self, of: &QuarantineInfo) -> RestoreReport {
        let request = SpaceIpcRequest::RestoreQuarantine {
            ipc_version: IPC_VERSION_V1,
            id: of.id.clone(),
            snapshot: of.stored.as_ref().unwrap().snapshot,
            workspace: workspace(),
            dry_run: false,
        };
        match self.ask(request).await {
            SpaceIpcResponse::QuarantineRestored { report } => *report,
            other => panic!("expected a report, got {other:?}"),
        }
    }

    async fn delete(&self, listed: &QuarantineInfo) -> SpaceIpcResponse {
        self.ask(SpaceIpcRequest::DeleteQuarantine {
            ipc_version: IPC_VERSION_V1,
            id: listed.id.clone(),
            snapshot: listed.stored.as_ref().map(|stored| stored.snapshot),
            discard_commits: false,
        })
        .await
    }
}

pub(super) async fn restore(host: &Machine, root: &Path) {
    assert_ok(&host.attach(true).await);
    let listed = host.quarantines().await;
    let report = host.restore(&listed[0]).await;
    assert_eq!((report.written, report.beside, report.kept), (2, 1, 2));
    assert_eq!(report.not_stored, None);
    mark(root, "restored");
}

pub(super) async fn delete(host: &Machine, root: &Path) {
    let listed = host.quarantines().await;
    assert_ok(&host.delete(&listed[0]).await);
    mark(root, "deleted");
}

/// The workspace of the other host with the edits that `edit` had made.
fn restored() -> Files {
    let mut all = taken();
    let mut edits = edited();
    let ours = edits.remove("a").unwrap();
    all.extend(edits);
    all.insert("a.conflict".to_owned(), ours);
    all
}

const BEFORE: [&str; 3] = ["edit", "take over", "find it taken"];

/// The workspace has all edits or none, and the quarantine is still whole. Restoring it again
/// makes no second copy.
#[test]
fn a_crash_during_a_restore_leaves_all_edits_or_none() {
    at_every_step(&BEFORE, "restore a quarantine", |root| async move {
        let host = Machine::start(&root, "a").await;
        assert_ok(&host.mount().await);
        assert_ok(&host.attach(true).await);
        let listed = host.quarantines().await;
        assert_eq!(listed.len(), 1);
        assert!(listed[0].is_local);
        assert_eq!(listed[0].content, QuarantineContent::Complete);
        let shown = host.shared_tree("ws/dev").await;
        let is_restored = shown == restored();
        assert!(
            is_restored || (shown == taken() && !is_marked(&root, "restored")),
            "{:?}",
            shown.keys()
        );
        let report = host.restore(&listed[0]).await;
        assert_eq!(report.changes_nothing(), is_restored);
        assert_eq!(report.not_stored, None);
        assert_eq!(host.shared_tree("ws/dev").await, restored());
        assert_eq!(host.tree("ws/dev").await, Some(host.committed().await));
        // Now nothing depends on the quarantine.
        assert_ok(&host.delete(&listed[0]).await);
        let kept = host.committed().await;
        let ended = host.unmount(false, false).await;
        assert!(!is_retained(&ended), "{ended:?}");
        host.clock.advance(2 * GC_RETENTION_SECONDS);
        host.collect_garbage().await;
        assert_eq!(host.committed().await, kept);
        host.stop().await;
    });
}

/// Until the deletion has ended, this host has the tree, and can repeat it.
#[test]
fn a_crash_during_a_deletion_leaves_the_tree_or_nothing() {
    at_every_step(&BEFORE, "delete a quarantine", |root| async move {
        let host = Machine::start(&root, "a").await;
        assert_ok(&host.mount().await);
        let listed = host.quarantines().await;
        let is_whole = listed.len() == 1;
        assert!(is_whole || listed.is_empty());
        assert!(!is_whole || !is_marked(&root, "deleted"));
        for one in &listed {
            assert!(one.is_local);
            let name = &one.id.name;
            let tree = host.tree(&format!("ws/.quarantine/{name}")).await;
            assert_eq!(tree, Some(edited()));
            assert_ok(&host.delete(one).await);
        }
        assert_eq!(host.quarantines().await, []);
        assert_eq!(host.stored_quarantines().await, Vec::<Files>::new());
        assert_eq!(host.tree("ws/.quarantine").await, Some(Files::new()));
        assert_eq!(host.tree("ws/dev").await, Some(taken()));
        let ended = host.unmount(false, false).await;
        assert!(!is_retained(&ended), "{ended:?}");
        host.stop().await;
    });
}
