//! Work on a Mac whose processes have extended attributes, like `com.apple.provenance`. Its kernel
//! then makes a file `._<name>` for every file and directory that a program makes, also for those
//! of Git and `jj`. Here a script makes them, with the same content, after each step.

use super::*;

/// Make the files that macOS keeps for all that has none yet. The server refuses some, as in
/// `repo/.git/worktrees`, and macOS goes on without them.
const DRESS: &str = r#"
    { printf '\0\5\26\7'; head -c 4092 /dev/zero; } > "$HOME/attributes"
    find repo/.git repo/.jj artifacts shared ws/agent-1 -mindepth 1 \
        ! -name '._*' ! -path '*/kleya-space*' ! -path 'artifacts/.ws*' \
        ! -path 'shared/claims*' ! -type l | while read -r path; do
        beside="${path%/*}/._${path##*/}"
        test -e "$beside" || cp "$HOME/attributes" "$beside" 2>/dev/null || true
    done"#;
const FSCK: &str = "git -C repo/.git fsck --strict --no-dangling 2>&1";
/// Files that Git and `jj` list and read.
const LISTED: &str = "find repo -name '._*'";

impl Host {
    /// Run a script, and make what macOS would have made by its end.
    async fn on_macos(&self, script: &str) {
        self.sh(&format!("({script}\n)\n{DRESS}")).await;
        for path in ["repo/.git/._HEAD", "repo/.git/refs/._heads"] {
            assert!(self.served(path).await.is_some(), "{path}");
        }
    }

    async fn assert_all_is_stored(&self) {
        let shared = self.shared().await;
        assert_eq!(shared.state, SharedPublicationState::Clean, "{shared:?}");
        assert_eq!(shared.last_error, None);
        assert!(shared.unpublished.is_empty(), "{shared:?}");
        let ended = self.unmount(false).await;
        let SpaceIpcResponse::Unmounted { store_retained, .. } = ended else {
            panic!("not unmounted: {ended:?}");
        };
        assert!(!store_retained);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn work_on_macos_is_stored_as_a_whole_and_git_finds_no_damage() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x61);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.on_macos(GIT_REPOSITORY).await;
    a.on_macos(
        "echo built > artifacts/new; mv artifacts/new artifacts/out
         cd ws/agent-1; mkdir src; echo two > src/two.txt; git add -A; git commit -qm two",
    )
    .await;
    assert_eq!(a.sh(LISTED).await, "");
    let checked = a.sh(FSCK).await;
    assert!(!checked.contains("._"), "{checked}");
    a.publish("agent-1").await;
    assert_eq!(a.artifacts().await, [("out".to_owned(), true)]);
    // Work that no other host gets is still named.
    a.on_macos("git -C repo/.git update-ref refs/notes/mine main")
        .await;
    a.publish("agent-1").await;
    assert_eq!(a.shared().await.unpublished, ["refs/notes/mine"]);
    a.on_macos("git -C repo/.git update-ref -d refs/notes/mine")
        .await;
    a.publish("agent-1").await;

    let head = a.sh("git -C ws/agent-1 rev-parse HEAD").await;
    a.assert_all_is_stored().await;
    b.attach("agent-1", true).await;
    b.prints("git -C ws/agent-1 rev-parse HEAD", &head).await;
    b.prints("git -C ws/agent-1 status --porcelain", "").await;
    b.prints("find ws/agent-1 repo artifacts -name '._*'", "")
        .await;
    for path in [
        "ws/agent-1/._one.txt",
        "repo/.git/._HEAD",
        "repo/.git/refs/._heads",
    ] {
        assert_eq!(b.served(path).await, None, "{path}");
    }
    b.stop().await;
    a.node.kleyad.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosts_that_share_everything_get_no_attributes_of_macos() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x62);
    let (a, b) = (lab.publisher().await, lab.publisher().await);
    a.attach("agent-1", false).await;
    a.on_macos(JJ_REPOSITORY).await;
    let log = "cd ws/agent-1; jj log --no-graph -T 'commit_id ++ \"\\n\"'";
    for step in 0..3 {
        let change = format!(
            "cd ws/agent-1; echo {step} > step.txt; jj describe --quiet -m {step}; jj new --quiet
             cp step.txt ../../artifacts/new; mv ../../artifacts/new ../../artifacts/{step}
             echo {step} > ../../shared/plan.txt"
        );
        a.on_macos(&change).await;
        // `jj` reads its index and its operations, and says nothing of other files there.
        let logs = format!("{log}; jj op log --no-graph -T 'description ++ \"\\n\"'");
        let printed = a.sh(&logs).await;
        assert!(
            !printed.contains("._") && !printed.contains("rror"),
            "{printed}"
        );
    }
    a.exchange().await;
    b.exchange().await;
    assert_eq!(a.shared().await.unpublished, Vec::<String>::new());
    b.prints("ls -A artifacts; cat shared/plan.txt", "0\n1\n2\n2")
        .await;
    b.prints("find repo shared -name '._*'", "").await;
    let heads = "ls repo/.jj/repo/op_heads/heads";
    let expected = a.sh(heads).await;
    b.prints(heads, &expected).await;
    let checked = a.sh(FSCK).await;
    assert!(!checked.contains("._"), "{checked}");
    let expected = a.sh(log).await;
    a.release("agent-1").await;
    b.attach("agent-1", false).await;
    b.prints(log, &expected).await;
    a.assert_all_is_stored().await;
    b.stop().await;
    a.node.kleyad.stop().await;
}

/// The attributes of a branch are still there when the branch and its directory are to go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn git_removes_directories_that_have_only_attributes_of_macos() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x63);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.on_macos(GIT_REPOSITORY).await;
    a.on_macos("git -C repo/.git branch topic/one").await;
    // A branch cannot have the name of a directory, so Git has to remove that one first.
    a.on_macos("git -C repo/.git branch -D topic/one; git -C repo/.git branch topic")
        .await;
    let refs = "git -C repo/.git for-each-ref --format='%(refname)'";
    a.prints(refs, "refs/heads/main\nrefs/heads/topic").await;
    a.publish("agent-1").await;
    a.assert_all_is_stored().await;
    a.node.kleyad.stop().await;
}
