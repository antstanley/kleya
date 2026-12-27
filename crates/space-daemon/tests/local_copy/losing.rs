//! A workspace that is given up while the daemon is about to copy it in.

use super::local_copy_support::{disk_dir, open_store};
use space_core::{
    model::{Blake3Digest, SpaceId, WorkspaceName},
    ports::SystemClock,
    SpaceError,
};
use space_daemon::local_copy::{
    keeper::{LocalCopy, Placed},
    record::{create_root, new_record, write_record},
};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::runtime::Runtime;

const LIMIT: Duration = Duration::from_secs(60);

fn new_copy(dir: &Path, workspace: &WorkspaceName) -> Arc<LocalCopy> {
    let id = Blake3Digest::hash(b"a Space").to_hex();
    let id: SpaceId = serde_json::from_value(serde_json::json!(id)).unwrap();
    let record = new_record(id, dir.join("copy")).unwrap();
    write_record(dir, &record).unwrap();
    create_root(&record).unwrap();
    let vfs = Arc::new(open_store(dir));
    vfs.activate_workspace_lease(workspace).unwrap();
    let copy = LocalCopy::new(record, dir.to_path_buf(), vfs, Arc::new(SystemClock));
    assert!(copy.add([workspace.clone()]));
    copy
}

/// A runtime whose only thread for work that blocks is busy until the sender is dropped.
fn with_busy_thread() -> (Runtime, std::sync::mpsc::Sender<()>) {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .max_blocking_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (release, released) = std::sync::mpsc::channel::<()>();
    runtime.spawn_blocking(move || released.recv().unwrap_err());
    (runtime, release)
}

/// The interrupt comes before the work that it is to end, and nothing repeats it.
#[test]
fn a_workspace_that_is_given_up_before_its_files_are_written_is_not_copied_in() {
    let dir = disk_dir();
    let workspace = WorkspaceName::new("dev").unwrap();
    let copy = new_copy(dir.path(), &workspace);
    let (runtime, release) = with_busy_thread();
    let placing = Arc::clone(&copy);
    let placing = runtime.spawn(async move { placing.place_next().await });
    let taking = runtime.block_on(async {
        // It has its turn, but no thread yet.
        while Arc::strong_count(&copy) < 3 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        copy.lose(&workspace, 1, LIMIT).await
    });
    let Err(SpaceError::Io(busy)) = taking else {
        panic!("{taking:?}");
    };
    assert_eq!(busy.kind(), std::io::ErrorKind::ResourceBusy);
    drop(release);
    let placed = runtime.block_on(placing).unwrap();
    assert!(matches!(placed, Some(Placed::Later)), "{placed:?}");
    assert!(!copy.has(&workspace) && !copy.is_copying(&workspace));
    assert!(!dir.path().join("copy/ws/dev").exists());
    // The takeover goes on with that.
    let taken = runtime.block_on(copy.lose(&workspace, 1, LIMIT));
    taken.unwrap();
}
