//! Repairs beside snapshots whose parts do not fit together. A member can store such ones, and no
//! daemon reads them.

use super::*;
use space_core::{
    limits::LINKED_DEPTH_MAX,
    merkle::build_file_entry,
    model::{InodeEntry, InodePayload},
    snapshot_parts::files_content,
};

/// Directories by their digest, as a snapshot has them.
#[derive(Default)]
struct Tree(BTreeMap<Blake3Digest, Vec<InodeEntry>>);

impl Tree {
    fn dir(&mut self, entries: Vec<InodeEntry>) -> Blake3Digest {
        let digest = hash_directory(&entries).unwrap();
        self.0.insert(digest, entries);
        digest
    }

    /// The root of a tree with only the file `path`.
    fn file(&mut self, path: &str) -> Blake3Digest {
        let (dirs, name) = path.rsplit_once('/').unwrap_or(("", path));
        let file = build_file_entry(name, 0o644, 0, b"text").unwrap().entry;
        let mut root = self.dir(vec![file]);
        for name in dirs.split('/').rev().filter(|name| !name.is_empty()) {
            root = self.dir(vec![InodeEntry {
                name: name.to_owned(),
                mode: 0o755,
                size: 0,
                mtime_ns: 0,
                payload: InodePayload::Dir {
                    children_blake3: root,
                },
            }]);
        }
        root
    }
}

impl Fixture {
    /// Store one object of a snapshot of the workspace.
    async fn put_object(&self, epoch: u64, content: SnapshotContent, tree: Tree) -> Blake3Digest {
        let header = sign_snapshot_header(
            &self.member,
            self.root.space_id(),
            SliceKind::LeasedWorkspace,
            Some(self.ws.clone()),
            epoch,
            1,
            None,
            content,
            T0,
            self.endpoint,
            Some(self.grant()),
        );
        let bundle = SnapshotBundle {
            header: header.unwrap(),
            directories: tree.0,
            manifests: BTreeMap::new(),
        };
        let bytes = encode_snapshot(&self.keys, &bundle).unwrap();
        let digest = Blake3Digest::hash(&bytes);
        let (key, any) = (s3_keys::snapshot(&digest), PutCondition::Unconditional);
        self.bucket.put(&key, bytes, any).await.unwrap();
        digest
    }

    async fn put_part(&self, path: &str) -> (Blake3Digest, Blake3Digest) {
        let mut tree = Tree::default();
        let root = tree.file(path);
        (
            root,
            self.put_object(4, files_content(root.into()), tree).await,
        )
    }

    async fn repair_with_loss(&self, apply: Option<ConfirmedPlan>) -> Result<WorkerResponse> {
        self.run(WorkerRequest::RecoverLease {
            config: Box::new(self.config.clone()),
            subkeys: Box::new(self.subkeys()),
            authority: self.lock(vec![self.ws.clone()]),
            mark: None,
            accept_loss: true,
            apply,
        })
        .await
    }
}

/// Such a snapshot is no candidate, so an older one is restored.
#[tokio::test]
async fn a_snapshot_that_says_two_things_does_not_stop_a_repair() {
    for case in ["other files", "a listing nobody reads"] {
        let f = Fixture::filled().await;
        let live = f.stored_lease().await.root_snapshot;
        let (root, files_part) = f.put_part("file").await;
        let (mut tree, mut content) = (Tree::default(), SnapshotContent::from(root));
        content.files_part = Some(files_part);
        if case == "other files" {
            content.roots = tree.file("another").into();
            tree = Tree::default();
        } else {
            let deep = format!("artifacts/{}file", "d/".repeat(LINKED_DEPTH_MAX));
            let listed = tree.file(&deep);
            content.listed_tree = Some(listed);
            content.roots.linked_tree = Some(listed);
        }
        let broken = f.put_object(4, content, tree).await;
        f.put_lease(4, T0, broken).await;

        let plan = f.plan(None).await;
        assert_eq!(plan.base_snapshot, Some(live), "{case}");
        assert_eq!(plan.source, PlanSource::Other, "{case}");
        let (epoch, restored, _) = recovered(f.recover_lease(None).await);
        assert_eq!((epoch, restored), (5, live), "{case}");
    }
}

/// Of parts that name the same file, or a file and one below it, a repair restores what fits. It
/// says how many it leaves out, and that is what the repair finds as well.
#[tokio::test]
async fn a_repair_counts_the_parts_that_do_not_fit_together() {
    for second in ["artifacts/a/b", "artifacts/a/b/c", "artifacts/a"] {
        let f = Fixture::filled().await;
        let (root, files_part) = f.put_part("file").await;
        let mut content = SnapshotContent::from(root);
        content.files_part = Some(files_part);
        let (linked, one) = f.put_part("artifacts/a/b").await;
        let (_, two) = f.put_part(second).await;
        let (_, last) = f.put_part("artifacts/z").await;
        let two = if one == two {
            // The same file again, in a part of its own.
            let mut tree = Tree::default();
            let root = tree.file(second);
            f.put_object(3, files_content(root.into()), tree).await
        } else {
            two
        };
        content.roots.linked_tree = Some(linked);
        content.parts = vec![one, two, last];
        content.parts.sort_unstable();
        let broken = f.put_object(4, content, Tree::default()).await;
        f.put_lease(4, T0, broken).await;

        let WorkerResponse::RecoverPlan(plan) = f.repair_with_loss(None).await.unwrap() else {
            panic!("expected a plan");
        };
        assert_eq!(plan.lost_from, Some(broken), "{second}");
        assert_eq!((plan.lost_parts, plan.lost_files_total), (1, 0), "{second}");
        let (epoch, _, source) = recovered(f.repair_with_loss(Some(plan.confirmed())).await);
        assert_eq!((epoch, source), (5, RecoveredSource::Store), "{second}");
        assert_eq!(f.check().await.unwrap().failures, [], "{second}");
    }
}
