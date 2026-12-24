use super::*;
use crate::{
    flights::{ColdReadPolicy, OfflineChunkHydrator},
    proto::{access3, CreateHow3, NfsStat3, SAttr3},
    storage::EncryptedLocalStore,
};
use space_core::model::{SpaceName, WorkspaceName};
use std::{path::Path, sync::Arc};

/// What Linux calls an open file that is removed.
const REMOVED: &str = ".nfs000000000000001200000003";

/// A listing without artifacts.
const NONE: [(String, bool); 0] = [];

fn mount(dir: &Path) -> SpaceVfs {
    let store = EncryptedLocalStore::open(dir, [7; 32], 1024 * 1024).unwrap();
    let hydrator = Arc::new(OfflineChunkHydrator);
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
    let (dir, name) = place(vfs, path);
    let how = CreateHow3::Unchecked(SAttr3::default());
    let made = vfs.create(dir, name, how).await.unwrap();
    let _ = vfs.write(made.ino, 0, b"content").await.unwrap();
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
fn listed(vfs: &SpaceVfs) -> Vec<(String, bool)> {
    let page = vfs.list_artifacts(None).unwrap();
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
    assert_eq!(listed(&vfs), [unpublished("direct")]);
    mkdir(&vfs, "artifacts/ci");
    rename(&vfs, "ws/main/report", "artifacts/ci/report").unwrap();
    rename(&vfs, "artifacts/.kleya-publish-Ab3", "artifacts/ci/log").unwrap();
    let expected = [
        published("ci/log"),
        published("ci/report"),
        unpublished("direct"),
    ];
    assert_eq!(listed(&vfs), expected);
    assert!(is_writable(&vfs, "artifacts/direct").await);
    assert!(!is_writable(&vfs, "artifacts/ci/log").await);
    // It is published once it gets another name.
    rename(&vfs, "artifacts/direct", "artifacts/direct-2").unwrap();
    assert!(!is_writable(&vfs, "artifacts/direct-2").await);
    // A new version takes the place of a published one as a whole.
    create(&vfs, "artifacts/.kleya-publish-Cd4").await;
    rename(&vfs, "artifacts/.kleya-publish-Cd4", "artifacts/ci/log").unwrap();
    assert_eq!(listed(&vfs).len(), 3);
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
    assert_eq!(listed(&vfs), before);
    let changed = |path: &str| vfs.getattr(ino(&vfs, path)).unwrap().ctime;
    let known = changed("artifacts/.staging/bin/kleya");

    rename(&vfs, "artifacts/.staging", "artifacts/v1").unwrap();
    assert_eq!(
        listed(&vfs),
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
    assert_eq!(listed(&vfs), NONE);
}

#[tokio::test]
async fn a_file_that_is_removed_while_it_is_open_is_not_published() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    create(&vfs, "artifacts/direct").await;
    let hidden = format!("artifacts/{REMOVED}");
    rename(&vfs, "artifacts/direct", &hidden).unwrap();
    assert_eq!(listed(&vfs), NONE);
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
    assert_eq!(listed(&vfs), [published("two")]);
}

#[tokio::test]
async fn a_listing_goes_on_where_a_page_ends() {
    let dir = tempfile::tempdir().unwrap();
    let vfs = mount(dir.path());
    assert_eq!(listed(&vfs), NONE);
    let pad = "k".repeat(200);
    let mut expected = Vec::new();
    for group in ["a", "a-b", "b"] {
        mkdir(&vfs, &format!("artifacts/{group}"));
        for index in 0..100 {
            let key = format!("{group}/{index:03}{pad}");
            create(&vfs, &format!("artifacts/{key}")).await;
            expected.push(unpublished(&key));
        }
    }
    let (at, name) = place(&vfs, "artifacts/a/link");
    let _ = vfs.symlink(at, name, "000", SAttr3::default()).unwrap();

    let (mut found, mut after, mut pages) = (Vec::new(), None, 0);
    loop {
        let page = vfs.list_artifacts(after.as_deref()).unwrap();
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
