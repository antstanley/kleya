//! Single quarantines: what is listed of them, how their edits come back to a workspace, and what
//! is left once one is deleted.

use super::{costs::setting, orders::Random, *};
use crate::nfs_client::{
    kernel::can_mount,
    volume::{fill, Volume},
};
use space_core::{
    limits::HYDRATION_PREFETCH_INFLIGHT_MAX,
    model::{
        InodePayload, QuarantineContent, QuarantineId, QuarantineInfo, RestoreOutcome,
        RestoreReport, RestoreState, RestoredFile,
    },
};
use space_daemon::limits::{RESTORE_CHUNKS_AHEAD, RESTORE_FETCHES_MAX};
use space_nfs::NewFile;
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use tokio::{
    sync::{watch, Notify},
    time::sleep,
};

const PATIENCE: Duration = Duration::from_secs(30);

/// Answer to a request for quarantines.
struct Listed {
    quarantines: Vec<QuarantineInfo>,
    refused: Vec<String>,
}

impl Host {
    async fn list(&self) -> Listed {
        let request = SpaceIpcRequest::ListQuarantines {
            ipc_version: IPC_VERSION_V1,
            name: None,
            after: None,
        };
        match self.ipc(request).await {
            SpaceIpcResponse::Quarantines {
                quarantines,
                more: false,
                refused,
                refused_count,
            } => {
                assert_eq!(refused.len() as u64, refused_count);
                Listed {
                    quarantines,
                    refused: refused.into_iter().map(|refused| refused.key).collect(),
                }
            }
            other => panic!("expected quarantines, got {other:?}"),
        }
    }

    /// Those of this host.
    async fn own(&self) -> Vec<QuarantineInfo> {
        let mut listed = self.list().await.quarantines;
        listed.retain(|listed| listed.is_own);
        listed
    }

    /// The only quarantine there is.
    pub(super) async fn listed(&self) -> QuarantineInfo {
        let mut listed = self.list().await.quarantines;
        assert_eq!(listed.len(), 1, "{listed:?}");
        listed.remove(0)
    }

    async fn ask_restore(&self, of: &QuarantineInfo, ws: &str, dry_run: bool) -> SpaceIpcResponse {
        self.ipc(SpaceIpcRequest::RestoreQuarantine {
            ipc_version: IPC_VERSION_V1,
            id: of.id.clone(),
            snapshot: of.stored.as_ref().unwrap().snapshot,
            workspace: WorkspaceName::new(ws).unwrap(),
            dry_run,
        })
        .await
    }

    async fn restore(&self, of: &QuarantineInfo, dry_run: bool) -> RestoreReport {
        match self.ask_restore(of, "agent-1", dry_run).await {
            SpaceIpcResponse::QuarantineRestored { report } => *report,
            other => panic!("expected a report, got {other:?}"),
        }
    }

    async fn delete(&self, id: &QuarantineId, snapshot: Option<Blake3Digest>) -> SpaceIpcResponse {
        self.ipc(SpaceIpcRequest::DeleteQuarantine {
            ipc_version: IPC_VERSION_V1,
            id: id.clone(),
            snapshot,
            discard_commits: false,
        })
        .await
    }

    pub(super) async fn delete_listed(&self, listed: &QuarantineInfo) -> SpaceIpcResponse {
        let stored = listed.stored.as_ref();
        self.delete(&listed.id, stored.map(|stored| stored.snapshot))
            .await
    }

    /// Files of the workspace.
    async fn files(&self) -> Files {
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        let mut open = vec![(self.find("agent-1").await.unwrap(), String::new())];
        let mut found = Files::new();
        while let Some((directory, prefix)) = open.pop() {
            for (name, inode) in vfs.store().get_dirents(directory).unwrap() {
                let path = format!("{prefix}{name}");
                match self.read(&format!("agent-1/{path}")).await {
                    Some(bytes) => drop(found.insert(path, bytes)),
                    None => open.push((inode, format!("{path}/"))),
                }
            }
        }
        found
    }

    async fn is_store_kept(&self) -> bool {
        match self.unmount().await {
            SpaceIpcResponse::Unmounted { store_retained, .. } => store_retained,
            other => panic!("expected the end of the mount, got {other:?}"),
        }
    }
}

fn code_of(response: &SpaceIpcResponse) -> SpaceIpcErrorCode {
    match response {
        SpaceIpcResponse::Error { code, .. } => *code,
        other => panic!("expected an error, got {other:?}"),
    }
}

fn is_conflict_of(response: &SpaceIpcResponse, part: &str) -> bool {
    let SpaceIpcResponse::Error { reason, .. } = response else {
        panic!("expected an error, got {response:?}");
    };
    reason.contains(part)
}

/// Outcomes by path, with `*` for the host in the name of a copy.
fn outcomes(report: &RestoreReport) -> Vec<(String, String)> {
    let outcome = |result: &RestoreOutcome| match result {
        RestoreOutcome::Written => "written".to_owned(),
        RestoreOutcome::Kept => "kept".to_owned(),
        RestoreOutcome::Beside { copy } => {
            let (before, after) = copy.split_once(".conflict-").unwrap();
            let rest = after.find('/').map_or("", |at| &after[at..]);
            format!("{before}.conflict-*{rest}")
        }
        RestoreOutcome::Missing => "missing".to_owned(),
    };
    let files = report.files.iter();
    files
        .map(|file| (file.path.clone(), outcome(&file.result)))
        .collect()
}

/// Two hosts: the first has edits in quarantine, and the second holds the workspace with others.
async fn fenced(seed: u8) -> (Arc<Lab>, Host, Host) {
    let lab = Lab::new(seed).await;
    let (a, b) = (lab.host().await, lab.host().await);
    fence(&lab, &a, &b).await;
    (lab, a, b)
}

async fn fence(lab: &Lab, a: &Host, b: &Host) {
    a.hold(false).await;
    // Each one gets a packlet of its own.
    for (number, name) in [(1, "same"), (2, "ours"), (3, "both"), (4, "theirs")] {
        a.write(&format!("agent-1/{name}"), &content(number)).await;
        a.flush().await.unwrap();
    }
    a.write("agent-1/dir/dropped", &content(5)).await;
    a.write("agent-1/small", b"small").await;
    a.flush().await.unwrap();
    b.hold(true).await;
    b.write("agent-1/both", &content(13)).await;
    b.write("agent-1/theirs", &content(14)).await;
    b.write("agent-1/blocked", b"a file").await;
    b.flush().await.unwrap();

    a.write("agent-1/ours", &content(22)).await;
    a.write("agent-1/both", &content(23)).await;
    a.write("agent-1/small", b"other").await;
    a.write("agent-1/new", &content(26)).await;
    a.write("agent-1/blocked/deep", &content(27)).await;
    a.remove("agent-1/dir/dropped").await;
    let err = a.flush().await.unwrap_err();
    assert!(matches!(err, SpaceError::LeaseFenced { .. }), "{err}");
    assert_eq!(lab.keys("quarantine/").await.len(), 1);
}

/// The same with a mount on the second host. The kernel is a [`FakeMounts`].
async fn fenced_beside_a_mount(seed: u8) -> (Arc<Lab>, Host, Host) {
    let lab = Lab::new(seed).await;
    let (a, mut b) = (lab.host().await, lab.idle_host().await);
    b.mountpoint = Some(b.node.tmp.path().join("mnt").display().to_string());
    b.start().await;
    fence(&lab, &a, &b).await;
    (lab, a, b)
}

/// A program has the file open that a restore is about to replace, and writes to it when the
/// kernel has sent everything that was written before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_write_that_the_kernel_sends_after_the_restore_is_not_lost() {
    let (lab, a, b) = fenced_beside_a_mount(0xE2).await;
    let listed = b.listed().await;
    let late = content(42);
    b.mounts.write_late(2, "agent-1/ours", &late);
    let report = b.restore(&listed, false).await;
    assert_eq!(b.mounts.take_answers(), [0]);
    let copy = format!("ours.conflict-{}", listed.id.host.short_hex());
    let files = b.files().await;
    assert_eq!(files["ours"], late);
    assert_eq!(files[&copy], content(22));
    assert_eq!((report.written, report.beside), (2, 3));
    let beside = RestoreOutcome::Beside { copy };
    let is_told = |file: &&RestoredFile| file.path == "ours" && file.result == beside;
    assert_eq!(report.files.iter().filter(is_told).count(), 1);
    assert_eq!(lab.committed_files().await.unwrap(), files);
    a.stop().await;
    b.stop().await;
}

/// A restore replaces files, so it does not begin while one of the workspace lacks something.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_fails_once_for_a_file_that_lacks_a_refused_write() {
    let (_lab, a, b) = fenced_beside_a_mount(0xE4).await;
    let listed = b.listed().await;
    let before = b.files().await;
    let path = "ws/agent-1/ours";
    let too_far = space_core::limits::FILE_BYTES_MAX;
    b.mounts.write_open(path, too_far, b"1").await;
    match b.ask_restore(&listed, "agent-1", false).await {
        SpaceIpcResponse::Error { reason, .. } => {
            assert!(reason.contains("'ours'") && reason.contains("Nothing was restored"));
        }
        other => panic!("expected an error, got {other:?}"),
    }
    assert_eq!(b.files().await, before);
    assert!(b.restore(&listed, false).await.is_complete());
    a.stop().await;
    b.stop().await;
}

/// Names in a quarantine can be those that a restore would make up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_that_have_the_names_of_conflict_copies_come_back_too() {
    let lab = Lab::new(0xE3).await;
    let (a, b) = (lab.host().await, lab.host().await);
    a.hold(false).await;
    a.write("agent-1/both", &content(1)).await;
    a.flush().await.unwrap();
    let holder = lab.stored_lease().await.unwrap().holder;
    let short = holder.expect("the first host holds it").short_hex();
    b.hold(true).await;
    b.write("agent-1/blocked", b"a file").await;
    b.write("agent-1/both", &content(2)).await;
    b.flush().await.unwrap();
    let copy = |of: &str| format!("agent-1/{of}.conflict-{short}");
    a.write("agent-1/blocked/deep", &content(3)).await;
    a.write(&copy("blocked"), &content(4)).await;
    a.write("agent-1/both", &content(5)).await;
    a.write(&format!("{}/deep", copy("both")), &content(6))
        .await;
    a.flush().await.unwrap_err();

    let listed = b.listed().await;
    let preview = b.restore(&listed, true).await;
    let done = b.restore(&listed, false).await;
    assert_eq!(done.files, preview.files);
    assert_eq!((done.written, done.beside, done.missing), (2, 2, 0));
    let mut restored: Vec<Vec<u8>> = b.files().await.into_values().collect();
    restored.sort_unstable();
    let mut expected: Vec<Vec<u8>> = [2, 3, 4, 5, 6].map(content).into();
    expected.push(b"a file".to_vec());
    expected.sort_unstable();
    assert_eq!(restored, expected);
    let again = b.restore(&listed, false).await;
    assert_eq!((again.unchanged, again.total()), (4, 0));
    a.stop().await;
    b.stop().await;
}

/// The names of `fenced` that the other host does not have, and where each one goes.
const OUTCOMES: [(&str, &str); 6] = [
    ("blocked/deep", "blocked.conflict-*/deep"),
    ("both", "both.conflict-*"),
    ("dir/dropped", "kept"),
    ("new", "written"),
    ("ours", "written"),
    ("small", "written"),
];

fn expected_outcomes() -> Vec<(String, String)> {
    let all = OUTCOMES.iter();
    all.map(|(path, outcome)| ((*path).to_owned(), (*outcome).to_owned()))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_come_back_beside_the_work_of_the_new_holder() {
    let (lab, a, b) = fenced(0xC1).await;
    let (of_a, of_b) = (a.listed().await, b.listed().await);
    assert!(of_a.is_own && of_a.is_local && !of_b.is_own && !of_b.is_local);
    assert_eq!((&of_a.id, &of_a.stored), (&of_b.id, &of_b.stored));
    for listed in [&of_a, &of_b] {
        assert_eq!(listed.id.name.to_string(), "agent-1@epoch-1");
        assert_eq!(listed.content, QuarantineContent::Complete);
        assert_eq!((listed.files, listed.edited), (Some(7), Some(6)));
        assert_eq!(listed.bytes, Some(6 * 5_000 + 5));
        assert_eq!((listed.has_contribution, &listed.problem), (false, &None));
    }

    a.hold(true).await;
    let before = a.files().await;
    let preview = a.restore(&of_a, true).await;
    assert_eq!(outcomes(&preview), expected_outcomes());
    assert!(preview.knows_base && preview.snapshot.is_none());
    assert_eq!(a.files().await, before);

    let done = a.restore(&of_a, false).await;
    assert_eq!(done.files, preview.files);
    let counts = (done.written, done.beside, done.kept, done.unchanged);
    assert_eq!(counts, (3, 2, 1, 0));
    assert_eq!((&done.not_stored, &done.commits), (&None, &None));
    let short = of_a.id.host.short_hex();
    let mut expected = before;
    expected.insert("ours".into(), content(22));
    expected.insert(format!("both.conflict-{short}"), content(23));
    expected.insert("small".into(), b"other".to_vec());
    expected.insert("new".into(), content(26));
    expected.insert(format!("blocked.conflict-{short}/deep"), content(27));
    assert_eq!(a.files().await, expected);
    assert_eq!(lab.committed_files().await.unwrap(), expected);
    let lease = lab.stored_lease().await.unwrap();
    assert_eq!(done.snapshot, Some(lease.root_snapshot));

    // It stays until somebody deletes it, and restoring it again changes nothing.
    assert_eq!(a.listed().await, of_a);
    let again = a.restore(&of_a, false).await;
    assert_eq!((again.unchanged, again.kept, again.total()), (5, 1, 1));
    assert_eq!((again.changes_nothing(), again.snapshot), (true, None));
    assert_eq!(a.files().await, expected);
    a.stop().await;
    b.stop().await;
}

/// The host that made the edits can be gone. What it had shown is not needed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn another_host_restores_into_the_workspace_that_it_holds() {
    let (lab, a, b) = fenced(0xC2).await;
    a.stop().await;
    let listed = b.listed().await;
    let done = b.restore(&listed, false).await;
    assert_eq!(outcomes(&done), expected_outcomes());
    let copy = format!("agent-1/both.conflict-{}", listed.id.host.short_hex());
    assert_eq!(b.read(&copy).await, Some(content(23)));
    assert_eq!(b.read("agent-1/both").await, Some(content(13)));
    // Now it may go, and everything that was restored stays.
    let files = b.files().await;
    assert_eq!(b.delete_listed(&listed).await, SpaceIpcResponse::Ok);
    lab.clock.advance(2 * DAY);
    lab.gc().await.unwrap();
    assert_eq!(lab.committed_files().await.unwrap(), files);
    assert_eq!(lab.recover_check().await, []);
    b.stop().await;
}

/// Another workspace has none of the files, so all that were edited get their own names.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_can_go_to_another_workspace() {
    let (_lab, a, b) = fenced(0xC3).await;
    let listed = a.listed().await;
    let (other, refused) = (WorkspaceName::new("rescue").unwrap(), "rescue");
    let not_held = a.ask_restore(&listed, refused, false).await;
    assert_eq!(code_of(&not_held), SpaceIpcErrorCode::NotFound);
    assert_eq!(a.attach(&other, false).await, SpaceIpcResponse::Ok);
    let SpaceIpcResponse::QuarantineRestored { report } =
        a.ask_restore(&listed, "rescue", false).await
    else {
        panic!("not restored");
    };
    assert_eq!((report.written, report.beside, report.kept), (5, 0, 0));
    assert_eq!(a.read("rescue/blocked/deep").await, Some(content(27)));
    assert_eq!(a.read("rescue/same").await, None);
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_that_were_not_stored_yet_are_never_replaced() {
    let (lab, a, b) = fenced(0xC4).await;
    let listed = a.listed().await;
    a.hold(true).await;
    a.write("agent-1/ours", &content(32)).await;
    a.write("agent-1/new", &content(36)).await;
    // The same edit again needs no copy, although no snapshot had it.
    a.write("agent-1/small", b"other").await;
    // A program writes while the content is on its way.
    let vfs = a.daemon().daemon().vfs().await.unwrap();
    let directory = a.find("agent-1").await.unwrap();
    let done = Arc::new(Mutex::new(false));
    let chunk = lab.packlet_with(&content(27)).await;
    a.line.before_each(move |request| {
        let (vfs, done) = (Arc::clone(&vfs), Arc::clone(&done));
        let is_due = request.key == chunk && !std::mem::replace(&mut *done.lock().unwrap(), true);
        async move {
            if is_due {
                write_in(&vfs, directory, "late", &content(40))
                    .await
                    .unwrap();
            }
            Act::Go
        }
    });
    let report = a.restore(&listed, false).await;
    a.line.clear();
    let short = listed.id.host.short_hex();
    assert_eq!((report.written, report.beside, report.unchanged), (0, 4, 1));
    let files = a.files().await;
    for (name, number) in [("ours", 32), ("new", 36), ("both", 13)] {
        assert_eq!(files[name], content(number), "{name}");
        let copy = &files[&format!("{name}.conflict-{short}")];
        assert_eq!(
            *copy,
            content(if name == "new" { 26 } else { number % 10 + 20 })
        );
    }
    assert_eq!(lab.committed_files().await.unwrap(), files);
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_that_cannot_be_stored_says_so_and_keeps_both() {
    let (lab, a, b) = fenced(0xC5).await;
    let listed = a.listed().await;
    a.hold(true).await;
    a.line.before_each(|request| async move {
        if request.op == Op::Put {
            Act::Fail
        } else {
            Act::Go
        }
    });
    let report = a.restore(&listed, false).await;
    assert_eq!((report.written, report.snapshot), (3, None));
    let reason = report.not_stored.unwrap();
    assert!(reason.contains("connection cut"), "{reason}");
    a.line.clear();
    assert_eq!(a.listed().await, listed);
    let files = a.files().await;
    a.flush().await.unwrap();
    assert_eq!(lab.committed_files().await.unwrap(), files);
    a.stop().await;
    b.stop().await;
}

/// A file whose content is gone is named, and does not hold up the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_quarantine_that_has_lost_something_says_what() {
    let (lab, a, b) = fenced(0xC6).await;
    let listed = b.listed().await;
    let whole = lab.backup().await;
    lab.delete(&lab.packlet_with(&content(22)).await).await;
    let damaged = b.listed().await;
    assert_eq!(damaged.content, QuarantineContent::Incomplete);
    assert_eq!(damaged.files, listed.files);
    let before = b.files().await;
    let preview = b.restore(&listed, true).await;
    assert_eq!((preview.missing, preview.written), (4, 1));
    let done = b.restore(&listed, false).await;
    assert_eq!((&done.files, done.unchanged), (&preview.files, 0));
    let after = b.files().await;
    assert_eq!(
        after.len(),
        before.len(),
        "the only edit that is left was no new file"
    );
    assert_eq!(after["small"], b"other");
    lab.restore(&whole).await;
    assert_eq!(b.listed().await, listed);

    // Without its snapshot nothing is known of it but the record.
    let digest = listed.stored.as_ref().unwrap().snapshot;
    lab.delete(&s3_keys::snapshot(&digest)).await;
    let damaged = b.listed().await;
    assert_eq!(damaged.content, QuarantineContent::Incomplete);
    assert_eq!((damaged.files, damaged.edited), (None, None));
    assert!(damaged.problem.is_some());
    assert_eq!(damaged.stored, listed.stored);

    // A store that does not answer is another matter.
    b.line.before_each(|request| async move {
        if request.key.starts_with("snapshots/") {
            Act::Fail
        } else {
            Act::Go
        }
    });
    assert_eq!(b.listed().await.content, QuarantineContent::Unknown);
    b.line.before_each(|request| async move {
        if request.key.starts_with("quarantine/") {
            Act::Fail
        } else {
            Act::Go
        }
    });
    let request = SpaceIpcRequest::ListQuarantines {
        ipc_version: IPC_VERSION_V1,
        name: None,
        after: None,
    };
    assert_eq!(code_of(&b.ipc(request).await), SpaceIpcErrorCode::Io);
    b.line.clear();
    a.stop().await;
    b.stop().await;
}

/// The base has to stay for as long as the quarantine, or every file would count as edited. Its
/// content need not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn collection_keeps_the_list_of_the_files_from_which_edits_were_made() {
    let (lab, a, b) = fenced(0xC7).await;
    let listed = a.listed().await;
    let replaced = Blake3Digest::hash(&content(2));
    let base = lab.keys("snapshots/").await;
    // The new holder drops what it had from the first host.
    b.remove("agent-1/ours").await;
    b.flush().await.unwrap();
    for _ in 0..2 {
        lab.clock.advance(2 * DAY);
        lab.gc().await.unwrap();
    }
    assert!(lab.keys("snapshots/").await.len() < base.len());
    assert!(!lab.chunks().await.contains_key(&replaced));
    assert_eq!(
        b.listed().await,
        QuarantineInfo {
            is_own: false,
            is_local: false,
            ..listed.clone()
        }
    );
    let report = b.restore(&listed, true).await;
    assert!(report.knows_base);
    assert_eq!(outcomes(&report), expected_outcomes());

    // Once it is deleted, nothing of it stays.
    let digest = listed.stored.as_ref().unwrap().snapshot;
    assert_eq!(a.delete_listed(&listed).await, SpaceIpcResponse::Ok);
    lab.clock.advance(2 * DAY);
    lab.gc().await.unwrap();
    assert!(!lab
        .keys("snapshots/")
        .await
        .contains(&s3_keys::snapshot(&digest)));
    a.stop().await;
    b.stop().await;
}

/// It is of no use to a restore either, and nothing else explains why nothing is deleted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_damaged_list_of_files_does_not_stop_a_collection() {
    let (lab, a, b) = fenced(0xE4).await;
    let listed = b.listed().await;
    let quarantined = s3_keys::snapshot(&listed.stored.as_ref().unwrap().snapshot);
    let stored = lab.disk.get(&quarantined).await.unwrap().unwrap();
    let header = decode_snapshot(&lab.auth.keys, &stored.bytes)
        .unwrap()
        .header;
    let base = s3_keys::snapshot(&header.parent_snapshot.unwrap());
    lab.clock.advance(2 * DAY);
    let backup = lab.backup().await;
    let (meta, _) = backup.iter().find(|(meta, _)| meta.key == base).unwrap();
    lab.put_back(meta, b"damaged").await;
    lab.gc().await.unwrap();
    let left = lab.keys("snapshots/").await;
    assert!(left.contains(&base) && left.contains(&quarantined));
    assert!(!b.restore(&listed, true).await.knows_base);

    // Without the snapshot itself it is not known what has to stay.
    let (meta, _) = backup
        .iter()
        .find(|(meta, _)| meta.key == quarantined)
        .unwrap();
    lab.put_back(meta, b"damaged").await;
    let err = lab.gc().await.unwrap_err();
    assert!(matches!(err, SpaceError::GcStopped { .. }), "{err}");
    a.stop().await;
    b.stop().await;
}

/// A host with an edit in quarantine, whose other file was gone from the bucket by then.
async fn fenced_late(seed: u8, loses: impl AsyncFnOnce(&Lab)) -> (Arc<Lab>, Host, Host) {
    let lab = Lab::new(seed).await;
    let (mut a, b) = (lab.host().await, lab.host().await);
    a.hold(false).await;
    a.write("agent-1/dropped", &content(1)).await;
    a.flush().await.unwrap();
    a.write("agent-1/edited", &content(2)).await;
    a.flush().await.unwrap();
    a.rehydrate().await;
    lab.clock.advance(2 * DAY);
    b.hold(true).await;
    b.remove("agent-1/dropped").await;
    b.flush().await.unwrap();
    loses(&lab).await;
    a.write("agent-1/edited", &content(12)).await;
    let err = a.flush().await.unwrap_err();
    assert!(matches!(err, SpaceError::LeaseFenced { .. }), "{err}");
    (lab, a, b)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_lost_file_without_edits_is_not_needed() {
    let lose = async |lab: &Lab| lab.delete(&lab.packlet_with(&content(1)).await).await;
    let (_lab, a, b) = fenced_late(0xD8, lose).await;
    let listed = b.listed().await;
    assert_eq!(listed.content, QuarantineContent::Edits);
    assert_eq!((listed.files, listed.edited), (Some(2), Some(1)));
    let done = b.restore(&listed, false).await;
    assert_eq!((done.written, done.total()), (1, 1));
    assert_eq!(b.read("agent-1/edited").await, Some(content(12)));
    a.stop().await;
    b.stop().await;
}

/// A file that was not edited can be gone if the host learned late that it had lost the workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn files_without_edits_may_be_missing() {
    let collect = async |lab: &Lab| {
        lab.clock.advance(2 * DAY);
        lab.gc().await.unwrap();
    };
    let (_lab, a, b) = Box::pin(fenced_late(0xC8, collect)).await;
    // The base went before there was a record that names it.
    let listed = b.listed().await;
    assert_eq!(listed.content, QuarantineContent::Incomplete);
    assert_eq!((listed.files, listed.edited), (Some(2), None));
    let report = b.restore(&listed, true).await;
    assert!(!report.knows_base);
    let expected = [("dropped", "missing"), ("edited", "edited.conflict-*")];
    let expected = expected.map(|(path, outcome)| (path.to_owned(), outcome.to_owned()));
    assert_eq!(outcomes(&report), expected);
    assert_eq!(b.restore(&listed, false).await.files, report.files);
    let copy = format!("agent-1/edited.conflict-{}", listed.id.host.short_hex());
    assert_eq!(b.read(&copy).await, Some(content(12)));
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deleting_the_last_quarantine_frees_the_store() {
    let (lab, mut a, b) = fenced(0xC9).await;
    let listed = a.listed().await;
    // A second one.
    a.hold(true).await;
    a.write("agent-1/again", &content(50)).await;
    b.hold(true).await;
    a.flush().await.unwrap_err();
    let all = a.own().await;
    assert_eq!(all.len(), 2);
    assert_eq!(all[0], listed);
    let digest = all[1].stored.as_ref().unwrap().snapshot;
    let refused = a.delete(&listed.id, Some(digest)).await;
    assert!(is_conflict_of(&refused, "replaced"), "{refused:?}");
    let refused = a.delete(&listed.id, None).await;
    assert!(is_conflict_of(&refused, "not listed"), "{refused:?}");
    assert_eq!(a.own().await, all);

    let records = lab.keys("quarantine/").await.len();
    assert_eq!(a.delete_listed(&listed).await, SpaceIpcResponse::Ok);
    assert_eq!(a.own().await, all[1..]);
    assert_eq!(a.quarantined_files().await.len(), 1);
    assert_eq!(lab.keys("quarantine/").await.len(), records - 1);
    let gone = a.delete_listed(&listed).await;
    assert_eq!(code_of(&gone), SpaceIpcErrorCode::NotFound);
    assert!(a.is_store_kept().await);
    a.daemon.take().unwrap().shutdown().await.unwrap();
    a.start().await;
    assert_eq!(a.own().await, all[1..]);
    assert_eq!(a.delete_listed(&all[1]).await, SpaceIpcResponse::Ok);
    assert_eq!(a.quarantined_files().await, Vec::<Files>::new());
    assert!(!a.is_store_kept().await);
    a.stop().await;
    b.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deletion_that_was_cut_short_can_be_repeated() {
    let (lab, a, b) = fenced(0xCA).await;
    let listed = a.listed().await;
    a.line.before_each(|request| async move {
        if request.op == Op::Delete {
            Act::Fail
        } else {
            Act::Go
        }
    });
    assert_eq!(
        code_of(&a.delete_listed(&listed).await),
        SpaceIpcErrorCode::Io
    );
    a.line.clear();
    assert_eq!(a.listed().await, listed);
    a.line.before_each(|request| async move {
        if request.op == Op::Delete {
            Act::LoseAnswer
        } else {
            Act::Go
        }
    });
    assert_eq!(
        code_of(&a.delete_listed(&listed).await),
        SpaceIpcErrorCode::Io
    );
    a.line.clear();
    assert_eq!(lab.keys("quarantine/").await, Vec::<String>::new());
    // The tree is still here, and its files were counted.
    let left = a.listed().await;
    assert!(left.is_local && left.stored.is_none());
    assert_eq!((left.files, left.bytes), (listed.files, listed.bytes));
    assert_eq!(left.content, QuarantineContent::Unknown);
    b.stop().await;
    a.hold(true).await;
    let refused = a.ask_restore(&listed, "agent-1", false).await;
    assert_eq!(code_of(&refused), SpaceIpcErrorCode::NotFound);
    assert_eq!(a.delete_listed(&left).await, SpaceIpcResponse::Ok);
    assert_eq!(a.list().await.quarantines, []);
    assert!(!a.is_store_kept().await);
    a.stop().await;
}

/// The other host may be the only one that knows of its edits, so not everybody decides on them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_may_delete_the_quarantine_of_another_host() {
    let (lab, a, b) = fenced(0xCB).await;
    let listed = b.listed().await;
    let mut limited = lab.idle_host().await;
    limited.limited_to = vec![lab.ws.clone()];
    limited.start().await;
    assert_eq!(limited.listed().await, listed);
    let refused = limited.delete_listed(&listed).await;
    assert_eq!(code_of(&refused), SpaceIpcErrorCode::Unauthorized);
    assert_eq!(b.listed().await, listed);
    assert_eq!(b.delete_listed(&listed).await, SpaceIpcResponse::Ok);
    assert_eq!(b.list().await.quarantines, []);
    // The host that made the edits still has them.
    let left = a.listed().await;
    assert!(left.is_own && left.is_local && left.stored.is_none());
    assert_eq!(a.quarantined_files().await.len(), 1);
    assert!(a.is_store_kept().await);
    for host in [a, b, limited] {
        host.stop().await;
    }
}

/// A grant for one workspace is enough for the quarantines of that one, and of no other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_limited_grant_covers_its_own_quarantines_only() {
    let lab = Lab::new(0xCC).await;
    let mut a = lab.idle_host().await;
    a.limited_to = vec![lab.ws.clone()];
    a.start().await;
    let b = lab.host().await;
    a.hold(false).await;
    a.write("agent-1/ours", &content(1)).await;
    b.hold(true).await;
    a.flush().await.unwrap_err();
    let listed = a.listed().await;
    a.limited_to = vec![WorkspaceName::new("agent-2").unwrap()];
    assert_eq!(a.deliver_grant().await, SpaceIpcResponse::Ok);
    for refused in [
        a.ask_restore(&listed, "agent-1", false).await,
        a.delete_listed(&listed).await,
    ] {
        assert_eq!(code_of(&refused), SpaceIpcErrorCode::Unauthorized);
    }
    a.limited_to = vec![lab.ws.clone()];
    assert_eq!(a.deliver_grant().await, SpaceIpcResponse::Ok);
    a.hold(true).await;
    assert_eq!(a.restore(&listed, false).await.written, 1);
    assert_eq!(a.delete_listed(&listed).await, SpaceIpcResponse::Ok);
    a.stop().await;
    b.stop().await;
}

/// A record that cannot be read is not a quarantine that is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_records_are_named_and_pages_go_on_after_the_last_entry() {
    let (lab, a, b) = fenced(0xCD).await;
    let key = format!("quarantine/{:064x}.sealed", 1);
    let any = PutCondition::Unconditional;
    lab.disk.put(&key, b"noise".to_vec(), any).await.unwrap();
    let all = a.list().await;
    assert_eq!((all.quarantines.len(), all.refused), (1, vec![key]));
    let id = all.quarantines[0].id.clone();
    let ask = |name, after| {
        a.ipc(SpaceIpcRequest::ListQuarantines {
            ipc_version: IPC_VERSION_V1,
            name,
            after,
        })
    };
    let count = |response| match response {
        SpaceIpcResponse::Quarantines { quarantines, .. } => quarantines.len(),
        other => panic!("expected quarantines, got {other:?}"),
    };
    assert_eq!(count(ask(None, Some(id.clone())).await), 0);
    assert_eq!(count(ask(Some(id.name.clone()), None).await), 1);
    let other = "agent-1@epoch-2".parse().unwrap();
    assert_eq!(count(ask(Some(other), None).await), 0);
    a.stop().await;
    b.stop().await;
}

/// The other host takes the workspace again before the restore, or while it fetches files.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restore_into_a_lost_workspace_changes_nothing_or_ends_in_quarantine() {
    for (seed, is_late) in [(0xCE, false), (0xCF, true)] {
        let (lab, a, b) = fenced(seed).await;
        let listed = a.listed().await;
        a.hold(true).await;
        let b = Arc::new(b);
        if is_late {
            let snapshot = listed.stored.as_ref().unwrap().snapshot;
            let key = s3_keys::snapshot(&snapshot);
            let taker = Mutex::new(Some(Arc::clone(&b)));
            a.line.before_each(move |request| {
                let is_due = request.key == key;
                let taker = is_due.then(|| taker.lock().unwrap().take()).flatten();
                async move {
                    if let Some(taker) = taker {
                        taker.hold(true).await;
                    }
                    Act::Go
                }
            });
        } else {
            b.hold(true).await;
        }
        let fenced = a.ask_restore(&listed, "agent-1", false).await;
        assert_eq!(code_of(&fenced), SpaceIpcErrorCode::Fenced, "{fenced:?}");
        a.line.clear();
        let all = a.own().await;
        assert_eq!(all[0], listed);
        let edited: Vec<_> = all[1..].iter().map(|one| one.edited).collect();
        assert_eq!(edited, [Some(if is_late { 5 } else { 0 })]);
        let theirs = lab.committed_files().await.unwrap();
        assert_eq!(theirs["ours"], content(2));
        let refused = a.ask_restore(&listed, "agent-1", false).await;
        assert_eq!(code_of(&refused), SpaceIpcErrorCode::Fenced);
        assert_eq!(a.own().await, all);
        a.stop().await;
        let b = Arc::into_inner(b).expect("nobody else has it");
        b.stop().await;
    }
}

/// Bringing the content of a large quarantine here can take long. Edits of the workspace are still
/// stored meanwhile, and count when the files get their names.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn edits_are_stored_while_a_restore_fetches_files() {
    let (lab, a, b) = fenced(0xE5).await;
    let listed = b.listed().await;
    let reached = Arc::new(Notify::new());
    let (go_on, may_go_on) = watch::channel(false);
    let stalled = Arc::clone(&reached);
    let stored = lab.keys("packlets/").await;
    b.line.before_each(move |request| {
        // A flush reads what it has uploaded itself.
        let is_content = matches!(request.op, Op::Get | Op::Range) && stored.contains(&request.key);
        let (reached, mut may_go_on) = (Arc::clone(&stalled), may_go_on.clone());
        async move {
            // Repetitions wait too, so the restore cannot get past this.
            if is_content {
                reached.notify_one();
                may_go_on.wait_for(|may| *may).await.unwrap();
            }
            Act::Go
        }
    });
    let is_under_way = async || {
        let answer = b.progress(&listed).await;
        matches!(answer, SpaceIpcResponse::RestoreProgress { .. })
    };
    assert!(!is_under_way().await);
    let edit = async {
        reached.notified().await;
        let expected = SpaceIpcResponse::RestoreProgress {
            state: RestoreState::Copying,
            done_bytes: 0,
            total_bytes: 4 * content(1).len() as u64,
        };
        assert_eq!(b.progress(&listed).await, expected);
        b.write("agent-1/ours", &content(41)).await;
        let flushed = tokio::time::timeout(PATIENCE, b.flush()).await;
        flushed.expect("the restore does not hold it up").unwrap();
        assert_eq!(lab.committed_files().await.unwrap()["ours"], content(41));
        go_on.send(true).unwrap();
    };
    let (report, ()) = tokio::join!(b.restore(&listed, false), edit);
    assert!(!is_under_way().await);
    let files = b.files().await;
    assert_eq!(files["ours"], content(41));
    let copy = format!("ours.conflict-{}", listed.id.host.short_hex());
    assert_eq!(files[&copy], content(22));
    assert_eq!((report.written, report.beside), (2, 3));
    assert_eq!(lab.committed_files().await.unwrap(), files);
    a.stop().await;
    b.stop().await;
}

/// Several users of a host can do the same at once. The second restore finds the files of the
/// first, and a deletion meanwhile takes nothing from the workspace.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn requests_for_one_quarantine_at_the_same_time_lose_nothing() {
    for (seed, is_deleted) in [(0xE6, false), (0xE7, true)] {
        let (lab, a, b) = fenced(seed).await;
        let listed = b.listed().await;
        let deleted = async {
            if is_deleted {
                assert_eq!(b.delete_listed(&listed).await, SpaceIpcResponse::Ok);
            }
        };
        let (one, other, ()) = tokio::join!(
            b.ask_restore(&listed, "agent-1", false),
            b.ask_restore(&listed, "agent-1", false),
            deleted
        );
        let mut done = Vec::new();
        for answer in [one, other] {
            match answer {
                SpaceIpcResponse::QuarantineRestored { report } => done.push(report),
                refused => {
                    assert!(is_deleted, "{refused:?}");
                    assert_eq!(code_of(&refused), SpaceIpcErrorCode::NotFound);
                }
            }
        }
        let files = b.files().await;
        let copies = files.keys().filter(|path| path.contains(".conflict-"));
        if done.is_empty() {
            assert_eq!(copies.count(), 0);
        } else {
            assert_eq!(copies.count(), 2);
            let written: u64 = done.iter().map(|report| report.written).sum();
            assert_eq!(written, 3);
        }
        b.flush().await.unwrap();
        assert_eq!(lab.committed_files().await.unwrap(), files);
        a.stop().await;
        b.stop().await;
    }
}

/// The host that made the edits has them on its disk, and asks nobody for them. So they come back
/// even if the bucket has lost them, and are in it again afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_restores_its_own_edits_from_its_disk() {
    let (lab, a, b) = fenced(0xF9).await;
    let listed = a.listed().await;
    // Nor would the other one send them.
    b.stop().await;
    a.hold(true).await;
    let edits = [(22, "ours"), (23, "both"), (26, "new"), (27, "deep")];
    for (seed, _) in edits {
        // Files that were edited after one flush are in one packlet.
        if lab
            .chunks()
            .await
            .contains_key(&Blake3Digest::hash(&content(seed)))
        {
            lab.delete(&lab.packlet_with(&content(seed)).await).await;
        }
    }
    assert_eq!(a.restore(&listed, true).await.missing, 0);
    let report = a.restore(&listed, false).await;
    assert_eq!((report.missing, report.not_stored.as_ref()), (0, None));
    let files = a.files().await;
    for (seed, name) in edits {
        assert!(files.values().any(|file| *file == content(seed)), "{name}");
    }
    assert_eq!(lab.committed_files().await.unwrap(), files);
    a.stop().await;
}

/// The files of a quarantine come side by side, and leave places for what programs read.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_host_reads_a_quarantine_with_many_requests_at_once() {
    const FILES: u64 = 150;
    let lab = Lab::new(0xFA).await;
    let (a, b) = (lab.host().await, lab.host().await);
    a.hold(false).await;
    a.write("agent-1/first", b"1").await;
    a.flush().await.unwrap();
    b.hold(true).await;
    // Large enough that a request brings one of them.
    let large = |seed| {
        (0..13)
            .flat_map(|part| content(100 * seed + part))
            .collect::<Vec<u8>>()
    };
    for seed in 1..=FILES {
        a.write(&format!("agent-1/{seed}"), &large(seed)).await;
    }
    a.flush().await.unwrap_err();
    a.stop().await;
    let listed = b.listed().await;
    let most = delay_requests(&b, Duration::from_millis(100));
    let report = b.restore(&listed, false).await;
    assert_eq!((report.written, report.is_complete()), (FILES, true));
    let most = most.load(Ordering::SeqCst);
    // A chunk that is waited for need not wait for one of the places for prefetch.
    let bound = HYDRATION_PREFETCH_INFLIGHT_MAX + RESTORE_FETCHES_MAX;
    assert!(most >= HYDRATION_PREFETCH_INFLIGHT_MAX, "{most}");
    assert!(most <= bound, "{most} of {bound}");
    b.stop().await;
}

impl Host {
    /// How far the restore to `agent-1` is.
    async fn progress(&self, of: &QuarantineInfo) -> SpaceIpcResponse {
        self.ipc(SpaceIpcRequest::RestoreProgress {
            ipc_version: IPC_VERSION_V1,
            id: of.id.clone(),
            workspace: WorkspaceName::new("agent-1").unwrap(),
        })
        .await
    }

    /// Quarantines that the status names as not restored.
    async fn unrestored(&self) -> Vec<String> {
        let ipc_version = IPC_VERSION_V1;
        match self.ipc(SpaceIpcRequest::Status { ipc_version }).await {
            SpaceIpcResponse::Status {
                quarantines: Some(all),
                ..
            } => {
                assert_eq!(all.names.len() as u64, all.count);
                all.names.iter().map(ToString::to_string).collect()
            }
            other => panic!("expected a status with quarantines, got {other:?}"),
        }
    }
}

/// Only this host is told of it, until everything is back, and also after a restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_status_names_a_quarantine_until_it_is_restored() {
    let (lab, mut a, b) = fenced(0xF6).await;
    let listed = a.listed().await;
    let name = [listed.id.name.to_string()];
    assert_eq!(a.unrestored().await, name);
    assert_eq!(b.unrestored().await, [""; 0]);
    // What another host restores does not say that this one has it.
    let side = WorkspaceName::new("side").unwrap();
    assert_eq!(b.attach(&side, false).await, SpaceIpcResponse::Ok);
    let restored = b.ask_restore(&listed, "side", false).await;
    assert!(matches!(
        restored,
        SpaceIpcResponse::QuarantineRestored { .. }
    ));
    assert_eq!(a.unrestored().await, name);

    a.hold(true).await;
    a.restore(&listed, true).await;
    assert_eq!(a.unrestored().await, name);
    a.crash().await;
    a.start().await;
    a.hold(false).await;
    assert_eq!(a.unrestored().await, name);

    // A restore that is not stored leaves the only copy in the workspace of this host.
    a.line.before_each(|request| async move {
        if request.op == Op::Put {
            Act::Fail
        } else {
            Act::Go
        }
    });
    assert!(a.restore(&listed, false).await.not_stored.is_some());
    assert_eq!(a.unrestored().await, name);
    a.line.clear();
    assert!(a.restore(&listed, false).await.is_complete());
    assert_eq!(a.unrestored().await, [""; 0]);
    a.deliver_grant().await;
    assert_eq!(a.unrestored().await, [""; 0]);
    assert_eq!(a.listed().await.id, listed.id);
    a.stop().await;
    b.stop().await;
    drop(lab);
}

/// How long a restore takes if each request to the bucket takes `COST_DELAY_MS`, on the host that
/// has the quarantine and on another one:
///
/// ```text
/// cargo test -p space-daemon --test daemon_e2e cost_of_a_restore -- --ignored --nocapture
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement"]
async fn cost_of_a_restore() {
    tokio::join!(cost_of_one_restore(true), cost_of_one_restore(false));
}

#[allow(clippy::print_stdout)] // The measurement is what this prints.
async fn cost_of_one_restore(is_own: bool) {
    let delay = Duration::from_millis(setting("DELAY_MS", 236));
    let large: usize = setting("LARGE_MIB", 8);
    let small: usize = setting("SMALL_FILES", 128);
    let lab = Lab::new(if is_own { 0xF7 } else { 0xF8 }).await;
    let (a, b) = (lab.host().await, lab.host().await);
    a.hold(false).await;
    a.write("agent-1/first", b"1").await;
    a.flush().await.unwrap();
    b.hold(true).await;
    let mut random = Random(7);
    let mut bytes = |len: usize| -> Vec<u8> {
        let words = (0..len / 8).flat_map(|_| random.below(u64::MAX).to_le_bytes());
        words.collect()
    };
    a.write("agent-1/large", &bytes(large << 20)).await;
    for number in 0..small {
        let path = format!("agent-1/small/{number}");
        a.write(&path, &bytes(16 << 10)).await;
    }
    a.flush().await.unwrap_err();
    let listed = b.listed().await;
    let (host, other) = if is_own { (a, b) } else { (b, a) };
    host.hold(true).await;
    // Or it could send what it has.
    other.stop().await;
    let most = delay_requests(&host, delay);
    let begun = Instant::now();
    let report = host.restore(&listed, false).await;
    println!(
        "{} MiB on {} host: {} files in {:.1?}, {} range requests, at most {} at once",
        listed.bytes.unwrap() >> 20,
        if is_own { "their own" } else { "another" },
        report.written,
        begun.elapsed(),
        host.line.count(Op::Range, "packlets/"),
        most.load(Ordering::SeqCst)
    );
    assert!(report.is_complete(), "{report:?}");
    host.line.clear();
    host.stop().await;
}

/// Have each request of `host` take `delay`, and count the most of them at the same time.
fn delay_requests(host: &Host, delay: Duration) -> Arc<AtomicUsize> {
    let running = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let top = Arc::clone(&most);
    host.line.before_each(move |_| {
        let (now, top) = (Arc::clone(&running), Arc::clone(&top));
        async move {
            top.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            sleep(delay).await;
            now.fetch_sub(1, Ordering::SeqCst);
            Act::Go
        }
    });
    most
}

/// The disk can have lost or damaged what the tree of a quarantine has. That is neither restored nor
/// taken for the content of the edit, by a dry run either.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_that_is_damaged_in_the_quarantine_comes_from_the_bucket() {
    let (lab, a, b) = fenced(0xFB).await;
    let listed = a.listed().await;
    b.stop().await;
    a.hold(true).await;
    let vfs = a.daemon().daemon().vfs().await.unwrap();
    for name in ["new", "ours"] {
        // The size is the same.
        let path = format!("ws/.quarantine/{}/{name}", listed.id.name);
        let new = NewFile {
            mode: 0o644,
            mtime_ns: 1,
            payload: InodePayload::SingleChunk {
                blake3: Blake3Digest::hash(&content(99)),
            },
            manifest: None,
        };
        let mut damaged = vfs.begin_object().unwrap();
        vfs.append_object(&mut damaged, &content(99)).unwrap();
        vfs.change_shared(|change| {
            change.remove(&path)?;
            change.put_object(&path, &damaged, new)?;
            Ok(Some(()))
        })
        .unwrap();
    }
    // While the bucket has lost the edits, those that are whole here come back.
    let packlet = lab.packlet_with(&content(26)).await;
    let stored = lab.disk.get(&packlet).await.unwrap().unwrap().bytes;
    lab.delete(&packlet).await;
    let preview = a.restore(&listed, true).await;
    let done = a.restore(&listed, false).await;
    assert_eq!((&done.files, done.missing), (&preview.files, 2));
    let missing = [("new", "missing"), ("ours", "missing")];
    let missing = missing.map(|(path, outcome)| (path.to_owned(), outcome.to_owned()));
    assert!(missing.iter().all(|one| outcomes(&done).contains(one)));
    assert_eq!(a.unrestored().await, [listed.id.name.to_string()]);

    let any = PutCondition::Unconditional;
    lab.disk.put(&packlet, stored, any).await.unwrap();
    let done = a.restore(&listed, false).await;
    assert_eq!((done.missing, done.is_complete()), (0, true));
    let files = a.files().await;
    for seed in [22, 23, 26, 27] {
        assert!(files.values().any(|file| *file == content(seed)), "{seed}");
    }
    assert!(files.values().all(|file| *file != content(99)));
    a.stop().await;
}

/// Ahead of what they need, all files together ask for so many chunks and no more, or the cache
/// drops some before they are used.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn large_files_share_the_chunks_that_are_asked_for_ahead() {
    const FILES: usize = 4;
    let lab = Lab::new(0xFC).await;
    let (a, b) = (lab.host().await, lab.host().await);
    a.hold(false).await;
    a.write("agent-1/first", b"1").await;
    a.flush().await.unwrap();
    b.hold(true).await;
    let mut random = Random(11);
    for number in 0..FILES {
        let words = (0..5 << 17).flat_map(|_| random.below(u64::MAX).to_le_bytes());
        a.write(&format!("agent-1/{number}"), &words.collect::<Vec<u8>>())
            .await;
    }
    a.flush().await.unwrap_err();
    a.stop().await;
    let listed = b.listed().await;
    delay_requests(&b, Duration::from_millis(50));
    let vfs = b.daemon().daemon().vfs().await.unwrap();
    let most = AtomicUsize::new(0);
    let looking = async {
        loop {
            most.fetch_max(vfs.flights().len(), Ordering::SeqCst);
            sleep(Duration::from_millis(2)).await;
        }
    };
    let report = tokio::select! {
        report = b.restore(&listed, false) => report,
        () = looking => unreachable!(),
    };
    assert_eq!((report.written, report.is_complete()), (FILES as u64, true));
    let (most, ahead) = (most.load(Ordering::SeqCst), RESTORE_CHUNKS_AHEAD);
    assert!(most <= ahead + RESTORE_FETCHES_MAX, "{most} of {ahead}");
    assert!(most >= ahead / 2, "{most} of {ahead}");
    b.stop().await;
}

/// Whoever has to make room asks for the status first, and that changes nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_status_names_a_quarantine_although_the_volume_is_full() {
    if !can_mount() {
        return;
    }
    let volume = Volume::mounted().await;
    let lab = Lab::new(0xFD).await;
    let (mut a, b) = (lab.idle_host().await, lab.host().await);
    std::os::unix::fs::symlink(volume.path(), a.node.state_dir()).unwrap();
    a.start().await;
    fence(&lab, &a, &b).await;
    fill(&volume.path().join("other"));
    assert_eq!(a.unrestored().await, ["agent-1@epoch-1"]);
    a.stop().await;
    b.stop().await;
}
