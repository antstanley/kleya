#![allow(missing_docs, clippy::unwrap_used)]

use nix::fcntl::{fcntl, FcntlArg, FdFlag};
use std::{
    fs,
    io::Read as _,
    os::unix::fs::DirBuilderExt as _,
    path::Path,
    process::{Command, Stdio},
};

/// `kleyad serve` on the loopback interface, with private directories below `home`.
fn serve(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kleyad"));
    command.args(["serve", "--loopback-only"]);
    for (flag, name) in [("--state-dir", "state"), ("--run-dir", "run")] {
        let dir = home.join(name);
        let made = fs::DirBuilder::new().mode(0o700).create(&dir);
        made.unwrap();
        command.arg(flag).arg(dir);
    }
    command
        .env_clear()
        .env("HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// Secrets for the programs of a Node pass through `kleyad`, and those programs have its user.
#[cfg(target_os = "linux")]
#[test]
fn another_process_of_the_same_user_cannot_read_the_memory_of_kleyad() {
    use std::{io::ErrorKind, os::unix::fs::MetadataExt as _, time::Duration};

    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    if fs::metadata(tmp.path()).unwrap().uid() == 0 {
        return; // Root may read everything.
    }
    let mut child = serve(tmp.path()).spawn().unwrap();
    let socket = tmp.path().join("run/kleyad.sock");
    let proc = Path::new("/proc").join(child.id().to_string());
    let mut waits = 0;
    while !socket.exists() && waits < 1_000 && child.try_wait().unwrap().is_none() {
        waits += 1;
        std::thread::sleep(Duration::from_millis(10));
    }
    let opened = ["mem", "maps", "environ"].map(|file| fs::File::open(proc.join(file)));
    let serves = socket.exists() && child.try_wait().unwrap().is_none();
    let _ = child.kill();
    let _ = child.wait();
    assert!(serves, "kleyad did not serve");
    for outcome in opened {
        assert_eq!(outcome.unwrap_err().kind(), ErrorKind::PermissionDenied);
    }
    // This process is an ordinary one, so the refusal is not a rule of the host.
    assert!(fs::File::open("/proc/self/environ").is_ok());
}

#[test]
fn kleyad_serve_closes_inherited_descriptors_above_stderr() {
    let tmp = tempfile::tempdir_in("/tmp").unwrap();

    // Hold the state lock so kleyad starts, closes inherited fds, and exits cleanly
    // without touching any external network.
    let (mut reader, writer) = std::io::pipe().unwrap();
    fcntl(&writer, FcntlArg::F_SETFD(FdFlag::empty())).unwrap();

    let mut child = serve(tmp.path()).spawn().unwrap();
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
