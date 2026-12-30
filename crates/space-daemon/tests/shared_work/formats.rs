//! Branches of a host that is outdated for its Space, with the real Git.

use super::*;
use space_core::{
    crypto::{s3_keys, sign_space_format},
    ports::PutCondition,
};

const MAIN: &str = "git -C repo/.git rev-parse refs/heads/main";
const REFS: &str = "git -C repo/.git for-each-ref --format='%(refname)' refs/heads";

impl Lab {
    /// Have the hosts that start from now on be newer, and raise the format of the Space for them.
    async fn renew(&mut self) {
        self.format = SPACE_FORMAT + 1;
        let record = sign_space_format(&self.auth.root, self.format).unwrap();
        let bytes = serde_json::to_vec(&record).unwrap();
        let any = PutCondition::Unconditional;
        let put = self.store.put(s3_keys::format_record(), bytes, any);
        put.await.unwrap();
    }
}

impl Host {
    async fn exchange_anyway(&self) -> SharedPublicationStatus {
        let _ = Box::pin(self.daemon.daemon().publish_shared()).await;
        self.shared().await
    }

    /// Commit a file `name` in `agent-1`, and return the commit.
    async fn commit_in(&self, workspace: &str, name: &str) -> String {
        self.sh(&format!(
            "cd ws/{workspace}; echo {name} > {name}.txt; git add .; git commit -qm {name}
             git rev-parse HEAD"
        ))
        .await
    }

    /// End the daemon without storing anything, and go on with one of the format of `lab`.
    async fn update(self, lab: &Lab) -> Self {
        let unmount = |offline| SpaceIpcRequest::Unmount {
            ipc_version: IPC_VERSION_V1,
            force: false,
            offline,
            discard: false,
        };
        // What this host cannot store for all is not given up.
        let SpaceIpcResponse::Error { reason, .. } = self.ipc(unmount(false)).await else {
            panic!("the branches were given up");
        };
        assert!(reason.contains("--offline"), "{reason}");
        let ended = self.ipc(unmount(true)).await;
        assert!(
            matches!(
                ended,
                SpaceIpcResponse::Unmounted {
                    store_retained: true,
                    ..
                }
            ),
            "{ended:?}"
        );
        let Self {
            node,
            daemon,
            _guard: guard,
            ..
        } = self;
        daemon.shutdown().await.unwrap();
        // It unmounts what is there when it is dropped, which must not be the next mount.
        drop(guard);
        lab.host_on(node, &[], false).await
    }
}

/// Its commits reach a newer host with its workspace. After an update its branches are published,
/// and one that has moved elsewhere is kept beside the stored one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_outdated_host_contributes_its_commits_and_publishes_them_after_an_update() {
    if !can_mount() {
        return;
    }
    let mut lab = Lab::new(0xB9);
    let older = lab.publisher().await;
    older.attach("agent-1", false).await;
    older.sh(GIT_REPOSITORY).await;
    older.flush("agent-1").await;
    older.exchange().await;
    let shared_main = older.sh(MAIN).await;

    lab.renew().await;
    let newer = lab.publisher().await;
    newer.exchange().await;
    newer.attach("agent-2", false).await;
    newer
        .sh("git -C repo/.git worktree add -q -b topic \"$PWD/ws/agent-2\" main")
        .await;
    let of_newer = newer.commit_in("agent-2", "newer").await;
    newer
        .sh("git -C repo/.git update-ref refs/heads/main topic")
        .await;
    newer.exchange().await;

    let of_older = older.commit_in("agent-1", "older").await;
    older.sh("git -C repo/.git branch side main").await;
    assert_eq!(
        older.exchange_anyway().await.state,
        SharedPublicationState::Outdated
    );
    // It shows what it had, and its own.
    older.prints(REFS, "refs/heads/main\nrefs/heads/side").await;
    older.prints(MAIN, &of_older).await;
    assert_ne!(of_older, shared_main);

    // The next flush brings its commits to the others, beside their own branches.
    older.flush("agent-1").await;
    newer.follow().await;
    let contributed = "git -C repo/.git rev-parse refs/space/agent-1/main";
    newer.prints(contributed, &of_older).await;
    newer.prints(MAIN, &of_newer).await;

    let updated = older.update(&lab).await;
    updated.exchange().await;
    newer.exchange().await;
    updated.exchange().await;
    for host in [&updated, &newer] {
        host.prints("git -C repo/.git rev-parse refs/heads/side", &of_older)
            .await;
        // Both histories are there. The one that was stored first keeps the name.
        let diverged = "git -C repo/.git for-each-ref --format='%(objectname)' \
                        'refs/heads/space-diverged/main-*'";
        host.prints(diverged, &of_older).await;
    }
    newer.prints(MAIN, &of_newer).await;
    // It is checked out there, so it does not move under the files.
    updated.prints(MAIN, &of_older).await;
    let stored = "git -C repo/.git rev-parse space-shared/main";
    updated.prints(stored, &of_newer).await;
    assert_eq!(
        updated.exchange_anyway().await.state,
        SharedPublicationState::Clean
    );
    updated.stop().await;
    newer.stop().await;
}

/// Large files are fetched after a pass, and the workspace may have been stored anew by then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_outdated_host_fetches_no_large_object_that_a_pass_has_left() {
    if !can_mount() {
        return;
    }
    for is_outdated in [false, true] {
        let mut lab = Lab::new(0xBA);
        let (a, b) = (lab.host().await, lab.host().await);
        a.attach("agent-1", false).await;
        a.sh(GIT_REPOSITORY).await;
        let bytes = CONTRIBUTED_OBJECT_MEMORY_BYTES + 1;
        let big = format!("cd ws/agent-1; head -c {bytes} /dev/urandom > big; git add big");
        a.sh(&format!("{big}; git commit -qm big")).await;
        let oid = a.sh("git -C ws/agent-1 rev-parse HEAD:big").await;
        a.publish("agent-1").await;
        let daemon = b.daemon.daemon();
        Box::pin(daemon.apply_contributions()).await;
        if is_outdated {
            lab.renew().await;
        }
        Box::pin(daemon.fetch_large_objects()).await;
        let (directory, file) = oid.split_at(2);
        let object = format!("repo/.git/objects/{directory}/{file}");
        assert_eq!(b.served(&object).await.is_none(), is_outdated);
        let is_shown = b.shared().await.state == SharedPublicationState::Outdated;
        assert_eq!(is_shown, is_outdated);
        a.stop().await;
        b.stop().await;
    }
}
