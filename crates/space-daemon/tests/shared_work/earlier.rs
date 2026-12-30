//! Contributions move from `refs/remotes/space/`, where earlier versions have shown them, to
//! `refs/space/`.

#[cfg(target_os = "linux")]
use super::copied::Copied;
use super::{
    jj_files::{forget_attributes, owner_and_limited, HIDE_COMMITS},
    *,
};
use space_daemon::contributions::earlier::COPIED;

const REFS: &str = "git -C repo/.git for-each-ref --format='%(refname) %(objectname)' \
                    refs/space refs/remotes";
/// The same without the work of the workspace that this host releases itself.
const OF_AGENT_1: &str = "git -C repo/.git for-each-ref --format='%(refname) %(objectname)' \
                          refs/space/agent-1 refs/remotes";
const EARLIER: &str = "git -C repo/.git for-each-ref refs/remotes/space";
/// Bookmarks that `jj` has from the earlier place.
const IMPORTED: &str = "jj bookmark list --all --quiet | grep -A1 agent-1/ || true";

impl Host {
    /// Have the refs as an earlier version leaves them, which knows nothing of the new place.
    async fn as_before(&self) {
        // Git has packed one of them, as `git gc` does.
        self.sh("cd repo/.git
             git for-each-ref --format='%(refname) %(objectname)' refs/space |
               while read -r name oid; do
                 git update-ref \"refs/remotes/${name#refs/}\" $oid; git update-ref -d $name
                 git pack-refs --include 'refs/remotes/space/*/head'
               done")
            .await;
        let vfs = self.daemon.daemon().vfs().await.unwrap();
        let forgotten = vfs.change_shared(|change| change.put_meta(COPIED, b"").map(Some));
        assert!(forgotten.unwrap().is_some());
    }

    /// Stop the daemon, and start it again with the same grant and local store.
    async fn restart(mut self, lab: &Lab, workspaces: &[&str]) -> Self {
        // Otherwise the store is deleted, because the bucket has everything in it.
        let left = self.ipc(SpaceIpcRequest::Unmount {
            ipc_version: IPC_VERSION_V1,
            force: true,
            offline: true,
            discard: false,
        });
        let left = left.await;
        let is_kept = matches!(
            left,
            SpaceIpcResponse::Unmounted {
                store_retained: true,
                ..
            }
        );
        assert!(is_kept, "{left:?}");
        self.daemon.shutdown().await.unwrap();
        self.daemon = lab.start_daemon(&self.node, false);
        self.grant(lab, workspaces).await;
        self
    }
}

/// The refs of `refs` at the earlier place.
fn earlier(refs: &str) -> String {
    refs.replace("refs/space/", "refs/remotes/space/")
}

/// `jj` has imported the refs, and the user has built on them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refs_move_and_jj_hides_nothing_of_what_it_had_imported() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x8b);
    let (owner, limited) = owner_and_limited(&lab).await;
    limited.work(&["one", "two"]).await;
    limited.publish("agent-1").await;
    owner.follow().await;
    forget_attributes().await;
    let refs = owner.sh(REFS).await;
    assert_eq!(
        refs,
        format!("refs/space/agent-1/head {}", limited.current().await)
    );
    owner.as_before().await;
    owner.prints(REFS, &earlier(&refs)).await;
    owner
        .sh("cd ws/agent-2; jj new --quiet agent-1/head@space
             echo mine > mine; jj commit --quiet -m mine")
        .await;
    // The operations that name the bookmarks of the earlier place reach the other host.
    owner.exchange().await;
    limited.exchange_limited().await;
    limited.loses_nothing(&["one", "two"]).await;

    // Nothing was contributed since, and still they are moved.
    owner.follow().await;
    owner.prints(REFS, &refs).await;
    forget_attributes().await;
    let said = owner
        .sh("cd ws/agent-2; jj status 2>&1; cat one two mine")
        .await;
    assert!(!said.contains("Abandoned"), "{said}");
    let known = owner.sh(&format!("cd ws/agent-2; {IMPORTED}")).await;
    assert!(!known.contains("@space"), "{known}");
    owner.exchange().await;
    limited.exchange_limited().await;
    limited.loses_nothing(&["one", "two"]).await;
    owner.stop().await;
    limited.stop().await;
}

/// The refs that `jj` has imported stay until their commits cannot be hidden. The new place has
/// what others contribute meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_earlier_refs_stay_while_jj_would_hide_their_commits() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x8c);
    let (owner, limited) = owner_and_limited(&lab).await;
    limited.work(&["one"]).await;
    limited.publish("agent-1").await;
    owner.follow().await;
    forget_attributes().await;
    let refs = owner.sh(REFS).await;
    owner.as_before().await;
    owner
        .sh(&format!(
            "cd ws/agent-2; jj new --quiet agent-1/head@space; {HIDE_COMMITS}"
        ))
        .await;
    owner.attach("agent-2", false).await;
    // Nobody asks for the setting of a repository that no held workspace uses.
    owner.release("agent-2").await;
    // They are at the new place as soon as the Space is mounted, before anything else is done.
    let owner = owner.restart(&lab, &[]).await;
    let both = format!("{}\n{refs}", earlier(&refs));
    owner.prints(OF_AGENT_1, &both).await;
    owner.follow().await;
    owner.prints(OF_AGENT_1, &both).await;
    owner.attach("agent-2", false).await;
    owner.follow().await;
    owner.prints(OF_AGENT_1, &both).await;

    limited.work(&["two"]).await;
    limited.publish("agent-1").await;
    owner.follow().await;
    let newer = format!("refs/space/agent-1/head {}", limited.current().await);
    owner
        .prints(OF_AGENT_1, &format!("{}\n{newer}", earlier(&refs)))
        .await;
    forget_attributes().await;
    let said = owner.sh("cd ws/agent-2; jj status 2>&1; cat one").await;
    assert!(!said.contains("Abandoned"), "{said}");

    owner
        .sh(&format!(
            "cd ws/agent-2; {}",
            HIDE_COMMITS.replace("true", "false")
        ))
        .await;
    owner.attach("agent-2", false).await;
    owner.follow().await;
    owner.prints(OF_AGENT_1, &newer).await;
    forget_attributes().await;
    let said = owner.sh("cd ws/agent-2; jj status 2>&1; cat one").await;
    assert!(!said.contains("Abandoned"), "{said}");
    owner.stop().await;
    limited.stop().await;
}

async fn rev(host: &Host, name: &str) -> String {
    host.sh(&format!("git -C ws/agent-1 rev-parse {name}"))
        .await
}

/// A host that goes back to an earlier version for a while has the newer refs at the earlier place.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn what_an_earlier_version_has_shown_meanwhile_is_not_lost() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x8d);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.publish("agent-1").await;
    b.follow().await;
    forget_attributes().await;
    let old = b.sh(REFS).await;
    a.sh("cd ws/agent-1; echo two > two.txt; git add .; git commit -qm two")
        .await;
    a.publish("agent-1").await;
    b.follow().await;
    forget_attributes().await;
    let new = b.sh(REFS).await;
    assert_ne!(old, new);
    // It has shown the new commit there, and left the new place alone.
    let back = old.lines().map(|line| {
        let (name, oid) = line.split_once(' ').unwrap();
        let earlier = earlier(name);
        format!("git update-ref {earlier} {name}; git update-ref {name} {oid}")
    });
    let back = back.collect::<Vec<_>>().join("\n");
    b.sh(&format!("cd repo/.git\n{back}")).await;
    // It has also restored a quarantine, which nothing shows again. This version has shown another.
    let (restored, other) = ("agent-1@epoch-3/topic", "agent-1@epoch-4/topic");
    b.sh(&format!(
        "cd repo/.git; new=$(git rev-parse refs/remotes/space/agent-1/main)
         git update-ref refs/remotes/space/{restored} $new
         git update-ref refs/remotes/space/{other} $new~1
         git update-ref refs/space/{other} $new"
    ))
    .await;
    let b = b.restart(&lab, &["agent-1", "agent-2"]).await;
    b.follow().await;
    let commit = new.lines().next().unwrap().split_once(' ').unwrap().1;
    let quarantines = format!("refs/space/{restored} {commit}\nrefs/space/{other} {commit}");
    // Git sorts `@` behind `/`.
    b.prints(REFS, &format!("{new}\n{quarantines}")).await;
    a.stop().await;
    b.stop().await;
}

/// The refs could not be copied when the Space was mounted, and newer ones are shown since.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn older_refs_do_not_replace_newer_ones_if_the_first_copy_has_failed() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xaa);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.publish("agent-1").await;
    b.follow().await;
    let old = rev(&a, "main").await;
    a.sh("cd ws/agent-1; echo two > two.txt; git add .; git commit -qm two")
        .await;
    a.publish("agent-1").await;
    b.follow().await;
    forget_attributes().await;
    let new = b.sh(REFS).await;
    b.sh(&format!(
        "cd repo/.git; for name in agent-1/main agent-1/head agent-1@epoch-3/topic; do
           git update-ref refs/remotes/space/$name {old}
         done"
    ))
    .await;
    let vfs = b.daemon.daemon().vfs().await.unwrap();
    let forgotten = vfs.change_shared(|change| change.put_meta(COPIED, b"").map(Some));
    assert!(forgotten.unwrap().is_some());
    b.follow().await;
    let expected = format!("{new}\nrefs/space/agent-1@epoch-3/topic {old}");
    b.prints(REFS, &expected).await;
    a.stop().await;
    b.stop().await;
}

/// Neither place is shared, whoever has written there. Only its own name makes a ref managed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn neither_place_is_published_but_their_neighbours_are() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x8e);
    let (a, b) = (lab.publisher().await, lab.publisher().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    // Files of their own: a name that begins like a managed one was taken for one of them.
    a.sh(
        "cd repo/.git; git branch space main; git branch space-x main
         for name in refs/space/agent-9/x refs/space/mine refs/remotes/space/agent-9/x \
           refs/remotes/space/mine refs/space-diverged/tags/v1-0a0b0c0d refs/spaces/x; do
           git update-ref $name main
         done",
    )
    .await;
    a.exchange().await;
    assert_eq!(a.shared().await.unpublished, Vec::<String>::new());
    b.exchange().await;
    let all = "git -C repo/.git for-each-ref --format='%(refname)'";
    let expected = "refs/heads/main\nrefs/heads/space\nrefs/heads/space-x\n\
                    refs/space-diverged/tags/v1-0a0b0c0d\nrefs/spaces/x";
    b.prints(all, expected).await;
    // What is at the earlier place is only left over.
    a.follow().await;
    a.prints(EARLIER, "").await;
    a.stop().await;
    b.stop().await;
}

/// The names that the guides use, in a workspace and beside a branch that are called `space`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn git_finds_the_work_of_others_by_its_short_name() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0x8f);
    let workspaces = ["agent-1", "space"];
    let (a, b) = (
        lab.host_for(&workspaces).await,
        lab.host_for(&workspaces).await,
    );
    a.attach("space", false).await;
    a.sh(&GIT_REPOSITORY.replace("agent-1", "space")).await;
    a.sh("cd ws/space; git branch space; git switch -qc feature
          echo two > two.txt; git add .; git commit -qm two")
        .await;
    a.publish("space").await;
    b.follow().await;
    b.attach("agent-1", false).await;
    b.sh(
        "git -C repo/.git worktree add -q -b mine \"$PWD/ws/agent-1\" space/space/main
          git -C repo/.git branch space main 2> /dev/null || git -C repo/.git branch space mine",
    )
    .await;
    b.prints(
        "git -C ws/agent-1 for-each-ref --format='%(refname:short)' refs/space",
        "space/space/feature\nspace/space/head\nspace/space/main\nspace/space/space",
    )
    .await;
    let used = b
        .sh("cd ws/agent-1; git log --format=%s space/space/feature
             git merge -q space/space/feature; cat two.txt
             git branch theirs space/space/feature; git log -1 --format=%s theirs")
        .await;
    assert_eq!(used, "two\none\ntwo\ntwo");
    // A branch of them is an ordinary one.
    b.publish("agent-1").await;
    a.follow().await;
    a.prints(
        "git -C repo/.git log -1 --format=%s space/agent-1/theirs",
        "two",
    )
    .await;
    a.stop().await;
    b.stop().await;
}

/// The place belongs to the daemon, also if a ref has the name of one of its directories.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refs_of_programs_give_way_to_the_work_of_others() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xa8);
    let (a, b) = (lab.host().await, lab.host().await);
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.publish("agent-1").await;
    let expected = "refs/space/agent-1/head\nrefs/space/agent-1/main";
    let names = "git -C repo/.git for-each-ref --format='%(refname)' refs/space";
    let make = "own=$(git -C repo/.git commit-tree -m own $(git -C repo/.git mktree < /dev/null))";
    b.sh(&format!(
        "{make}; git -C repo/.git update-ref refs/space $own"
    ))
    .await;
    b.follow().await;
    b.prints(names, expected).await;
    for (number, change) in [
        "update-ref refs/space/agent-1/x $own",
        "update-ref refs/space/agent-1/main $own",
        "update-ref -d refs/space/agent-1/main; git -C repo/.git update-ref -d \
         refs/space/agent-1/head; git -C repo/.git update-ref refs/space/agent-1 $own",
        "update-ref -d refs/space/agent-1/main; git -C repo/.git update-ref -d \
         refs/space/agent-1/head; git -C repo/.git update-ref refs/space $own; \
         git -C repo/.git pack-refs --all",
    ]
    .iter()
    .enumerate()
    {
        b.sh(&format!("{make}; git -C repo/.git {change}")).await;
        a.sh(&format!(
            "cd ws/agent-1; echo {number} > n.txt; git add .; git commit -qm {number}"
        ))
        .await;
        a.publish("agent-1").await;
        b.follow().await;
        b.prints(names, expected).await;
        let main = rev(&a, "main").await;
        b.prints("git -C repo/.git rev-parse refs/space/agent-1/main", &main)
            .await;
    }
    a.stop().await;
    b.stop().await;
}

/// What a restored quarantine shows is shown by nothing again, so it moves with the rest.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_local_copy_moves_the_refs_on_the_disk() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xa9);
    let a = lab.host().await;
    a.attach("agent-1", false).await;
    a.sh(GIT_REPOSITORY).await;
    a.publish("agent-1").await;
    let b = Copied::new(&lab, "agent-2").await;
    b.follow().await;
    forget_attributes().await;
    let refs = b.sh(REFS).await;
    assert_eq!(refs.lines().count(), 2, "{refs}");
    // The store has them at the earlier place, as well as one of a quarantine.
    let vfs = b.daemon.daemon().vfs().await.unwrap();
    vfs.change_shared(|change| {
        let git = "repo/.git/refs";
        for path in change.files(&format!("{git}/space")).unwrap() {
            let content = change.read(&path).unwrap().unwrap();
            for place in ["agent-1", "agent-1@epoch-3"] {
                let path =
                    path.replace("refs/space/agent-1", &format!("refs/remotes/space/{place}"));
                change.put(&path, space_nfs::Staged::local(0o644, content.clone()))?;
            }
        }
        change.remove(&format!("{git}/space"))?;
        change.put_meta(COPIED, b"").map(Some)
    })
    .unwrap();
    let daemon = b.daemon.daemon();
    Box::pin(daemon.publish_shared()).await.unwrap();
    let restored = refs.replace("agent-1/", "agent-1@epoch-3/");
    let all = format!("{refs}\n{restored}");
    b.prints(REFS, &earlier(&all)).await;
    b.follow().await;
    b.prints(REFS, &all).await;
    b.0.stop().await;
    a.stop().await;
}
