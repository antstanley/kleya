//! A new holder of a workspace of `jj` whose daemon is killed at each step of taking it over.
//!
//! If the operations of `jj` counted before the refs that they name were there, the next command
//! of `jj` would take those for deleted.

use super::{jj_files::forget_attributes, *};
use crate::{
    crashes::{at_steps, authority, bucket::Bucket},
    TestKleyad,
};
use kleya_net::HostIdentity;
use space_nfs::crash::steps_taken;
use std::fs;

const REFS: [&str; 3] = [
    "refs/heads/feat",
    "refs/remotes/origin/feat",
    "refs/tags/v1",
];
const HEADS: &str = "repo/.jj/repo/op_heads/heads";

impl Lab {
    /// The Space in the bucket of `root`, which outlives this process.
    async fn at(root: &Path) -> Self {
        let clock = Arc::new(FakeClock::new(T0));
        let time = Arc::clone(&clock) as Arc<dyn Clock>;
        let store = Bucket::open(&root.join("bucket"), time);
        let auth = authority();
        if store.list("").await.unwrap().is_empty() {
            auth.init_in(&store).await;
        }
        Self {
            auth,
            clock,
            store: Arc::new(store),
            limit: 4 * STEP_LIMIT,
        }
    }

    /// The host `name` in `root`, with what it had when its last process ended.
    async fn host_again(&self, root: &Path, name: &str) -> Host {
        let (place, before) = (root.join(name), root.join(format!("{name}-before")));
        // The mount of a daemon that was killed is still there, and nobody answers it.
        drop(MountGuard::new(&place.join("mnt")));
        let is_known = place.exists();
        if is_known {
            fs::rename(&place, &before).unwrap();
        }
        let mut dir = tempfile::Builder::new();
        let tmp = dir.prefix(name).rand_bytes(0).tempdir_in(root).unwrap();
        if is_known {
            for kept in ["identity", "state", "cache", "home"] {
                if before.join(kept).exists() {
                    fs::rename(before.join(kept), place.join(kept)).unwrap();
                }
            }
            fs::remove_dir_all(&before).unwrap();
        }
        let identity = place.join("identity");
        fs::create_dir_all(&identity).unwrap();
        let identity = HostIdentity::load_or_create(&identity, !is_known).unwrap();
        let node = Node {
            kleyad: TestKleyad::start_as(place.join("run"), identity).await,
            tmp,
            mounts: Arc::default(),
            system_mounts: None,
        };
        self.host_on(node, &["agent-1"], false).await
    }
}

/// Contribute a workspace whose operations name a pushed bookmark and a tag.
pub(crate) async fn release(root: &Path) {
    let lab = Lab::at(root).await;
    let host = lab.host_again(root, "a").await;
    host.attach("agent-1", false).await;
    host.sh(JJ_REPOSITORY).await;
    host.sh("git init -q --bare \"$HOME/origin.git\"; cd ws/agent-1
         jj git remote add origin \"$HOME/origin.git\"
         echo work > work; jj commit --quiet -m work
         jj bookmark create --quiet feat -r @-; jj git push --quiet --bookmark feat
         jj git export --quiet
         git -C ../../repo/.git tag -a v1 -m one feat
         jj git import --quiet; jj commit --quiet -m more")
        .await;
    let names = host.jj_names().await;
    assert!(
        names.contains("feat origin ") && names.contains("v1 "),
        "{names}"
    );
    fs::write(root.join("names"), names).unwrap();
    host.release("agent-1").await;
    host.stop().await;
}

/// Take that workspace. The steps before are those of every mount.
pub(crate) async fn take(root: &Path) {
    let lab = Lab::at(root).await;
    let host = lab.host_again(root, "b").await;
    fs::write(root.join("first"), steps_taken().to_string()).unwrap();
    host.attach("agent-1", false).await;
    // Nothing else unmounts it if the process gets this far. The files are for the next one.
    let Host {
        _guard: guard,
        node,
        ..
    } = host;
    drop(guard);
    std::mem::forget(node);
}

/// The next daemon never has the operations without the refs, and ends with both.
async fn check(root: PathBuf) {
    let lab = Lab::at(&root).await;
    let host = lab.host_again(&root, "b").await;
    if host.has_heads().await {
        let packed = host.served("repo/.git/packed-refs").await;
        let packed = String::from_utf8(packed.unwrap_or_default()).unwrap();
        for name in REFS {
            let loose = host.served(&format!("repo/.git/{name}")).await;
            assert!(packed.contains(name) || loose.is_some(), "no {name}");
        }
    }
    host.attach("agent-1", false).await;
    host.follow().await;
    assert!(host.has_heads().await);
    forget_attributes().await;
    let said = host
        .sh("cd ws/agent-1; jj status 2>&1; jj log 2>&1; cat work")
        .await;
    assert!(!said.contains("Abandoned"), "{said}");
    let names = fs::read_to_string(root.join("names")).unwrap();
    assert_eq!(host.jj_names().await, names);
    host.stop().await;
}

impl Host {
    /// Whether an operation of `jj` counts here.
    pub(super) async fn has_heads(&self) -> bool {
        let vfs = self.daemon.daemon().vfs().await.unwrap();
        let Some(heads) = vfs.lookup_rel_path(HEADS).unwrap() else {
            return false;
        };
        let names = vfs.store().get_dirents(heads).unwrap();
        names.iter().any(|(name, _)| name != "lock")
    }
}

mod a_daemon_that_is_killed_before_the_heads_leaves_none_without_their_refs {
    use super::*;

    const PARTS: u64 = 2;

    fn part(part: u64) {
        if can_mount() {
            let before = ["release a workspace of jj"];
            at_steps(&before, "take a workspace of jj", (part, PARTS), check);
        }
    }

    #[test]
    fn part_1() {
        part(0);
    }

    #[test]
    fn part_2() {
        part(1);
    }
}
