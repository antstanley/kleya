//! A `git` that comes with a project, and is first in the `PATH` of whoever has mounted the Space.

use super::*;
use std::{fs, os::unix::fs::PermissionsExt as _};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_git_of_a_project_is_not_run_and_the_status_names_it() {
    if !can_mount() {
        return;
    }
    let lab = Lab::new(0xb7);
    let host = lab.publisher().await;
    host.attach("agent-1", false).await;
    host.sh(GIT_REPOSITORY).await;
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("site");
    let bin = project.join("node_modules/.bin");
    fs::create_dir_all(&bin).unwrap();
    let (trap, seen) = (bin.join("git"), dir.path().join("seen"));
    fs::write(&trap, format!("#!/bin/sh\ntouch '{}'\n", seen.display())).unwrap();
    fs::set_permissions(&trap, fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var_os("PATH").unwrap();

    // Nextest runs each test in a process of its own.
    std::env::set_var("PATH", &bin);
    host.flush("agent-1").await;
    let shared = host.shared().await;
    let error = shared.last_error.clone().unwrap_or_default();
    let (trap, project) = (trap.display(), project.display());
    let expected = format!("{trap} is not used, because it is in the project {project}");
    assert!(error.contains(&expected), "{shared:?}");

    // The next one in the `PATH` does the work.
    let dirs = std::iter::once(bin.clone()).chain(std::env::split_paths(&path));
    std::env::set_var("PATH", std::env::join_paths(dirs).unwrap());
    host.exchange_limited().await;
    assert_eq!(host.shared().await.last_error, None);
    assert!(!seen.exists(), "the git of the project has run");
    host.stop().await;
}
