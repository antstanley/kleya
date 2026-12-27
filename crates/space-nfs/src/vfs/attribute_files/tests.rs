use super::*;
use crate::{
    flights::{ColdReadPolicy, OfflineChunkHydrator},
    proto::{CreateHow3, SAttr3},
    storage::{EditLedger, EncryptedLocalStore, Room},
    vfs::marks::UnflushedContent,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use space_core::{
    attribute_files::ATTRIBUTE_MAGIC,
    model::{Blake3Digest, InodePayload, SpaceName, WorkspaceName},
};
use std::{path::Path, sync::Arc};

/// Size of the files that the kernel of macOS makes, in bytes.
const ATTRIBUTES_BYTES: usize = 4_096;
/// Places that other hosts get to see. In `repo/` a file of such a name is never one of Git.
const DIRS: [&str; 3] = ["ws/main", "artifacts", "shared"];

struct Mount(SpaceVfs);

impl Mount {
    fn new(dir: &Path) -> Self {
        let store = EncryptedLocalStore::open(dir, [7; 32], 1024 * 1024).unwrap();
        let (space, hydrator) = (
            SpaceName::new("work").unwrap(),
            Arc::new(OfflineChunkHydrator),
        );
        let policy = ColdReadPolicy::default();
        let vfs = SpaceVfs::new(space, Arc::new(store), hydrator, policy).unwrap();
        vfs.activate_workspace_lease(&main_ws()).unwrap();
        Self(vfs)
    }

    fn find(&self, path: &str) -> Option<u64> {
        self.0.lookup_rel_path(path).unwrap()
    }

    fn ino(&self, path: &str) -> u64 {
        self.find(path).unwrap()
    }

    fn place<'a>(&self, path: &'a str) -> (u64, &'a str) {
        let (dir, name) = path.rsplit_once('/').unwrap();
        (self.ino(dir), name)
    }

    async fn create(&self, path: &str) -> u64 {
        let (dir, name) = self.place(path);
        let how = CreateHow3::Unchecked(SAttr3 {
            size: Some(0),
            ..SAttr3::default()
        });
        self.0.create(dir, name, how).await.unwrap().ino
    }

    async fn write(&self, path: &str, offset: u64, content: &[u8]) {
        let written = self.0.write(self.ino(path), offset, content);
        written.await.unwrap();
    }

    async fn put(&self, path: &str, content: &[u8]) {
        self.create(path).await;
        self.write(path, 0, content).await;
    }

    async fn resize(&self, path: &str, size: u64) {
        let sattr = SAttr3 {
            size: Some(size),
            ..SAttr3::default()
        };
        self.0.setattr(self.ino(path), sattr, None).await.unwrap();
    }

    fn mkdir(&self, path: &str) {
        let (dir, name) = self.place(path);
        self.0.mkdir(dir, name, SAttr3::default()).unwrap();
    }

    fn rename(&self, from: &str, to: &str) {
        let ((from_dir, from), (to_dir, to)) = (self.place(from), self.place(to));
        self.0.rename(from_dir, from, to_dir, to).unwrap();
    }

    fn link(&self, file: &str, path: &str) {
        let (dir, name) = self.place(path);
        self.0.link(self.ino(file), dir, name).unwrap();
    }

    async fn remove(&self, path: &str) {
        let (dir, name) = self.place(path);
        self.0.remove(dir, name).await.unwrap();
    }

    fn rmdir(&self, path: &str) -> std::result::Result<(), NfsStat3> {
        let (dir, name) = self.place(path);
        let removed = self.0.rmdir(dir, name);
        removed.map(drop).map_err(|(status, _)| status)
    }

    fn listed(&self, path: &str) -> Vec<String> {
        let listed = self.0.readdir(self.ino(path), 0).unwrap();
        let names = listed.entries.into_iter().map(|entry| entry.name);
        names.filter(|name| name != "." && name != "..").collect()
    }

    fn unflushed(&self) -> UnflushedContent {
        self.0.unflushed_content(&main_ws()).unwrap()
    }

    /// Whether an edit was marked since the last call. Then forget it, as if all was stored.
    fn takes_edit(&self) -> bool {
        let is_edited = self.0.store.edits().unwrap() != EditLedger::default();
        let mut tx = self.0.store.begin(Room::Free).unwrap();
        tx.update_edits(|edits| {
            *edits = EditLedger::default();
            true
        })
        .unwrap();
        tx.commit().unwrap();
        is_edited
    }

    /// Keep the content of a file as a snapshot does.
    fn store_away(&self, path: &str, payload: InodePayload) {
        let mut tx = self.0.store.begin(Room::Free).unwrap();
        let mut inode = tx.inode(self.ino(path)).unwrap().unwrap();
        tx.truncate_extents(inode.ino, 0).unwrap();
        inode.has_extents = false;
        inode.remote_payload = Some(payload);
        tx.put_inode(&inode).unwrap();
        tx.commit().unwrap();
    }
}

fn main_ws() -> WorkspaceName {
    WorkspaceName::new("main").unwrap()
}

fn attributes() -> Vec<u8> {
    let mut content = vec![0; ATTRIBUTES_BYTES];
    content[..ATTRIBUTE_MAGIC.len()].copy_from_slice(&ATTRIBUTE_MAGIC);
    content
}

#[tokio::test]
async fn the_life_of_an_attribute_file_is_no_edit() {
    let dir = tempfile::tempdir().unwrap();
    let at = Mount::new(dir.path());
    at.takes_edit();
    for dir in DIRS
        .into_iter()
        .chain(["repo/.git", "repo/.git/refs/heads"])
    {
        let (file, moved) = (format!("{dir}/._x"), format!("{dir}/._y"));
        // Until the client writes to it, the new file can be one of the user.
        at.put(&file, &attributes()).await;
        at.takes_edit();
        at.write(&file, 100, b"more").await;
        at.write(&file, 0, &attributes()).await;
        at.resize(&file, 200).await;
        at.resize(&file, 8_192).await;
        assert!(!at.takes_edit(), "{file}: written again");
        at.rename(&file, &moved);
        assert!(!at.takes_edit(), "{file}: renamed");
        at.put(&file, &attributes()).await;
        at.takes_edit();
        at.rename(&file, &moved);
        assert!(!at.takes_edit(), "{file}: renamed over another");
        at.link(&moved, &file);
        at.write(&file, 100, b"more").await;
        at.remove(&file).await;
        at.remove(&moved).await;
        assert!(!at.takes_edit(), "{file}: removed");
        assert_eq!(at.find(&file), None);
    }
    assert_eq!(at.unflushed(), UnflushedContent::default());
}

/// Whatever turns an attribute file into something else, or something else into one, is an edit.
#[tokio::test]
async fn content_of_the_user_under_such_a_name_is_an_edit() {
    let dir = tempfile::tempdir().unwrap();
    let at = Mount::new(dir.path());
    at.takes_edit();
    for dir in DIRS {
        let file = format!("{dir}/._x");
        at.create(&file).await;
        assert!(at.takes_edit(), "{file}: empty");
        at.write(&file, 0, &ATTRIBUTE_MAGIC).await;
        assert!(at.takes_edit(), "{file}: no longer empty");
        at.write(&file, 0, b"mine").await;
        assert!(at.takes_edit(), "{file}: content");
        at.write(&file, 0, &ATTRIBUTE_MAGIC).await;
        assert!(at.takes_edit(), "{file}: the content is gone");
        at.write(&file, 3, &[0]).await;
        assert!(at.takes_edit(), "{file}: one byte differs");
        at.resize(&file, 0).await;
        assert!(at.takes_edit(), "{file}: emptied");
        // Not from its beginning, so that it begins with zeros.
        at.write(&file, 100, b"mine").await;
        assert!(at.takes_edit(), "{file}: later bytes");
        at.put(&file, &attributes()).await;
        at.takes_edit();
        at.resize(&file, 3).await;
        assert!(at.takes_edit(), "{file}: too short for the format");
        at.remove(&file).await;
        assert!(at.takes_edit(), "{file}: removed");
    }
}

/// Under another name the same content is a file of the user.
#[tokio::test]
async fn attributes_that_get_another_name_are_an_edit() {
    let dir = tempfile::tempdir().unwrap();
    let at = Mount::new(dir.path());
    at.takes_edit();
    for dir in ["ws/main", "shared"] {
        let (file, other) = (format!("{dir}/._x"), format!("{dir}/other"));
        at.put(&file, &attributes()).await;
        at.takes_edit();
        at.rename(&file, &other);
        assert!(at.takes_edit(), "{file}: renamed to another name");
        at.rename(&other, &file);
        assert!(at.takes_edit(), "{file}: renamed from another name");
        at.link(&file, &other);
        assert!(at.takes_edit(), "{file}: another name");
        at.write(&file, 100, b"more").await;
        assert!(at.takes_edit(), "{file}: also shows under another name");
        at.remove(&other).await;
        at.takes_edit();
        at.create(&other).await;
        at.takes_edit();
        at.rename(&file, &other);
        assert!(at.takes_edit(), "{file}: replaces a file of the user");
        at.remove(&other).await;
        at.takes_edit();
    }
}

#[tokio::test]
async fn only_content_of_the_user_counts_as_not_stored() {
    let dir = tempfile::tempdir().unwrap();
    let at = Mount::new(dir.path());
    at.put("ws/main/._x", &attributes()).await;
    assert_eq!(at.unflushed(), UnflushedContent::default());
    at.put("ws/main/._y", b"mine").await;
    let expected = UnflushedContent { files: 1, bytes: 4 };
    assert_eq!(at.unflushed(), expected);
    // One name is not that of an attribute file, so the content is the user's.
    at.link("ws/main/._x", "ws/main/x");
    assert_eq!(at.unflushed().files, 2);
}

/// A snapshot has left it out, so its content is in none, however old it is.
#[tokio::test]
async fn an_attribute_file_that_becomes_one_of_the_user_counts_as_not_stored() {
    let dir = tempfile::tempdir().unwrap();
    let at = Mount::new(dir.path());
    for path in ["ws/main/._a", "ws/main/._b", "ws/main/._c"] {
        at.put(path, &attributes()).await;
    }
    at.put("ws/main/file", b"mine").await;
    let captured = at.0.begin_capture(&main_ws(), false).unwrap().until_ns;
    let mut tx = at.0.store.begin(Room::Free).unwrap();
    tx.update_edits(|edits| {
        edits.confirm(&main_ws(), captured);
        true
    })
    .unwrap();
    tx.commit().unwrap();
    assert_eq!(at.unflushed(), UnflushedContent::default());
    at.rename("ws/main/._c", "ws/main/._d");
    assert_eq!(at.unflushed(), UnflushedContent::default());
    at.link("ws/main/file", "ws/main/other");
    assert_eq!(at.unflushed(), UnflushedContent::default(), "it is stored");
    let bytes = ATTRIBUTES_BYTES as u64;
    at.rename("ws/main/._a", "ws/main/a");
    assert_eq!(at.unflushed(), UnflushedContent { files: 1, bytes });
    at.link("ws/main/._b", "ws/main/b");
    let both = UnflushedContent {
        files: 2,
        bytes: 2 * bytes,
    };
    assert_eq!(at.unflushed(), both);
}

/// A rename replaces an empty directory, and one that has only hidden files seems to be empty.
#[tokio::test]
async fn a_rename_replaces_a_directory_that_seems_to_be_empty() {
    let dir = tempfile::tempdir().unwrap();
    let at = Mount::new(dir.path());
    let (new, old) = ("repo/.git/refs/heads/new", "repo/.git/refs/heads/old");
    for path in [new, old] {
        at.mkdir(path);
        at.put(&format!("{path}/._x"), &attributes()).await;
    }
    at.put(&format!("{old}/._mine"), b"mine").await;
    let ((parent, from), (_, to)) = (at.place(new), at.place(old));
    let refused = at.0.rename(parent, from, parent, to).unwrap_err();
    assert_eq!(refused.0, NfsStat3::NotEmpty);
    assert!(at.find(&format!("{old}/._x")).is_some(), "nothing changed");

    at.remove(&format!("{old}/._mine")).await;
    let (hidden, moved) = (at.ino(&format!("{old}/._x")), at.ino(new));
    at.link(&format!("{old}/._x"), "repo/.git/refs/heads/._kept");
    at.rename(new, old);
    assert_eq!((at.find(new), at.ino(old)), (None, moved));
    assert_ne!(at.ino(&format!("{old}/._x")), hidden);
    // Its other name is the only one now.
    let left = at.0.store.get_inode(hidden).unwrap().unwrap();
    assert_eq!(left.nlink, 1);
    assert_eq!(at.0.names_of(hidden), ["repo/.git/refs/heads/._kept"]);
    // Where listings show the files, the directory is not empty.
    for path in ["shared/new", "shared/old"] {
        at.mkdir(path);
    }
    at.put("shared/old/._x", &attributes()).await;
    let ((parent, from), (_, to)) = (at.place("shared/new"), at.place("shared/old"));
    let refused = at.0.rename(parent, from, parent, to).unwrap_err();
    assert_eq!(refused.0, NfsStat3::NotEmpty);
}

#[tokio::test]
async fn directories_and_links_with_such_a_name_are_ordinary() {
    let dir = tempfile::tempdir().unwrap();
    let at = Mount::new(dir.path());
    at.takes_edit();
    for dir in DIRS {
        let path = format!("{dir}/._d");
        at.mkdir(&path);
        assert!(at.takes_edit(), "{path}");
        assert_eq!(
            at.listed(dir).iter().filter(|name| *name == "._d").count(),
            1
        );
        at.rmdir(&path).unwrap();
        assert!(at.takes_edit(), "{path}");
        let (parent, name) = at.place(&path);
        let link = at.0.symlink(parent, name, "target", SAttr3::default());
        link.unwrap();
        assert!(at.takes_edit(), "{path}");
        at.remove(&path).await;
        assert!(at.takes_edit(), "{path}");
    }
}

/// `jj` reads every file in its tables, and fails if one is not in its format.
#[tokio::test]
async fn listings_of_a_repository_in_a_workspace_have_no_attribute_files() {
    let dir = tempfile::tempdir().unwrap();
    let at = Mount::new(dir.path());
    for path in [
        "ws/main/clone",
        "ws/main/clone/.git",
        "ws/main/clone/.jj",
        "ws/main/x.git",
    ] {
        at.mkdir(path);
    }
    for (parent, is_hidden) in [
        ("ws/main/clone/.git", true),
        ("ws/main/clone/.jj", true),
        ("ws/main/clone", false),
        ("ws/main/x.git", false),
    ] {
        at.put(&format!("{parent}/._a"), &attributes()).await;
        at.put(&format!("{parent}/._mine"), b"mine").await;
        let listed = at.listed(parent);
        assert!(
            listed.contains(&"._mine".to_owned()),
            "{parent}: {listed:?}"
        );
        let is_listed = listed.contains(&"._a".to_owned());
        assert_eq!(is_listed, !is_hidden, "{parent}: {listed:?}");
        assert!(at.find(&format!("{parent}/._a")).is_some(), "{parent}");
    }
    at.remove("ws/main/clone/.jj/._mine").await;
    at.rmdir("ws/main/clone/.jj").unwrap();
    assert_eq!(at.find("ws/main/clone/.jj"), None);
}

/// Git and `jj` take whatever a listing has for a file of theirs.
#[tokio::test]
async fn listings_of_the_repository_have_no_attribute_files() {
    let dir = tempfile::tempdir().unwrap();
    let at = Mount::new(dir.path());
    let heads = "repo/.git/refs/heads";
    at.mkdir("repo/.git/refs/heads/topic");
    for path in [
        "repo/.git/._refs",
        "repo/.git/refs/._heads",
        "repo/.git/refs/heads/._topic",
    ] {
        at.put(path, &attributes()).await;
        let (parent, name) = path.rsplit_once('/').unwrap();
        assert!(!at.listed(parent).contains(&name.to_owned()), "{path}");
        let found = at.0.lookup(at.ino(parent), name);
        assert_eq!(found.unwrap().0, at.ino(path), "the client still finds it");
    }
    at.put("repo/.git/refs/heads/._mine", b"mine").await;
    at.create("repo/.git/refs/heads/._empty").await;
    assert_eq!(at.listed(heads), ["._empty", "._mine", "topic"]);
    // A client that has not seen such a file cannot remove it either.
    let topic = "repo/.git/refs/heads/topic";
    at.put(&format!("{topic}/._a"), &attributes()).await;
    at.put(&format!("{topic}/._b"), &attributes()).await;
    let hidden = [
        at.ino(&format!("{topic}/._a")),
        at.ino(&format!("{topic}/._b")),
    ];
    at.put(&format!("{topic}/._mine"), b"mine").await;
    assert_eq!(at.rmdir(topic), Err(NfsStat3::NotEmpty));
    assert_eq!(at.listed(topic), ["._mine"]);
    at.create(&format!("{topic}/._mine")).await;
    let refused = at.rmdir(topic);
    assert_eq!(refused, Err(NfsStat3::NotEmpty), "an empty file is there");
    at.remove(&format!("{topic}/._mine")).await;
    at.rmdir(topic).unwrap();
    assert_eq!(at.find(topic), None);
    for ino in hidden {
        assert!(at.0.store.get_inode(ino).unwrap().is_none());
    }
    // Everywhere else a listing says what there is, and a directory with such a file is not empty.
    for dir in ["ws/main", "shared", "artifacts"] {
        at.mkdir(&format!("{dir}/d"));
        at.put(&format!("{dir}/d/._x"), &attributes()).await;
        assert_eq!(at.listed(&format!("{dir}/d")), ["._x"]);
        assert_eq!(at.rmdir(&format!("{dir}/d")), Err(NfsStat3::NotEmpty));
    }
}

#[tokio::test]
async fn an_attribute_file_is_no_artifact() {
    let dir = tempfile::tempdir().unwrap();
    let at = Mount::new(dir.path());
    let listed = || async {
        let page = at.0.list_artifacts(None).await.unwrap();
        let entries = page.artifacts.into_iter();
        let entries = entries.map(|entry| (entry.key, entry.published));
        entries.collect::<Vec<_>>()
    };
    at.put("artifacts/x.new", b"built").await;
    at.put("artifacts/._x.new", &attributes()).await;
    at.rename("artifacts/x.new", "artifacts/x");
    at.rename("artifacts/._x.new", "artifacts/._x");
    assert_eq!(listed().await, [("x".to_owned(), true)]);
    // A published file never changes, but its attributes do.
    at.write("artifacts/._x", 100, b"more").await;
    let sealed = at.0.write(at.ino("artifacts/x"), 0, b"other").await;
    assert!(sealed.is_err());
    at.put("artifacts/new", b"mine").await;
    at.rename("artifacts/new", "artifacts/._mine");
    at.create("artifacts/new").await;
    at.rename("artifacts/new", "artifacts/._empty");
    let published = ["._empty", "._mine", "x"].map(|key| (key.to_owned(), true));
    assert_eq!(listed().await, published);
}

/// Older versions have stored attribute files. One whose content is not here is a file of the
/// user until somebody has read it, so that nothing of theirs is taken for one.
#[tokio::test]
async fn stored_content_decides_as_well_as_local() {
    let dir = tempfile::tempdir().unwrap();
    let at = Mount::new(dir.path());
    let inline = |content: &[u8]| InodePayload::Inline {
        data_b64: B64.encode(content),
    };
    let chunk = InodePayload::SingleChunk {
        blake3: Blake3Digest::from_bytes([9; 32]),
    };
    for (payload, is_attribute_file) in [
        (inline(&attributes()), true),
        (inline(b"mine"), false),
        (chunk, false),
    ] {
        at.put("ws/main/._x", &attributes()).await;
        at.store_away("ws/main/._x", payload.clone());
        let known = at.0.store.is_attribute_file("._x", at.ino("ws/main/._x"));
        assert_eq!(known, is_attribute_file, "{payload:?}");
        at.takes_edit();
        at.remove("ws/main/._x").await;
        assert_eq!(at.takes_edit(), !is_attribute_file, "{payload:?}");
    }
}

/// Nobody can tell what a damaged file was, so it counts as one of the user, and it must be possible
/// to get rid of it.
#[tokio::test]
async fn a_file_that_cannot_be_read_is_one_of_the_user_and_can_be_removed() {
    let dir = tempfile::tempdir().unwrap();
    let at = Mount::new(dir.path());
    let heads = "repo/.git/refs/heads";
    let paths = [
        "ws/main/._a",
        "ws/main/._b",
        "ws/main/._c",
        "repo/.git/refs/heads/._d",
        "artifacts/._e",
        "ws/._main",
    ];
    for path in paths {
        at.put(path, &attributes()).await;
    }
    for entry in std::fs::read_dir(dir.path().join("upper")).unwrap() {
        std::fs::write(entry.unwrap().path(), b"damaged").unwrap();
    }
    assert_eq!(at.unflushed().files, 3);
    assert_eq!(at.listed(heads), ["._d"]);
    assert_eq!(at.0.list_artifacts(None).await.unwrap().artifacts.len(), 1);
    let view = at.0.store.view().unwrap();
    let inode = view.inode(at.ino("ws/main/._a")).unwrap().unwrap();
    assert_ne!(view.is_attribute_file("._a", &inode).unwrap(), Some(true));

    at.takes_edit();
    at.remove("ws/main/._a").await;
    assert!(at.takes_edit());
    at.rename("ws/main/._b", "ws/main/b");
    assert!(at.takes_edit());
    at.resize("ws/main/._c", 0).await;
    assert!(at.takes_edit());
    assert_eq!(at.rmdir(heads), Err(NfsStat3::NotEmpty));
    for path in ["repo/.git/refs/heads/._d", "artifacts/._e", "ws/._main"] {
        at.remove(path).await;
        assert_eq!(at.find(path), None);
    }
}
