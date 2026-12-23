#![allow(missing_docs, clippy::unwrap_used)]

use nix::fcntl::{fcntl, FcntlArg, FdFlag};
use std::{
    fs,
    io::Read as _,
    os::unix::fs::DirBuilderExt as _,
    process::{Command, Stdio},
};

#[test]
fn kleyad_serve_closes_inherited_descriptors_above_stderr() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let state_dir = tmp.path().join("state");
    let run_dir = tmp.path().join("run");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&state_dir)
        .unwrap();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&run_dir)
        .unwrap();

    // Hold the state lock so kleyad starts, closes inherited fds, and exits cleanly
    // without touching any external network.
    let (mut reader, writer) = std::io::pipe().unwrap();
    fcntl(&writer, FcntlArg::F_SETFD(FdFlag::empty())).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_kleyad"))
        .args([
            "serve",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--run-dir",
            run_dir.to_str().unwrap(),
            "--loopback-only",
        ])
        .env_clear()
        .env("HOME", tmp.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    drop(writer);

    // EOF arrives immediately once kleyad closes inherited fds above stderr, even while
    // kleyad itself keeps running!
    let mut rest = Vec::new();
    reader.read_to_end(&mut rest).unwrap();
    let still_running = child.try_wait().unwrap().is_none();
    let _ = child.kill();
    let _ = child.wait();
    assert_eq!(rest, b"");
    assert!(
        still_running,
        "inherited pipe writer stayed open until kleyad exited"
    );
}

#[test]
fn kleyad_revision_prints_non_empty_ascii() {
    let out = Command::new(env!("CARGO_BIN_EXE_kleyad"))
        .arg("revision")
        .output()
        .unwrap();
    assert!(out.status.success());
    let rev = String::from_utf8(out.stdout).unwrap();
    let rev = rev.trim();
    assert!(!rev.is_empty() && rev.len() <= 64);
    assert!(rev.bytes().all(|b| b.is_ascii_graphic()));
}

#[test]
fn kleyad_answers_version_with_its_name_and_package_version() {
    let out = Command::new(env!("CARGO_BIN_EXE_kleyad"))
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success());
    let line = format!("kleyad {}\n", env!("CARGO_PKG_VERSION"));
    assert_eq!(String::from_utf8(out.stdout).unwrap(), line);
}
