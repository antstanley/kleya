use super::*;
use crate::{
    flights::{ColdReadPolicy, OfflineChunkHydrator},
    proto::{CreateHow3, NfsTime3},
    storage::EncryptedLocalStore,
};
use space_core::{
    limits::{FILE_BYTES_MAX, REFUSED_WRITES_MAX},
    model::SpaceName,
};
use std::sync::Arc;

const SECOND_NAME_OF_A_CLIENT: &str = ".nfs000000000000002a00000001";

struct Bench {
    dir: tempfile::TempDir,
    vfs: SpaceVfs,
}

impl Bench {
    /// A Space with two workspaces that this host holds.
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = EncryptedLocalStore::open(dir.path(), [7; 32], 1 << 20).unwrap();
        let hydrator = Arc::new(OfflineChunkHydrator);
        let policy = ColdReadPolicy::default();
        let space = SpaceName::new("work").unwrap();
        let vfs = SpaceVfs::new(space, Arc::new(store), hydrator, policy).unwrap();
        for workspace in ["dev", "other"] {
            vfs.activate_workspace_lease(&name(workspace)).unwrap();
        }
        Self { dir, vfs }
    }

    fn dir(&self, path: &str) -> u64 {
        self.vfs.lookup_rel_path(path).unwrap().unwrap()
    }

    async fn create(&self, path: &str) -> u64 {
        let (dir, name) = path.rsplit_once('/').unwrap();
        let how = CreateHow3::Unchecked(SAttr3::default());
        let made = self.vfs.create(self.dir(dir), name, how).await.unwrap();
        made.ino
    }

    async fn write(&self, ino: u64, offset: u64, data: &[u8]) -> Result<(), NfsStat3> {
        let written = self.vfs.write(ino, offset, data).await;
        written.map(drop).map_err(|(stat, _)| stat)
    }

    /// A file at `path` to which a write was refused because it would be too large.
    async fn refused(&self, path: &str) -> u64 {
        let ino = self.create(path).await;
        let written = self.write(ino, FILE_BYTES_MAX, b"1").await;
        assert_eq!(written, Err(NfsStat3::FBig));
        ino
    }

    /// Lose what is written to `ino` before it is synced, so that the next sync fails.
    async fn fail_the_disk(&self, ino: u64) {
        let store = self.vfs.store();
        let extents = || -> Vec<_> {
            let files = std::fs::read_dir(store.upper_dir()).unwrap();
            files.map(|file| file.unwrap().path()).collect()
        };
        let lost = self.dir.path().join("lost");
        loop {
            store.sync().unwrap();
            let synced = extents();
            self.write(ino, 0, b"1").await.unwrap();
            let written = extents();
            let unsynced = written.iter().find(|file| !synced.contains(file)).unwrap();
            std::fs::rename(unsynced, &lost).unwrap();
            if store.sync().is_err() {
                return;
            }
            // The store had synced it by itself before that.
            std::fs::rename(&lost, unsynced).unwrap();
        }
    }

    fn paths(&self) -> Vec<String> {
        let list = self.vfs.refused_writes();
        assert_eq!(list.left_out, 0);
        list.writes.into_iter().map(|write| write.path).collect()
    }

    fn unreported(&self, workspace: Option<&str>) -> Unreported {
        let workspace = workspace.map(name);
        self.vfs.unreported_writes(workspace.as_ref())
    }
}

type Result<T, E> = std::result::Result<T, E>;

fn name(workspace: &str) -> WorkspaceName {
    WorkspaceName::new(workspace).unwrap()
}

fn sized(size: u64) -> SAttr3 {
    SAttr3 {
        size: Some(size),
        ..SAttr3::default()
    }
}

#[tokio::test]
async fn an_entry_says_which_file_and_why() {
    let bench = Bench::new();
    let file = bench.create("ws/dev/a.txt").await;
    bench.write(file, 0, b"fine").await.unwrap();
    assert!(bench.vfs.refused_writes().is_empty());
    assert!(!bench.vfs.refused_files().take_refused());

    assert_eq!(
        bench.write(file, FILE_BYTES_MAX, b"1").await,
        Err(NfsStat3::FBig)
    );
    bench.vfs.fence_workspace(&name("dev"));
    assert_eq!(bench.write(file, 0, b"late").await, Err(NfsStat3::RoFs));
    let list = bench.vfs.refused_writes();
    let write = &list.writes[0];
    assert_eq!((list.count(), write.path.as_str()), (1, "ws/dev/a.txt"));
    assert_eq!(write.workspace, Some(name("dev")));
    assert_eq!(
        (write.reason, write.count),
        (RefusedWriteReason::ReadOnly, 2)
    );
    let now = bench.vfs.store.next_monotonic_ns() / NANOS_PER_SECOND;
    assert!(write.first_at <= write.last_at && write.last_at <= now);
    assert!(write.first_at + 60 > now, "Unix seconds");
}

/// The largest file and the first byte beyond it.
/// After a failed sync the store takes nothing, whichever file it is.
#[tokio::test]
async fn a_failed_write_is_about_its_file_only_while_the_store_works() {
    let bench = Bench::new();
    let (first, second) = (
        bench.create("ws/dev/a").await,
        bench.create("ws/dev/b").await,
    );
    let nothing = WccData {
        before: None,
        after: None,
    };
    let note = |ino, stat| bench.vfs.note_write(ino, &Err((stat, nothing)));
    note(first, NfsStat3::Io);
    assert_eq!(bench.paths(), ["ws/dev/a"]);

    bench.fail_the_disk(second).await;
    note(second, NfsStat3::Io);
    assert_eq!(bench.paths(), ["ws/dev/a"]);
    note(second, NfsStat3::FBig);
    assert_eq!(bench.paths().len(), 2);
}

#[tokio::test]
async fn a_file_may_be_as_large_as_the_limit() {
    let bench = Bench::new();
    for (end, refused) in [
        (FILE_BYTES_MAX - 1, 0),
        (FILE_BYTES_MAX, 0),
        (FILE_BYTES_MAX + 1, 1),
    ] {
        let file = bench.create(&format!("ws/dev/{end}")).await;
        let written = bench.write(file, end - 1, b"1").await;
        assert_eq!(written.is_err(), refused == 1, "{end}");
        assert_eq!(bench.paths().len(), refused, "{end}");
    }
    let list = bench.vfs.refused_writes();
    assert_eq!(list.writes[0].reason, RefusedWriteReason::TooLarge);
}

#[tokio::test]
async fn an_entry_goes_with_its_content_and_follows_the_name() {
    let bench = Bench::new();
    let dir = bench.dir("ws/dev");
    for path in ["deleted", "emptied", "replaced", "renamed", "shortened"] {
        bench.refused(&format!("ws/dev/{path}")).await;
    }
    assert_eq!(bench.paths().len(), 5);
    bench.vfs.remove(dir, "deleted").await.unwrap();
    let emptied = bench.dir("ws/dev/emptied");
    bench.vfs.setattr(emptied, sized(0), None).await.unwrap();
    bench.create("ws/dev/new").await;
    let replaced = bench.vfs.rename(dir, "new", dir, "replaced");
    replaced.unwrap();
    // It still lacks something.
    let shortened = bench.dir("ws/dev/shortened");
    bench.vfs.setattr(shortened, sized(1), None).await.unwrap();
    bench.vfs.rename(dir, "renamed", dir, "moved").unwrap();
    assert_eq!(bench.paths(), ["ws/dev/shortened", "ws/dev/moved"]);

    // Its directory can be renamed as well, and be taken to another workspace.
    let made = bench.vfs.mkdir(dir, "sub", SAttr3::default()).unwrap();
    bench.vfs.rename(dir, "moved", made.ino, "deep").unwrap();
    let other = bench.dir("ws/other");
    bench.vfs.rename(dir, "sub", other, "sub").unwrap();
    let list = bench.vfs.refused_writes();
    assert_eq!(list.writes[1].path, "ws/other/sub/deep");
    assert_eq!(list.writes[1].workspace, Some(name("other")));
}

#[tokio::test]
async fn a_file_that_is_created_anew_is_emptied() {
    let bench = Bench::new();
    bench.refused("ws/dev/a").await;
    let dir = bench.dir("ws/dev");
    let how = CreateHow3::Unchecked(sized(0));
    bench.vfs.create(dir, "a", how).await.unwrap();
    assert_eq!(bench.paths(), Vec::<String>::new());
    // Opening a file for writing without emptying it changes nothing.
    bench.refused("ws/dev/a").await;
    bench.create("ws/dev/a").await;
    assert_eq!(bench.paths(), ["ws/dev/a"]);
}

/// Linux does not ask for a size if the file has it already.
#[tokio::test]
async fn an_empty_file_is_emptied_by_its_modification_time() {
    let bench = Bench::new();
    let file = bench.refused("ws/dev/a").await;
    let now = SAttr3 {
        mtime: Some(None),
        ..SAttr3::default()
    };
    let at = Some(Some(NfsTime3::from_nanos(1)));
    for other in [
        SAttr3 {
            atime: Some(None),
            ..now
        },
        SAttr3 {
            mode: Some(0o600),
            ..now
        },
        SAttr3 { mtime: at, ..now },
    ] {
        bench.vfs.setattr(file, other, None).await.unwrap();
        assert_eq!(bench.paths(), ["ws/dev/a"], "{other:?}");
    }
    bench.write(file, 0, b"1").await.unwrap();
    bench.vfs.setattr(file, now, None).await.unwrap();
    assert_eq!(bench.paths(), ["ws/dev/a"], "it has content");
    bench.vfs.setattr(file, sized(0), None).await.unwrap();
    bench.write(file, FILE_BYTES_MAX, b"1").await.unwrap_err();
    bench.vfs.setattr(file, now, None).await.unwrap();
    assert_eq!(bench.paths(), Vec::<String>::new());
}

#[tokio::test]
async fn nobody_misses_what_a_deleted_file_lacks() {
    let bench = Bench::new();
    let dir = bench.dir("ws/dev");
    let deleted = bench.create("ws/dev/deleted").await;
    bench.vfs.remove(dir, "deleted").await.unwrap();
    assert_eq!(bench.write(deleted, 0, b"1").await, Err(NfsStat3::Stale));
    // A client renames a file that is still open instead.
    let open = bench.create("ws/dev/open").await;
    bench
        .vfs
        .rename(dir, "open", dir, SECOND_NAME_OF_A_CLIENT)
        .unwrap();
    bench.write(open, FILE_BYTES_MAX, b"1").await.unwrap_err();
    assert!(bench.vfs.refused_writes().is_empty());
    assert!(bench.vfs.refused_files().take_refused());

    // The same after the refusal.
    let late = bench.refused("ws/dev/late").await;
    bench
        .vfs
        .rename(dir, "late", dir, SECOND_NAME_OF_A_CLIENT)
        .unwrap();
    assert_eq!(bench.paths(), Vec::<String>::new());
    // With another name it can still be read.
    bench.vfs.link(late, dir, "linked").unwrap();
    assert_eq!(bench.paths(), ["ws/dev/linked"]);
}

#[tokio::test]
async fn a_command_about_a_workspace_reports_its_files_and_the_shared_ones() {
    let bench = Bench::new();
    let mine = bench.refused("ws/dev/a").await;
    bench.refused("ws/other/b").await;
    bench.refused("shared/c").await;
    let paths = |of: &Unreported| -> Vec<String> {
        of.files.writes.iter().map(|it| it.path.clone()).collect()
    };
    let of_dev = bench.unreported(Some("dev"));
    assert_eq!(paths(&of_dev), ["shared/c", "ws/dev/a"]);
    assert_eq!(bench.unreported(None).files.count(), 3);

    bench.vfs.mark_reported(&of_dev);
    assert!(bench.unreported(Some("dev")).files.is_empty());
    assert_eq!(paths(&bench.unreported(None)), ["ws/other/b"]);
    assert_eq!(bench.paths().len(), 3, "a report leaves the entries");
    // Another refusal has to be reported again.
    bench.write(mine, FILE_BYTES_MAX, b"1").await.unwrap_err();
    assert_eq!(paths(&bench.unreported(Some("dev"))), ["ws/dev/a"]);
}

#[test]
fn a_quarantine_is_in_no_workspace_and_concerns_only_the_whole_space() {
    let path = "ws/.quarantine/dev@epoch-3/a";
    assert_eq!(workspace_of(path), None);
    assert!(!concerns(path, Some(&name("dev"))));
    assert!(concerns(path, None));
    assert_eq!(workspace_of("ws/dev"), None, "the directory itself");
    assert_eq!(workspace_of("shared/ws/dev/a"), None);
    assert!(concerns("repo/.git/config", Some(&name("dev"))));
}

/// Also files that are only counted make a command fail.
#[tokio::test]
async fn files_without_an_entry_are_counted_and_reported() {
    let bench = Bench::new();
    for number in 0..REFUSED_WRITES_MAX {
        bench.refused(&format!("ws/dev/{number}")).await;
    }
    bench.vfs.mark_reported(&bench.unreported(None));
    bench.refused("ws/other/more").await;
    let list = bench.vfs.refused_writes();
    assert_eq!((list.writes.len(), list.left_out), (REFUSED_WRITES_MAX, 1));
    assert!(bench.unreported(Some("dev")).files.is_empty());
    let of_other = bench.unreported(Some("other"));
    assert_eq!(
        (of_other.files.writes.len(), of_other.files.left_out),
        (0, 1)
    );
    bench.vfs.mark_reported(&of_other);
    assert!(bench.unreported(None).files.is_empty());
    let other = bench.dir("ws/other");
    bench.vfs.remove(other, "more").await.unwrap();
    assert_eq!(bench.vfs.refused_writes().left_out, 0);
}
