//! A daemon with a local copy that is killed at each step, from the attach to the unmount.

use super::*;
use crate::disk_support::git_in;
use std::os::unix::fs::PermissionsExt;

/// How often the daemon is asked to go on until a workspace has to be there.
const TRIES_MAX: u32 = 10;

/// A copy of the machine in `root`. It is on a real disk, which `root` may not be.
fn place_of(root: &Path) -> PathBuf {
    let name = root.file_name().unwrap();
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("copy-of-{}", name.display()))
}

/// Deletes what is left of a copy, also after a failure.
struct Leftovers(PathBuf);

impl Drop for Leftovers {
    fn drop(&mut self) {
        if self.0.exists() {
            let mut chmod = Command::new("chmod");
            drop(chmod.args(["-R", "u+rwx"]).arg(&self.0).status());
            drop(fs::remove_dir_all(&self.0));
        }
    }
}

impl Machine {
    async fn copy_to(&self, path: &Path) -> SpaceIpcResponse {
        let ipc_version = IPC_VERSION_V1;
        let enroll = self.ask(SpaceIpcRequest::EnrollInfo { ipc_version }).await;
        let now = self.clock.now_unix();
        let (role, until) = (GrantRole::Writer, now + DAY);
        let named = vec![workspace()];
        let mut request = build_custom_attach_request(&self.auth, &enroll, role, named, now, until);
        if let SpaceIpcRequest::AttachGrant {
            mountpoint,
            headless,
            copy,
            workspace: wanted,
            ..
        } = &mut request
        {
            *mountpoint = Some(path.display().to_string());
            (*headless, *copy, *wanted) = (false, true, Some(workspace()));
        }
        self.ask(request).await
    }

    /// Flush what programs have changed in the copy.
    async fn flush_copy(&self) -> SpaceIpcResponse {
        self.ask(SpaceIpcRequest::WsFlush {
            ipc_version: IPC_VERSION_V1,
            workspace: workspace(),
        })
        .await
    }

    async fn has_left_copy(&self) -> bool {
        let ipc_version = IPC_VERSION_V1;
        match self.ask(SpaceIpcRequest::Status { ipc_version }).await {
            SpaceIpcResponse::Status { copy, .. } => copy.is_some(),
            SpaceIpcResponse::Error { .. } => false,
            other => panic!("expected a status, got {other:?}"),
        }
    }
}

/// Every file below `dir`, or `None` if there is no such directory.
fn on_disk(dir: &Path) -> Option<Files> {
    let mut open = vec![(dir.to_path_buf(), String::new())];
    let mut found = Files::new();
    if !dir.is_dir() {
        return None;
    }
    while let Some((dir, prefix)) = open.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = format!("{prefix}{}", entry.file_name().display());
            if entry.file_type().unwrap().is_dir() {
                open.push((entry.path(), format!("{path}/")));
            } else {
                found.insert(path, fs::read(entry.path()).unwrap());
            }
        }
    }
    Some(found)
}

/// Copy the workspace in and edit it. No pass has read the edits yet. Marks say what must last
/// from then on.
async fn edit_copy(host: &Machine, root: &Path) -> PathBuf {
    let path = place_of(root);
    assert_ok(&host.copy_to(&path).await);
    let there = path.join("ws/dev");
    while !there.exists() {
        host.daemon.daemon().tend_local_copy().await;
    }
    mark(root, "there");
    fs::write(there.join("a"), b"second").unwrap();
    fs::write(there.join("new"), chunk(2)).unwrap();
    fs::remove_file(there.join("c")).unwrap();
    fs::create_dir(there.join("sub")).unwrap();
    fs::rename(there.join("big"), there.join("sub/big")).unwrap();
    mark(root, "edited");
    there
}

fn write_late_to(there: &Path, root: &Path) {
    fs::write(there.join("late"), b"late").unwrap();
    mark(root, "late");
}

/// Work in a copy and end it.
pub(super) async fn work(root: &Path) {
    let host = Machine::start(root, "a").await;
    let there = edit_copy(&host, root).await;
    assert_ok(&host.flush_copy().await);
    mark(root, "flushed");
    write_late_to(&there, root);
    assert!(!is_retained(&host.unmount(false, false).await));
    mark(root, "released");
}

/// Note that another test has killed a child at every step up to now.
fn note_first_step(root: &Path) {
    fs::write(root.join("first"), steps_taken().to_string()).unwrap();
}

/// Lose the workspace of a copy to another host, with edits that no pass has read.
pub(super) async fn lose(root: &Path) {
    let host = Machine::start(root, "a").await;
    let there = edit_copy(&host, root).await;
    host.daemon.daemon().tend_local_copy().await;
    note_first_step(root);
    take_over(root).await;
    write_late_to(&there, root);
    host.clock.advance(LEASE_HEARTBEAT_SECONDS);
    assert_eq!(host.daemon.daemon().heartbeat().await, 1);
    assert!(!there.exists());
}

/// Let the grant end while a program has edits that no pass has read.
pub(super) async fn outlive_the_grant(root: &Path) {
    let host = Machine::start(root, "a").await;
    let there = edit_copy(&host, root).await;
    host.daemon.daemon().tend_local_copy().await;
    note_first_step(root);
    write_late_to(&there, root);
    host.clock.advance(DAY);
    host.daemon.daemon().evict_ended_grant_if_needed().await;
    assert!(!place_of(root).exists());
}

fn git(dir: &Path, args: &[&str]) -> String {
    let done = git_in(dir, args);
    let said = String::from_utf8_lossy(&done.stderr);
    assert!(done.status.success(), "{args:?}: {said}");
    String::from_utf8(done.stdout).unwrap().trim().to_owned()
}

/// What Git has in the workspace and of its branches.
fn git_state(path: &Path) -> String {
    let there = path.join("ws/dev");
    let refs = [
        "for-each-ref",
        "--format=%(refname) %(objectname)",
        "refs/heads",
    ];
    let asked: [&[&str]; 4] = [
        &["symbolic-ref", "HEAD"],
        &["rev-parse", "HEAD"],
        &refs,
        &["ls-files", "--stage"],
    ];
    asked.map(|args| git(&there, args)).join("\n")
}

/// Leave a workspace with two branches, a commit on each, and a staged file.
pub(super) async fn commit(root: &Path) {
    let host = Machine::start(root, "a").await;
    let path = place_of(root);
    let _leftovers = Leftovers(path.clone());
    attach(&host, &path).await;
    let there = path.join("ws/dev");
    git(
        &path.join("repo"),
        &[
            "worktree",
            "add",
            "-q",
            "--orphan",
            "-b",
            "one",
            "../ws/dev",
        ],
    );
    for branch in ["one", "two"] {
        if branch == "two" {
            git(&there, &["switch", "-qc", branch]);
        }
        fs::write(there.join("file"), branch).unwrap();
        git(&there, &["add", "file"]);
        git(&there, &["commit", "-qm", branch]);
    }
    fs::write(there.join("staged"), chunk(3)).unwrap();
    git(&there, &["add", "staged"]);
    fs::write(root.join("before"), git_state(&path)).unwrap();
    assert_ok(&host.flush_copy().await);
    assert!(!is_retained(&host.unmount(false, false).await));
}

/// Copy that workspace in, and commit once more.
pub(super) async fn go_on_with_commits(root: &Path) {
    let host = Machine::start(root, "a").await;
    let path = place_of(root);
    attach(&host, &path).await;
    let there = path.join("ws/dev");
    git(&there, &["commit", "-qm", "three"]);
    fs::write(root.join("after"), git_state(&path)).unwrap();
    assert_ok(&host.flush_copy().await);
    mark(root, "flushed");
}

/// Every branch, the index and the commits are as they were, no second copy of a branch was made,
/// and the next host gets the same.
async fn check_commits(root: PathBuf) {
    let path = place_of(&root);
    let _leftovers = Leftovers(path.clone());
    let state = |name: &str| fs::read_to_string(root.join(name)).ok();
    let wanted = state("after").or_else(|| state("before")).unwrap();
    let mut host = Machine::start(&root, "a").await;
    for _ in 0..2 {
        attach(&host, &path).await;
        assert_eq!(git_state(&path), wanted);
        git(&path.join("ws/dev"), &["fsck", "--connectivity-only"]);
        assert_eq!(git(&path.join("ws/dev"), &["diff", "--stat"]), "");
        assert_ok(&host.flush_copy().await);
        assert!(!is_retained(&host.unmount(false, false).await));
        host.stop().await;
        assert!(!path.exists(), "something of the copy is left");
        host = Machine::start(&root, "b").await;
    }
    host.stop().await;
}

mod a_crash_while_commits_come_to_a_copy_loses_none_and_makes_no_second_branch {
    use super::*;

    const PARTS: u64 = 4;
    const BEFORE: [&str; 1] = ["commit in a copy"];

    #[test]
    fn part_1() {
        at_steps(&BEFORE, "go on with commits", (0, PARTS), check_commits);
    }

    #[test]
    fn part_2() {
        at_steps(&BEFORE, "go on with commits", (1, PARTS), check_commits);
    }

    #[test]
    fn part_3() {
        at_steps(&BEFORE, "go on with commits", (2, PARTS), check_commits);
    }

    #[test]
    fn part_4() {
        at_steps(&BEFORE, "go on with commits", (3, PARTS), check_commits);
    }
}

/// Copy the workspace in, or go on with the copy, until its files are there.
async fn attach(host: &Machine, path: &Path) {
    assert_ok(&host.copy_to(path).await);
    for _ in 0..TRIES_MAX {
        if path.join("ws/dev").exists() {
            return;
        }
        host.daemon.daemon().tend_local_copy().await;
    }
    let ipc_version = IPC_VERSION_V1;
    let status = host.ask(SpaceIpcRequest::Status { ipc_version }).await;
    panic!("the workspace is not there: {status:?}");
}

/// Whatever a program had written, with a daemon or without one, is in the workspace after the
/// next attach and in the bucket after the next flush.
async fn check(root: PathBuf) {
    let path = place_of(&root);
    let _leftovers = Leftovers(path.clone());
    let there = on_disk(&path.join("ws/dev"));
    if let Some(there) = &there {
        assert!(is_marked(&root, "there") || *there == flushed());
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o500);
        // A program does not notice that its daemon has ended.
        fs::write(path.join("ws/dev/alone"), b"alone").unwrap();
    }
    let host = Machine::start(&root, "a").await;
    let is_left = host.has_left_copy().await;
    assert!(is_left || !path.join(".kleya/copy-id").exists());
    assert!(!(is_left && is_marked(&root, "released")));
    attach(&host, &path).await;
    let now = on_disk(&path.join("ws/dev")).unwrap();

    let mut wanted = Files::new();
    if is_marked(&root, "edited") {
        wanted.extend(edited());
        assert!(!now.contains_key("c"), "a deleted file is back");
    }
    wanted.extend(is_marked(&root, "late").then(|| ("late".to_owned(), b"late".to_vec())));
    // A workspace that was released already takes no more edits. They stay beside the new files.
    let aside = on_disk(&path.join(".kleya/ended")).unwrap_or_default();
    if there.is_some() {
        let alone = b"alone".to_vec();
        let is_aside = aside
            .iter()
            .any(|(name, it)| name.ends_with("/alone") && *it == alone);
        assert!(is_aside || now.get("alone") == Some(&alone), "it is lost");
        assert!(!is_aside || is_marked(&root, "late"), "{:?}", aside.keys());
    }
    for (name, bytes) in &wanted {
        assert_eq!(now.get(name), Some(bytes), "'{name}' is lost");
    }
    let only_alone = aside.keys().all(|name| name.ends_with("/alone"));
    assert!(only_alone, "{:?}", aside.keys());

    assert_ok(&host.flush_copy().await);
    assert_eq!(host.committed().await, now);
    let ended = host.unmount(false, !aside.is_empty()).await;
    assert!(!is_retained(&ended));
    host.stop().await;
    assert!(!path.exists(), "something of the copy is left");
}

/// Where the files of the workspace are on the disk, if they are at one of their two places.
fn find_workspace(path: &Path) -> Option<PathBuf> {
    let lost = fs::read_dir(path.join("ws/.quarantine")).into_iter();
    let mut lost = lost.flatten().map(|entry| entry.unwrap().path());
    let there = path.join("ws/dev");
    if there.exists() {
        assert!(lost.next().is_none(), "it is in two places");
        return Some(there);
    }
    lost.next()
}

/// Every edit is in the bucket or still on the disk, and the files of the other host are copied in
/// after it was asked for them.
async fn check_lost(root: PathBuf) {
    let path = place_of(&root);
    let host = Machine::start(&root, "a").await;
    let holder = host.stored_lease().await.unwrap().holder;
    if holder == Some(host.kleyad.endpoint_id) {
        host.stop().await;
        return check(root).await;
    }
    let _leftovers = Leftovers(path.clone());
    let mut wanted = edited();
    wanted.extend(is_marked(&root, "late").then(|| ("late".to_owned(), b"late".to_vec())));
    if let Some(there) = find_workspace(&path) {
        fs::write(there.join("alone"), b"alone").unwrap();
        wanted.insert("alone".into(), b"alone".to_vec());
    }
    let refused = host.copy_to(&path).await;
    assert!(
        matches!(refused, SpaceIpcResponse::Error { .. }),
        "{refused:?}"
    );
    assert_eq!(find_workspace(&path), None);
    let stored = host.stored_quarantines().await;
    let aside = on_disk(&path.join(".kleya/ended")).unwrap_or_default();
    for (name, bytes) in &wanted {
        let is_stored = stored.iter().any(|tree| tree.get(name) == Some(bytes));
        let end = format!("/{name}");
        let mut aside = aside.iter();
        let is_aside = aside.any(|(path, it)| path.ends_with(&end) && it == bytes);
        assert!(is_stored || is_aside, "'{name}' is lost: {aside:?}");
    }

    assert_ok(&host.attach(true).await);
    let there = path.join("ws/dev");
    for _ in 0..TRIES_MAX {
        if !there.exists() {
            host.daemon.daemon().tend_local_copy().await;
        }
    }
    let committed = host.committed().await;
    assert_eq!(on_disk(&there), Some(committed.clone()));
    // The other host may have been killed before it had stored anything.
    assert!(!is_marked(&root, "late") || committed == taken());
    assert_ok(&host.flush_copy().await);
    assert_eq!(host.committed().await, committed);
    // What is in quarantine on this host keeps its store until it is deleted.
    let ended = host.unmount(false, !aside.is_empty()).await;
    assert!(is_retained(&ended) == aside.is_empty(), "{ended:?}");
    host.stop().await;
    assert!(!path.exists(), "something of the copy is left");
}

mod a_crash_while_a_copy_loses_its_workspace_loses_no_edit {
    use super::*;

    #[test]
    fn part_1() {
        at_steps(&["seed"], "lose a copy", (0, 2), check_lost);
    }

    #[test]
    fn part_2() {
        at_steps(&["seed"], "lose a copy", (1, 2), check_lost);
    }
}

#[test]
fn a_crash_while_the_grant_of_a_copy_ends_loses_no_edit() {
    at_every_step(&["seed"], "outlive the grant of a copy", check);
}

/// All steps together take minutes, so they are in parts that run beside each other.
mod a_crash_with_a_local_copy_loses_no_file_and_calls_none_stored_that_is_not {
    use super::*;

    const PARTS: u64 = 4;

    #[test]
    fn part_1() {
        at_steps(&["seed"], "work in a copy", (0, PARTS), check);
    }

    #[test]
    fn part_2() {
        at_steps(&["seed"], "work in a copy", (1, PARTS), check);
    }

    #[test]
    fn part_3() {
        at_steps(&["seed"], "work in a copy", (2, PARTS), check);
    }

    #[test]
    fn part_4() {
        at_steps(&["seed"], "work in a copy", (3, PARTS), check);
    }
}
