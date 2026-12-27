use super::*;
use crate::{
    flights::{ChunkHydrator, ColdReadPolicy, FetchIntent, OfflineChunkHydrator},
    proto::{access3, CreateHow3, NfsStat3, SAttr3},
    storage::EncryptedLocalStore,
    vfs::Staged,
};
use space_core::{
    artifacts::compare_keys,
    limits::{ARTIFACT_HEADS_SECONDS, ARTIFACT_KEY_BYTES_MAX, FILE_NAME_BYTES_MAX},
    model::{Blake3Digest, InodePayload, SpaceName, WorkspaceName},
};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::time::Instant;

/// What Linux calls an open file that is removed.
const REMOVED: &str = ".nfs000000000000001200000003";

/// A listing without artifacts.
const NONE: [(String, bool); 0] = [];

fn mount(dir: &Path) -> SpaceVfs {
    mount_with(dir, Arc::new(OfflineChunkHydrator))
}

fn mount_with(dir: &Path, hydrator: Arc<dyn ChunkHydrator>) -> SpaceVfs {
    let store = EncryptedLocalStore::open(dir, [7; 32], 1024 * 1024).unwrap();
    let name = SpaceName::new("work").unwrap();
    let vfs = SpaceVfs::new(name, Arc::new(store), hydrator, ColdReadPolicy::default()).unwrap();
    let workspace = WorkspaceName::new("main").unwrap();
    vfs.activate_workspace_lease(&workspace).unwrap();
    vfs
}

fn ino(vfs: &SpaceVfs, path: &str) -> u64 {
    let found = vfs.lookup_rel_path(path).unwrap();
    found.unwrap_or_else(|| panic!("there is no '{path}'"))
}

/// Number of the directory of `path`, and the name in it.
fn place<'a>(vfs: &SpaceVfs, path: &'a str) -> (u64, &'a str) {
    let (dir, name) = path.rsplit_once('/').unwrap();
    (ino(vfs, dir), name)
}

fn mkdir(vfs: &SpaceVfs, path: &str) {
    let (dir, name) = place(vfs, path);
    let _ = vfs.mkdir(dir, name, SAttr3::default()).unwrap();
}

async fn create(vfs: &SpaceVfs, path: &str) {
    create_with(vfs, path, b"content").await;
}

async fn create_with(vfs: &SpaceVfs, path: &str, content: &[u8]) {
    let (dir, name) = place(vfs, path);
    let how = CreateHow3::Unchecked(SAttr3::default());
    let made = vfs.create(dir, name, how).await.unwrap();
    let _ = vfs.write(made.ino, 0, content).await.unwrap();
}

fn rename(vfs: &SpaceVfs, from: &str, to: &str) -> Result<(), NfsStat3> {
    let ((from_dir, from), (to_dir, to)) = (place(vfs, from), place(vfs, to));
    let renamed = vfs.rename(from_dir, from, to_dir, to);
    renamed.map(|_| ()).map_err(|(stat, _, _)| stat)
}

async fn remove(vfs: &SpaceVfs, path: &str) -> Result<(), NfsStat3> {
    let (dir, name) = place(vfs, path);
    let removed = vfs.remove(dir, name).await;
    removed.map(|_| ()).map_err(|(stat, _)| stat)
}

/// Whether programs can still write to the file, which all three ways must agree on.
async fn is_writable(vfs: &SpaceVfs, path: &str) -> bool {
    let ino = ino(vfs, path);
    let (allowed, _) = vfs.access(ino, access3::MODIFY).unwrap();
    let written = vfs.write(ino, 0, b"CONTENT").await;
    if let Err((stat, _)) = &written {
        assert_eq!(*stat, NfsStat3::RoFs, "{path}");
    }
    assert_eq!(allowed == access3::MODIFY, written.is_ok(), "{path}");
    written.is_ok()
}

/// Every key, and whether it is published.
async fn listed(vfs: &SpaceVfs) -> Vec<(String, bool)> {
    let page = vfs.list_artifacts(None).await.unwrap();
    assert!(!page.more);
    let files = page.artifacts.into_iter();
    files.map(|file| (file.key, file.published)).collect()
}

fn published(key: &str) -> (String, bool) {
    (key.to_owned(), true)
}

fn unpublished(key: &str) -> (String, bool) {
    (key.to_owned(), false)
}

#[tokio::test]
async fn a_file_is_published_by_a_rename_and_not_by_writing_it() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    create(&vfs, "artifacts/direct").await;
    create(&vfs, "ws/main/report").await;
    create(&vfs, "artifacts/.kleya-publish-Ab3").await;
    assert_eq!(listed(&vfs).await, [unpublished("direct")]);
    mkdir(&vfs, "artifacts/ci");
    rename(&vfs, "ws/main/report", "artifacts/ci/report").unwrap();
    rename(&vfs, "artifacts/.kleya-publish-Ab3", "artifacts/ci/log").unwrap();
    let expected = [
        published("ci/log"),
        published("ci/report"),
        unpublished("direct"),
    ];
    assert_eq!(listed(&vfs).await, expected);
    assert!(is_writable(&vfs, "artifacts/direct").await);
    assert!(!is_writable(&vfs, "artifacts/ci/log").await);
    // It is published once it gets another name.
    rename(&vfs, "artifacts/direct", "artifacts/direct-2").unwrap();
    assert!(!is_writable(&vfs, "artifacts/direct-2").await);
    // A new version takes the place of a published one as a whole.
    create(&vfs, "artifacts/.kleya-publish-Cd4").await;
    rename(&vfs, "artifacts/.kleya-publish-Cd4", "artifacts/ci/log").unwrap();
    assert_eq!(listed(&vfs).await.len(), 3);
    assert!(!is_writable(&vfs, "artifacts/ci/log").await);
}

#[tokio::test]
async fn a_directory_is_published_with_every_file_in_it() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    mkdir(&vfs, "artifacts/.staging");
    mkdir(&vfs, "artifacts/.staging/bin");
    create(&vfs, "artifacts/.staging/bin/kleya").await;
    create(&vfs, "artifacts/.staging/notes").await;
    create(&vfs, &format!("artifacts/.staging/{REMOVED}")).await;
    let before = [
        unpublished(".staging/bin/kleya"),
        unpublished(".staging/notes"),
    ];
    assert_eq!(listed(&vfs).await, before);
    let changed = |path: &str| vfs.getattr(ino(&vfs, path)).unwrap().ctime;
    let known = changed("artifacts/.staging/bin/kleya");

    rename(&vfs, "artifacts/.staging", "artifacts/v1").unwrap();
    assert_eq!(
        listed(&vfs).await,
        [published("v1/bin/kleya"), published("v1/notes")]
    );
    assert!(!is_writable(&vfs, "artifacts/v1/bin/kleya").await);
    // Otherwise a client goes on with the access that it knows of.
    assert_ne!(changed("artifacts/v1/bin/kleya"), known);
    // A program that still had it open can let it go.
    let removed = format!("artifacts/v1/{REMOVED}");
    remove(&vfs, &removed).await.unwrap();

    // The directory of a workspace can be edited again.
    rename(&vfs, "artifacts/v1", "ws/main/v1").unwrap();
    assert!(is_writable(&vfs, "ws/main/v1/bin/kleya").await);
    assert_eq!(listed(&vfs).await, NONE);
}

#[tokio::test]
async fn a_file_that_is_removed_while_it_is_open_is_not_published() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    create(&vfs, "artifacts/direct").await;
    let hidden = format!("artifacts/{REMOVED}");
    rename(&vfs, "artifacts/direct", &hidden).unwrap();
    assert_eq!(listed(&vfs).await, NONE);
    remove(&vfs, &hidden).await.unwrap();
    assert_eq!(vfs.lookup_rel_path(&hidden).unwrap(), None);
}

#[tokio::test]
async fn an_artifact_cannot_change_through_another_name() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    mkdir(&vfs, "artifacts/new");
    create(&vfs, "artifacts/new/one").await;
    let (to, name) = place(&vfs, "artifacts/two");
    let _ = vfs.link(ino(&vfs, "artifacts/new/one"), to, name).unwrap();
    assert!(is_writable(&vfs, "artifacts/two").await);
    rename(&vfs, "artifacts/new", "artifacts/v1").unwrap();
    assert!(!is_writable(&vfs, "artifacts/two").await);
    rename(&vfs, "artifacts/v1", "ws/main/v1").unwrap();
    assert!(!is_writable(&vfs, "ws/main/v1/one").await);
    assert_eq!(listed(&vfs).await, [published("two")]);
}

#[tokio::test]
async fn a_file_whose_names_all_leave_can_be_edited_again() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    mkdir(&vfs, "artifacts/new");
    create(&vfs, "artifacts/new/one").await;
    let (to, name) = place(&vfs, "artifacts/new/two");
    let _ = vfs.link(ino(&vfs, "artifacts/new/one"), to, name).unwrap();
    // A directory whose name begins like that of the one that moves.
    mkdir(&vfs, "artifacts/v1-old");
    rename(&vfs, "artifacts/new", "artifacts/v1").unwrap();
    assert_eq!(
        listed(&vfs).await,
        [published("v1/one"), published("v1/two")]
    );
    rename(&vfs, "artifacts/v1", "ws/main/v1").unwrap();
    assert!(is_writable(&vfs, "ws/main/v1/one").await);
    for name in ["one", "two"] {
        remove(&vfs, &format!("ws/main/v1/{name}")).await.unwrap();
    }

    mkdir(&vfs, "artifacts/new");
    create(&vfs, "artifacts/new/one").await;
    let (to, name) = place(&vfs, "artifacts/v1-old/two");
    let _ = vfs.link(ino(&vfs, "artifacts/new/one"), to, name).unwrap();
    rename(&vfs, "artifacts/new", "artifacts/v1").unwrap();
    rename(&vfs, "artifacts/v1", "ws/main/v2").unwrap();
    assert!(!is_writable(&vfs, "ws/main/v2/one").await);
}

/// What macOS writes for the attributes of a file.
const ATTRIBUTES: &[u8] = b"\x00\x05\x16\x07\x00\x02\x00\x00Mac OS X";

#[tokio::test]
async fn attributes_that_macos_keeps_in_files_are_no_artifacts() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    mkdir(&vfs, "ws/main/new");
    mkdir(&vfs, "ws/main/new/._dir");
    for name in ["a", "._a", "._dir/b", "._dir/._b"] {
        let content = if name.contains("._") && !name.ends_with("/b") {
            ATTRIBUTES
        } else {
            b"content"
        };
        create_with(&vfs, &format!("ws/main/new/{name}"), content).await;
    }
    // The user's own, whatever the name says.
    create(&vfs, "ws/main/new/._mine").await;
    create_with(&vfs, "ws/main/new/._marker", b"").await;
    create_with(&vfs, "ws/main/new/magic", ATTRIBUTES).await;
    rename(&vfs, "ws/main/new", "artifacts/v1").unwrap();
    // Nor does one that is written directly look like an artifact that somebody forgot to publish.
    create_with(&vfs, "artifacts/._v1", ATTRIBUTES).await;
    create_with(&vfs, "artifacts/._empty", b"").await;
    let v1 = ["v1/._dir/b", "v1/._marker", "v1/._mine", "v1/a", "v1/magic"].map(published);
    let expected = [vec![unpublished("._empty")], v1.into()].concat();
    assert_eq!(listed(&vfs).await, expected);
    // A program can read it like any other file.
    let read = vfs.read(ino(&vfs, "artifacts/v1/._a"), 0, 4).await.unwrap();
    assert_eq!(read.data, ATTRIBUTES[..4]);
}

/// Answers for one chunk, and leaves every other question open.
struct OneChunk(Blake3Digest);

#[async_trait::async_trait]
impl ChunkHydrator for OneChunk {
    async fn fetch_chunk(
        &self,
        digest: &Blake3Digest,
        _: &FetchIntent,
    ) -> space_core::Result<Option<Vec<u8>>> {
        if *digest != self.0 {
            std::future::pending::<()>().await;
        }
        Ok(Some(ATTRIBUTES.to_vec()))
    }
}

/// Files of another host, whose content is not here yet.
#[tokio::test(start_paused = true)]
async fn a_listing_does_not_wait_long_for_content_from_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let found = Blake3Digest::hash(ATTRIBUTES);
    let vfs = mount_with(dir.path(), Arc::new(OneChunk(found)));
    let file = |blake3| {
        let size = ATTRIBUTES.len() as u64;
        Staged::file(0o644, size, InodePayload::SingleChunk { blake3 }, None).unwrap()
    };
    let lost = |index: u8| Blake3Digest::hash(&[index]);
    let files = [
        ("._1", found),
        ("._2", lost(2)),
        ("._3", lost(3)),
        ("4", lost(4)),
    ];
    let files = files.map(|(name, blake3)| (name.to_owned(), file(blake3)));
    let tree = Staged::dir(
        0o755,
        [("v1".to_owned(), Staged::dir(0o755, files.into()))].into(),
    );
    let workspace = WorkspaceName::new("other").unwrap();
    vfs.publish_workspace(tree, &workspace, |_| Ok(())).unwrap();
    vfs.activate_workspace_lease(&workspace).unwrap();
    rename(&vfs, "ws/other/v1", "artifacts/v1").unwrap();
    let begun = Instant::now();
    let expected = ["v1/._2", "v1/._3", "v1/4"].map(published);
    assert_eq!(listed(&vfs).await, expected);
    let limit = Duration::from_secs(ARTIFACT_HEADS_SECONDS);
    assert!(begun.elapsed() < 2 * limit, "{:?}", begun.elapsed());
}

#[tokio::test]
async fn a_client_can_replace_an_artifact_that_a_program_has_open() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    create(&vfs, "ws/main/old").await;
    rename(&vfs, "ws/main/old", "artifacts/key").unwrap();
    let old = ino(&vfs, "artifacts/key");
    let hidden = format!("artifacts/{REMOVED}");
    // The second request is the first one again, after its answer was lost.
    for _ in 0..2 {
        rename(&vfs, "artifacts/key", &hidden).unwrap();
        // The host can fail before the new version is there.
        assert_eq!(ino(&vfs, "artifacts/key"), old);
        assert_eq!(vfs.getattr(old).unwrap().nlink, 2);
        assert_eq!(listed(&vfs).await, [published("key")]);
    }
    create(&vfs, "ws/main/new").await;
    rename(&vfs, "ws/main/new", "artifacts/key").unwrap();
    assert_ne!(ino(&vfs, "artifacts/key"), old);
    assert_eq!(ino(&vfs, &hidden), old);
    assert!(!is_writable(&vfs, &hidden).await);
    remove(&vfs, &hidden).await.unwrap();
    assert_eq!(vfs.getattr(old), Err(NfsStat3::Stale));
    assert_eq!(listed(&vfs).await, [published("key")]);

    // Nothing else takes an artifact away.
    mkdir(&vfs, "artifacts/dir");
    for to in [
        "artifacts/other".to_owned(),
        "ws/main/key".to_owned(),
        format!("artifacts/dir/{REMOVED}"),
    ] {
        let refused = rename(&vfs, "artifacts/key", &to);
        assert_eq!(refused, Err(NfsStat3::RoFs), "{to}");
    }
    vfs.set_writes_shared(false);
    assert_eq!(remove(&vfs, "artifacts/key").await, Err(NfsStat3::RoFs));
    vfs.set_writes_shared(true);
    create(&vfs, &hidden).await;
    let refused = rename(&vfs, "artifacts/key", &hidden);
    assert_eq!(refused, Err(NfsStat3::Exist));
}

#[tokio::test]
async fn files_in_an_unfinished_directory_are_not_published() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    mkdir(&vfs, "ws/main/dir");
    create(&vfs, "ws/main/dir/file").await;
    rename(&vfs, "ws/main/dir", "artifacts/.kleya-publish-dir").unwrap();
    assert_eq!(listed(&vfs).await, NONE);
    assert!(is_writable(&vfs, "artifacts/.kleya-publish-dir/file").await);
    rename(&vfs, "artifacts/.kleya-publish-dir", "artifacts/dir").unwrap();
    assert_eq!(listed(&vfs).await, [published("dir/file")]);
}

#[tokio::test]
async fn a_listing_goes_on_after_any_path() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    let keys = [
        "a/b/c", "a/b/d", "a/b-c", "a-b", "a0", "b/a/x", "b/a!/x", "b/c", "\u{fc}/x",
    ];
    for path in ["a", "a/b", "b", "b/a", "b/a!", "b/empty", "\u{fc}"] {
        mkdir(&vfs, &format!("artifacts/{path}"));
    }
    for key in keys {
        create(&vfs, &format!("artifacts/{key}")).await;
    }
    let no_files = [
        "",
        "a",
        "a/a",
        "a/b",
        "a/b/cc",
        "a/b0",
        "a/c",
        "a/b/c/d",
        "a.",
        "b",
        "b/a",
        "b/empty",
        "b/empty/x",
        "c",
        "z",
    ];
    for after in keys.into_iter().chain(no_files) {
        let page = vfs.list_artifacts(Some(after)).await.unwrap();
        let found: Vec<String> = page.artifacts.into_iter().map(|file| file.key).collect();
        let follows = |key: &&str| after.is_empty() || compare_keys(key, after).is_gt();
        let expected: Vec<&str> = keys.into_iter().filter(follows).collect();
        assert_eq!(found, expected, "after '{after}'");
    }
}

#[tokio::test]
async fn a_listing_goes_on_where_a_page_ends() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    assert_eq!(listed(&vfs).await, NONE);
    // JSON has six bytes for each of these characters.
    let pad = "\u{1}".repeat(200);
    let mut expected = Vec::new();
    for group in ["a", "a-b", "b"] {
        mkdir(&vfs, &format!("artifacts/{group}"));
        for index in 0..30 {
            let key = format!("{group}/{index:03}{pad}");
            create(&vfs, &format!("artifacts/{key}")).await;
            expected.push(unpublished(&key));
        }
    }
    let (at, name) = place(&vfs, "artifacts/a/link");
    let _ = vfs.symlink(at, name, "000", SAttr3::default()).unwrap();

    let (mut found, mut after, mut pages) = (Vec::new(), None, 0);
    loop {
        let page = vfs.list_artifacts(after.as_deref()).await.unwrap();
        after = page.artifacts.last().map(|file| file.key.clone());
        pages += 1;
        let files = page.artifacts.into_iter();
        found.extend(files.map(|file| (file.key, file.published)));
        // The file that ended the page may be gone when the next one is asked for.
        if pages == 1 {
            remove(&vfs, &format!("artifacts/{}", after.as_ref().unwrap()))
                .await
                .unwrap();
        }
        if !page.more {
            break;
        }
    }
    assert!(pages > 2, "{pages}");
    assert_eq!(found, expected);
}

#[tokio::test]
async fn the_longest_names_and_keys_are_listed() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    let name = |len| "n".repeat(len);
    create(&vfs, "ws/main/f").await;
    for (len, expected) in [
        (FILE_NAME_BYTES_MAX, Ok(())),
        (FILE_NAME_BYTES_MAX + 1, Err(NfsStat3::NameTooLong)),
    ] {
        let renamed = rename(&vfs, "ws/main/f", &format!("artifacts/{}", name(len)));
        assert_eq!(renamed, expected, "{len}");
        if renamed.is_ok() {
            assert_eq!(listed(&vfs).await, [published(&name(len))]);
            create(&vfs, "ws/main/f").await;
        }
    }

    // Fifteen directories, whose names and slashes take 256 bytes each.
    let mut deep = String::new();
    for _ in 0..15 {
        deep += &name(FILE_NAME_BYTES_MAX);
        mkdir(&vfs, &format!("artifacts/d{}", &deep[1..]));
        deep += "/";
    }
    let deep = format!("d{}", &deep[1..]);
    let left = ARTIFACT_KEY_BYTES_MAX - deep.len();
    mkdir(&vfs, &format!("artifacts/{deep}e"));
    let below = left - "e/".len();
    let longest = [
        format!("{deep}e/{}", name(below - 1)),
        format!("{deep}e/{}", name(below)),
    ];
    for key in &longest {
        create(&vfs, "ws/main/g").await;
        rename(&vfs, "ws/main/g", &format!("artifacts/{key}")).unwrap();
    }
    assert_eq!(longest[1].len(), ARTIFACT_KEY_BYTES_MAX);
    create(&vfs, &format!("artifacts/{deep}e/{}", name(below + 1))).await;
    let keys = listed(&vfs).await;
    assert_eq!(keys[..2], longest.map(|key| published(&key)));
    assert_eq!(keys.len(), 3);
}

#[tokio::test]
async fn a_directory_cannot_move_into_itself() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    mkdir(&vfs, "artifacts/a");
    mkdir(&vfs, "artifacts/a/b");
    let moved = rename(&vfs, "artifacts/a", "artifacts/a/b/c");
    assert_eq!(moved, Err(NfsStat3::Inval));
    rename(&vfs, "artifacts/a/b", "artifacts/b").unwrap();
}
