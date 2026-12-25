//! The shared slices beside garbage collection, the check of the bucket, and their repair.

use super::{recover_shared::Ask, *};
use space_core::{
    authority::SLICE_ROOT_AAD,
    limits::LISTING_PART_BYTES,
    model::{worker::PlanSource, SliceRoot},
};
use space_nfs::Room;

impl Host {
    /// Write a file anywhere in the Space. An artifact is renamed into place, which publishes it.
    pub(super) async fn put(&self, path: &str, bytes: &[u8]) {
        if !path.starts_with("artifacts/") {
            return self.put_directly(path, bytes).await;
        }
        let staged = format!("{path}.new");
        self.put_directly(&staged, bytes).await;
        self.move_to(&staged, path).await;
    }

    /// Rename a file on this host, without asking the store.
    pub(super) async fn move_to(&self, from: &str, to: &str) {
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        let place = |path: &str| {
            let (dir, name) = path.rsplit_once('/').unwrap();
            let dir = vfs.lookup_rel_path(dir).unwrap().unwrap();
            (dir, name.to_owned())
        };
        let ((from_dir, from), (to_dir, to)) = (place(from), place(to));
        vfs.rename(from_dir, &from, to_dir, &to).unwrap();
    }

    /// Write a file directly to its path.
    pub(super) async fn put_directly(&self, path: &str, bytes: &[u8]) {
        let vfs = self.daemon().daemon().vfs().await.unwrap();
        let (dirs, name) = path.rsplit_once('/').unwrap();
        let mut dir = vfs.lookup_rel_path("").unwrap().unwrap();
        for part in dirs.split('/') {
            let known = vfs.store().get_dirents(dir).unwrap();
            let known = known.into_iter().find(|(name, _)| name == part);
            dir = known.map_or_else(
                || {
                    let attributes = SAttr3 {
                        mode: Some(0o755),
                        ..SAttr3::default()
                    };
                    vfs.mkdir(dir, part, attributes).unwrap().ino
                },
                |(_, ino)| ino,
            );
        }
        let how = CreateHow3::Unchecked(SAttr3 {
            mode: Some(0o644),
            size: Some(0),
            ..SAttr3::default()
        });
        let file = vfs.create(dir, name, how).await.unwrap();
        vfs.write(file.ino, 0, bytes).await.unwrap();
    }

    /// Publish what this host has changed for all, and apply what others have.
    pub(super) async fn exchange(&self) {
        Box::pin(self.daemon().daemon().publish_shared())
            .await
            .unwrap();
    }
}

impl Lab {
    pub(super) async fn root(&self, slice: SharedSlice) -> SliceRoot {
        let key = slice.root_key();
        let stored = self.disk.get(key).await.unwrap().unwrap();
        open_record(&self.seen(), key, SLICE_ROOT_AAD, &stored.bytes).unwrap()
    }

    pub(super) async fn root_snapshot(&self, slice: SharedSlice) -> SnapshotBundle {
        let digest = self.root(slice).await.root_snapshot;
        let stored = self.disk.get(&s3_keys::snapshot(&digest)).await.unwrap();
        decode_snapshot(&self.seen(), &stored.unwrap().bytes).unwrap()
    }
}

/// A name without its inode, and a store without the directory, stop the publication.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn damage_of_the_local_store_deletes_nothing() {
    for damaged in ["shared/dir/a", "shared/dir", "artifacts/dir/a"] {
        let lab = Lab::new(0xB7).await;
        let (a, b) = (lab.host().await, lab.host().await);
        for path in ["shared/dir/a", "artifacts/dir/a"] {
            a.put(path, b"of a").await;
        }
        a.exchange().await;
        b.exchange().await;
        let before = lab.disk.list("roots/").await.unwrap();
        let vfs = a.daemon().daemon().vfs().await.unwrap();
        let ino = vfs.lookup_rel_path(damaged).unwrap().unwrap();
        let mut tx = vfs.store().begin(Room::Free).unwrap();
        tx.delete_inode(ino).unwrap();
        tx.commit().unwrap();
        a.put("shared/b", b"later").await;
        a.put("artifacts/b", b"later").await;
        let refused = Box::pin(a.daemon().daemon().publish_shared()).await;
        let refused = refused.unwrap_err().to_string();
        assert!(refused.contains("of the local store"), "{refused}");
        assert_eq!(lab.disk.list("roots/").await.unwrap(), before, "{damaged}");
        drop(vfs);
        a.stop().await;
        b.stop().await;
    }
}

/// Path and content of a Git object that a snapshot holds itself. What it says is not looked at.
fn object(number: u32) -> (String, Vec<u8>) {
    let id = Blake3Digest::hash(&number.to_le_bytes()).to_hex();
    let content = Blake3Digest::hash(id.as_bytes()).to_hex().repeat(8);
    let content = content.into_bytes()[..500].to_vec();
    (
        format!("repo/.git/objects/{}/{}", &id[..2], &id[2..40]),
        content,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_listing_in_parts_is_complete_after_a_collection() {
    // An entry with its content is encoded in at least that many bytes.
    const ENTRY_BYTES: usize = 680;
    let count = u32::try_from(LISTING_PART_BYTES / ENTRY_BYTES).unwrap();
    let lab = Lab::new(0xE8).await;
    let host = lab.host().await;
    for number in 0..count {
        let (path, content) = object(number);
        host.put(&path, &content).await;
    }
    host.exchange().await;
    let first = lab.root_snapshot(SharedSlice::UnionCas).await.header;
    assert_ne!(first.parts, Vec::<Blake3Digest>::new());
    // The next root lists new files itself, and the parts stay as they are.
    lab.clock.advance(2 * DAY);
    let (path, content) = object(count);
    host.put(&path, &content).await;
    host.exchange().await;
    let second = lab.root_snapshot(SharedSlice::UnionCas).await.header;
    assert_eq!(second.parts, first.parts);

    lab.clock.advance(2 * DAY);
    lab.gc().await.unwrap();
    for part in &first.parts {
        assert_eq!(lab.keys(&s3_keys::snapshot(part)).await.len(), 1);
    }
    assert_eq!(lab.recover_check().await, []);
    let other = lab.host().await;
    other.exchange().await;
    for number in [0, count / 2, count - 1, count] {
        let (path, content) = object(number);
        assert_eq!(other.content_at(&path).await, Some(content), "{path}");
    }

    // Without one of its parts a root is incomplete, and nothing may be deleted.
    let part = s3_keys::snapshot(&first.parts[0]);
    lab.delete(&part).await;
    let key = SharedSlice::UnionCas.root_key().to_owned();
    let expected = [(key, RecordFailureReason::Incomplete)];
    assert_eq!(lab.recover_check().await, expected);
    let stopped = lab.gc().await.unwrap_err();
    assert!(stopped.to_string().contains(&part), "{stopped}");
    other.stop().await;
    Box::pin(restore_without_a_part(&lab, host, count)).await;
}

/// Repair a root one of whose parts is gone. A host that has everything then publishes the rest.
async fn restore_without_a_part(lab: &Arc<Lab>, host: Host, count: u32) {
    let mut ask = Ask::default();
    let plans = lab.root_plans(ask).await;
    let [plan, ..] = plans.as_slice() else {
        panic!("a root without a part passes");
    };
    let of_plan = (plan.slice, plan.source, plan.lost_parts);
    assert_eq!(of_plan, (SharedSlice::UnionCas, PlanSource::None, 1));
    ask.accept_loss = true;
    lab.repair_roots(ask).await;
    let next = lab.host().await;
    next.exchange().await;
    let vfs = next.daemon().daemon().vfs().await.unwrap();
    let has = |number: u32| {
        let found = vfs.lookup_rel_path(&object(number).0);
        found.unwrap().is_some()
    };
    let left = (0..=count).filter(|number| has(*number)).count();
    assert!(0 < left && left <= count as usize, "{left} of {count}");

    host.exchange().await;
    next.exchange().await;
    assert!((0..=count).all(has));
    assert_eq!(lab.recover_check().await, []);
    host.stop().await;
    next.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_a_root_names_is_stored_again_if_it_cannot_be_confirmed() {
    let lab = Lab::new(0xE5).await;
    let host = lab.host().await;
    let (path, content) = object(1);
    // Too long for the listing itself.
    let content = content.repeat(8);
    host.exchange().await;
    let before = lab.keys("packlets/").await;

    // Every packlet of this publication disappears before the host looks for it.
    host.put(&path, &content).await;
    let (disk, known) = (Arc::clone(&lab.disk), before.clone());
    let root = SharedSlice::UnionCas.root_key();
    host.line.before_each(move |request| {
        let (disk, known) = (Arc::clone(&disk), known.clone());
        async move {
            if request.is(Op::Range, "packlets/") {
                for meta in disk.list("packlets/").await.unwrap() {
                    if !known.contains(&meta.key) {
                        disk.delete(&meta.key).await.unwrap();
                    }
                }
            }
            Act::Go
        }
    });
    let publish = Box::pin(host.daemon().daemon().publish_shared());
    let failed = publish.await.unwrap_err();
    assert!(
        matches!(failed, SpaceError::PublicationIncomplete { .. }),
        "{failed}"
    );
    let seq = lab.root(SharedSlice::UnionCas).await.seq;
    let expected = [(root.to_owned(), RecordFailureReason::Incomplete)];
    assert_eq!(lab.recover_check().await, expected);

    host.line.clear();
    host.exchange().await;
    assert_eq!(lab.recover_check().await, []);
    assert_eq!(lab.root(SharedSlice::UnionCas).await.seq, seq + 1);
    // Once is enough.
    host.exchange().await;
    assert_eq!(lab.root(SharedSlice::UnionCas).await.seq, seq + 1);
    let other = lab.host().await;
    other.exchange().await;
    assert_eq!(other.content_at(&path).await, Some(content));
    host.stop().await;
    other.stop().await;
}

/// macOS keeps the extended attributes of `<name>` in a file `._<name>`, which is like any other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attributes_of_macos_are_shared_with_their_file_and_make_no_copies_by_themselves() {
    let lab = Lab::new(0xB8).await;
    let (a, b) = (lab.host().await, lab.host().await);
    let paths = [
        "shared/doc",
        "shared/._doc",
        "artifacts/out",
        "artifacts/._out",
    ];
    for path in paths {
        a.put(path, b"of a").await;
    }
    // One host after the other changes them, as when each one opens the file.
    for round in 0..3_u8 {
        for (from, to) in [(&a, &b), (&b, &a)] {
            from.exchange().await;
            to.exchange().await;
            to.put("shared/._doc", &[round; 50]).await;
        }
        a.exchange().await;
    }
    for host in [&a, &b] {
        host.exchange().await;
        assert_eq!(host.shared_names().await, ["._doc", "doc"]);
        for path in paths {
            assert!(host.content_at(path).await.is_some(), "{path}");
        }
    }

    // Both change them at once. The copies of both files belong together, and stay the only ones.
    for (host, by) in [(&a, b"1"), (&b, b"2")] {
        host.put("shared/doc", by).await;
        host.put("shared/._doc", by).await;
    }
    for _ in 0..3 {
        a.exchange().await;
        b.exchange().await;
    }
    let names = a.shared_names().await;
    assert_eq!(names.len(), 4, "{names:?}");
    let copy = names.iter().find(|name| name.starts_with("doc.conflict-"));
    assert!(names.contains(&format!("._{}", copy.unwrap())), "{names:?}");
    assert_eq!(a.shared_files().await, b.shared_files().await);
    a.stop().await;
    b.stop().await;
}

/// `cp -Rp` sets the mode and times of the directories that it copies into.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mode_and_times_of_the_directories_of_a_space_publish_nothing() {
    let lab = Lab::new(0xB9).await;
    let (a, b) = (lab.host().await, lab.host().await);
    a.put("shared/file", b"of a").await;
    a.put("artifacts/out", b"of a").await;
    a.exchange().await;
    b.exchange().await;
    let roots = lab.disk.list("roots/").await.unwrap();
    let vfs = a.daemon().daemon().vfs().await.unwrap();
    let containers = ["", "ws", "repo", "repo/.git", "repo/.git/worktrees"];
    let attributes = SAttr3 {
        mode: Some(0o700),
        mtime: Some(Some(space_nfs::proto::NfsTime3::from_nanos(5_000_000_000))),
        ..SAttr3::default()
    };
    for path in containers {
        let ino = vfs.lookup_rel_path(path).unwrap().unwrap();
        vfs.setattr(ino, attributes, None).await.unwrap();
        let edits = vfs.store().edits().unwrap();
        assert!(!edits.has_unpublished_changes(), "{path}");
    }
    // These two hold files that all hosts share, but are not among them.
    for path in ["shared", "artifacts"] {
        let ino = vfs.lookup_rel_path(path).unwrap().unwrap();
        vfs.setattr(ino, attributes, None).await.unwrap();
        a.exchange().await;
        let edits = vfs.store().edits().unwrap();
        assert!(!edits.has_unpublished_changes(), "{path}");
    }
    b.exchange().await;
    a.exchange().await;
    assert_eq!(lab.disk.list("roots/").await.unwrap(), roots);
    drop(vfs);
    a.stop().await;
    b.stop().await;
}
