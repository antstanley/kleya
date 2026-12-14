#![allow(missing_docs, clippy::unwrap_used)]
use nix::fcntl::{fcntl, FcntlArg, FdFlag};
use std::{
    fs,
    io::Read as _,
    os::unix::fs::DirBuilderExt as _,
    process::{Command, Stdio},
};

#[test]
fn serve_closes_inherited_descriptors() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let dir = home.path().join(".config/kleya/remote/daemon");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    // A held endpoint lock keeps the daemon waiting without a key or network.
    let lock = fs::File::create(dir.join("lock")).unwrap();
    lock.try_lock().unwrap();
    let (mut reader, writer) = std::io::pipe().unwrap();
    fcntl(&writer, FcntlArg::F_SETFD(FdFlag::empty())).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_kleya"))
        .args(["daemon", "serve"])
        .env_clear()
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|path| ("LLVM_PROFILE_FILE", path)))
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    drop(writer);
    // End of file arrives once no process holds the write end. Without the
    // daemon closing its copy that is only when it gives up on the lock.
    let mut rest = Vec::new();
    reader.read_to_end(&mut rest).unwrap();
    let running = child.try_wait().unwrap().is_none();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(rest.is_empty());
    assert!(running, "the write end stayed open until the daemon exited");
}
