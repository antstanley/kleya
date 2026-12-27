//! A daemon with a local copy that is killed at each step, from the attach to the unmount.

use super::*;
use std::os::unix::fs::PermissionsExt;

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

/// Work in a copy and end it. Marks say what must last from then on.
pub(super) async fn work(root: &Path) {
    let host = Machine::start(root, "a").await;
    let path = place_of(root);
    assert_ok(&host.copy_to(&path).await);
    let daemon = host.daemon.daemon();
    let there = path.join("ws/dev");
    while !there.exists() {
        daemon.tend_local_copy().await;
    }
    mark(root, "there");
    fs::write(there.join("a"), b"second").unwrap();
    fs::write(there.join("new"), chunk(2)).unwrap();
    fs::remove_file(there.join("c")).unwrap();
    fs::create_dir(there.join("sub")).unwrap();
    fs::rename(there.join("big"), there.join("sub/big")).unwrap();
    mark(root, "edited");
    let ipc_version = IPC_VERSION_V1;
    let flush = SpaceIpcRequest::WsFlush {
        ipc_version,
        workspace: workspace(),
    };
    assert_ok(&host.ask(flush).await);
    mark(root, "flushed");
    fs::write(there.join("late"), b"late").unwrap();
    mark(root, "late");
    assert!(!is_retained(&host.unmount(false, false).await));
    mark(root, "released");
}

/// Whatever a program had written is on the disk or in the bucket. What is on the disk stays there
/// until its user gives it up, and after that the workspace is used as before.
async fn check(root: PathBuf) {
    let path = place_of(&root);
    let _leftovers = Leftovers(path.clone());
    let there = on_disk(&path.join("ws/dev"));
    let ended = on_disk(&path.join(".kleya/ended/ws/dev")).unwrap_or_default();
    if let Some(there) = &there {
        assert!(is_marked(&root, "there") || *there == flushed());
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o500);
    }
    let host = Machine::start(&root, "a").await;
    let stored = host.committed().await;
    let there = there.unwrap_or_default();
    let mut wanted = Files::new();
    if is_marked(&root, "edited") {
        wanted.extend(edited());
    }
    wanted.extend(is_marked(&root, "late").then(|| ("late".to_owned(), b"late".to_vec())));
    for (name, bytes) in &wanted {
        let is_somewhere = [&there, &ended, &stored]
            .iter()
            .any(|tree| tree.get(name) == Some(bytes));
        assert!(is_somewhere, "'{name}' is lost");
    }
    if is_marked(&root, "flushed") {
        let in_bucket = |(name, bytes): (&String, &Vec<u8>)| stored.get(name) == Some(bytes);
        assert!(edited().iter().all(in_bucket) && !stored.contains_key("c"));
    }

    let is_left = host.has_left_copy().await;
    assert!(is_left || !path.join(".kleya/copy-id").exists());
    assert!(!(is_left && is_marked(&root, "released")));
    if is_left {
        let refused = host.copy_to(&path).await;
        let invalid = SpaceIpcErrorCode::Invalid;
        assert!(
            matches!(&refused, SpaceIpcResponse::Error { code, .. } if *code == invalid),
            "{refused:?}"
        );
        assert_eq!(on_disk(&path.join("ws/dev")).unwrap_or_default(), there);
        assert!(!is_retained(&host.unmount(true, true).await));
    }
    host.stop().await;
    assert!(!path.exists(), "something of the copy is left");
    let host = Machine::start(&root, "a").await;
    assert_ok(&host.copy_to(&path).await);
    while !path.join("ws/dev").exists() {
        host.daemon.daemon().tend_local_copy().await;
    }
    assert_eq!(on_disk(&path.join("ws/dev")), Some(stored.clone()));
    assert!(!is_retained(&host.unmount(false, false).await));
    assert_eq!(host.committed().await, stored);
    host.stop().await;
}

#[test]
fn a_crash_with_a_local_copy_loses_no_file_and_calls_none_stored_that_is_not() {
    at_every_step(&["seed"], "work in a copy", check);
}
