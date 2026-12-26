//! Whether a host can mount a Space, asked in processes that differ from this one in what they may
//! do and in which programs they find.
//!
//! Each case runs this file again, as the only test `answer`, which prints what it was told.
//! Changes to file systems are made in a mount namespace of that process.
#![cfg(target_os = "linux")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::print_stdout
)]

mod support;

use space_core::{
    limits::COPY_PROBE_TIMEOUT_SECONDS,
    model::{MountSupport, SpaceName},
    mount_support::without_trial,
};
use space_nfs::try_mounting;
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
    process::Command,
    time::{Duration, Instant},
};
use support::kernel::can_mount;

/// Directory for the trial of the inner process.
const DIR_VAR: &str = "KLEYA_TEST_TRIAL_DIR";
const ANSWER: &str = "answer: ";

/// Not a test by itself: what the other ones start.
#[tokio::test]
async fn answer() {
    let Some(dir) = std::env::var_os(DIR_VAR) else {
        return;
    };
    let space = SpaceName::new("alpha").unwrap();
    println!(
        "{ANSWER}{:?}",
        try_mounting(&space, &Path::new(&dir).join("a/b")).await
    );
}

/// Run `answer` through `launcher`, with `path` as the only directory with programs if given.
/// Returns its answer, and nothing may be left in the directory of the trial.
fn ask(launcher: &[&str], path: Option<&Path>) -> String {
    let dir = tempfile::tempdir().unwrap();
    let mut words: Vec<String> = launcher.iter().map(|word| (*word).to_owned()).collect();
    words.push("/usr/bin/env".into());
    words.push(format!("{DIR_VAR}={}", dir.path().display()));
    words.extend(path.map(|path| format!("PATH={}", path.display())));
    words.push(std::env::current_exe().unwrap().display().to_string());
    words.extend(["--exact", "answer", "--nocapture"].map(str::to_owned));
    // `sudo` drops the variable that names the file for coverage, which then goes to this directory.
    let mut command = Command::new(&words[0]);
    let command = command.args(&words[1..]).current_dir(dir.path());
    let output = command.output().unwrap();
    let said = String::from_utf8_lossy(&output.stdout).into_owned();
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{words:?}: {said}{errors}");
    let trials = fs::read_dir(dir.path().join("a"));
    assert!(trials.map_or(true, |mut left| left.next().is_none()));
    let start = said.find(ANSWER).expect("no answer") + ANSWER.len();
    said[start..].lines().next().unwrap().to_owned()
}

/// Whether a trial is made here at all. In a container it often is not, and in CI it must be.
fn needs_trial() -> bool {
    let known = without_trial(&fs::read_to_string("/proc/self/status").unwrap());
    let on_ci = std::env::var_os("CI").is_some();
    assert!(known.is_none() || !on_ci, "CI cannot mount: {known:?}");
    known.is_none()
}

fn impossible(reason: &str) -> String {
    format!("{:?}", MountSupport::impossible(reason))
}

fn assert_failed(answer: &str, reason: &str) {
    assert!(answer.starts_with("Failed"), "{answer}");
    assert!(answer.contains(reason), "{answer}");
}

/// A directory with nothing but a `sudo` that runs `script`.
fn fake_sudo(script: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sudo");
    fs::write(&file, format!("#!/bin/bash\n{script}\n")).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).unwrap();
    dir
}

/// User and group of this process, as `setpriv` wants them.
fn own_ids() -> [String; 2] {
    let own = fs::metadata("/proc/self").unwrap();
    [
        format!("--reuid={}", own.uid()),
        format!("--regid={}", own.gid()),
    ]
}

#[test]
fn a_host_that_reaches_the_server_can_mount() {
    if !needs_trial() || !can_mount() {
        return;
    }
    assert_eq!(ask(&["/usr/bin/env"], None), "Yes");
}

#[test]
fn without_the_capability_a_mount_is_impossible() {
    if !can_mount() {
        return;
    }
    let [uid, gid] = own_ids();
    let expected = impossible("the host does not allow CAP_SYS_ADMIN");
    let set = "--bounding-set=-sys_admin";
    let empty = tempfile::tempdir().unwrap();
    let user = ["sudo", "-n", "setpriv", set, &uid, &gid, "--clear-groups"];
    let root = ["sudo", "-n", "setpriv", set];
    // Neither `sudo` nor `mount.nfs` has to be there.
    for path in [None, Some(empty.path())] {
        assert_eq!(ask(&user, path), expected);
        assert_eq!(ask(&root, path), expected);
    }
}

#[test]
fn without_new_privileges_only_root_can_mount() {
    if !needs_trial() {
        return;
    }
    let no_new = ["setpriv", "--no-new-privs"];
    let expected = impossible("the host does not allow new privileges (NoNewPrivs)");
    if fs::metadata("/proc/self").unwrap().uid() != 0 {
        assert_eq!(ask(&no_new, None), expected);
    }
    if can_mount() {
        assert_eq!(
            ask(&["sudo", "-n", "setpriv", "--no-new-privs"], None),
            "Yes"
        );
    }
}

#[test]
fn root_of_a_user_namespace_is_told_that_it_is_impossible() {
    let own = ["unshare", "--user", "--map-root-user", "--mount"];
    let allowed = Command::new(own[0]).args(&own[1..]).arg("true").output();
    let allowed = allowed.is_ok_and(|output| output.status.success());
    if !needs_trial() || !can_mount() || !allowed {
        return; // Some distributions let nobody but root create one.
    }
    assert_eq!(ask(&own, None), impossible("Operation not permitted"));
}

#[test]
fn a_missing_program_leaves_the_question_open() {
    if !needs_trial() || !can_mount() {
        return;
    }
    if fs::metadata("/proc/self").unwrap().uid() != 0 {
        let empty = tempfile::tempdir().unwrap();
        assert_failed(&ask(&["/usr/bin/env"], Some(empty.path())), "could not run");
        let asks = fake_sudo("echo 'sudo: a password is required' >&2; exit 1");
        let answer = ask(&["/usr/bin/env"], Some(asks.path()));
        assert_failed(&answer, "a password is required");
    }
    // Hide `mount.nfs` with an overlay that only this process and its children see.
    let hide = "set -e; d=$(dirname \"$(readlink -f \"$(command -v mount.nfs)\")\"); \
                mount -t tmpfs none /mnt; mkdir /mnt/upper /mnt/work; \
                mknod /mnt/upper/mount.nfs c 0 0; \
                mount -t overlay -o lowerdir=$d,upperdir=/mnt/upper,workdir=/mnt/work none $d; \
                if command -v mount.nfs; then exit 1; fi; exec \"$@\"";
    let launcher = [
        "sudo", "-n", "unshare", "--mount", "bash", "-c", hide, "bash",
    ];
    assert_failed(&ask(&launcher, None), "mount");
}

#[test]
fn an_answer_counts_until_the_limit() {
    if !needs_trial() || fs::metadata("/proc/self").unwrap().uid() == 0 {
        return; // Root does not use `sudo`.
    }
    let refused = "echo 'mount.nfs: Connection refused' >&2; exit 32";
    let answered_after = |seconds: u64| {
        let sudo = fake_sudo(&format!("/usr/bin/sleep {seconds}; {refused}"));
        let started = Instant::now();
        let answer = ask(&["/usr/bin/env"], Some(sudo.path()));
        (answer, started.elapsed())
    };
    std::thread::scope(|scope| {
        let early = scope.spawn(|| answered_after(COPY_PROBE_TIMEOUT_SECONDS - 1));
        let late = scope.spawn(|| answered_after(COPY_PROBE_TIMEOUT_SECONDS + 5));
        assert_eq!(early.join().unwrap().0, "Yes");
        let (answer, took) = late.join().unwrap();
        assert_failed(&answer, "was stopped after 5000 ms");
        assert!(took >= Duration::from_secs(COPY_PROBE_TIMEOUT_SECONDS));
    });
}
