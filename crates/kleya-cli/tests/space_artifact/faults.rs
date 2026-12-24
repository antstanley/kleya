//! What happens to `kleya space artifact` when something else goes on or goes wrong meanwhile.

use super::*;
use std::io::Read as _;
use tokio::io::{AsyncBufReadExt as _, BufReader};

fn signal(child: &tokio::process::Child, signal: Signal) {
    let pid = i32::try_from(child.id().unwrap()).unwrap();
    kill_process(Pid::from_raw(pid).unwrap(), signal).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_version_that_a_program_reads_can_be_replaced() {
    if !can_mount() {
        return;
    }
    let host = Host::mounted(None).await;
    let (first, second) = (host.file("a", &[b'1'; 9_000]), host.file("b", b"second"));
    let publish = |file: String| {
        let host = &host;
        async move { host.run(&["publish", "demo", &file, "--key", "key"]).await }
    };
    assert_eq!(publish(first).await.code, Some(0));
    let path = host.at("artifacts/key");
    let mut open = blocking(move || {
        let mut file = File::open(path).unwrap();
        file.read_exact(&mut [0; 10]).unwrap();
        file
    })
    .await;
    assert_eq!(publish(second).await, printed("published artifacts/key\n"));
    assert_eq!(host.read("artifacts/key").await, b"second");
    let rest = blocking(move || {
        let mut rest = Vec::new();
        open.read_to_end(&mut rest).map(|_| rest)
    })
    .await;
    assert_eq!(rest.unwrap(), [b'1'; 8_990]);
    // The kernel removes its name for the earlier version after the program has closed it.
    let started = Instant::now();
    while host.names("artifacts").await != ["key"] {
        assert!(started.elapsed() < START_LIMIT, "the earlier version stays");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_is_only_abandoned_once_nobody_has_it_locked() {
    if !can_mount() {
        return;
    }
    let host = Host::mounted(None).await;
    let other = host.file("other", b"other");
    let (path, name) = (host.at("artifacts"), ".kleya-publish-Ab3dE9");
    // It looks as if nobody had written to it for a very long time.
    let mut slow = blocking(move || {
        let file = File::create(path.join(name)).unwrap();
        file.lock().unwrap();
        file.set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        Some(file)
    })
    .await;
    for left in [vec![name, "other"], vec!["other"]] {
        let out = host.run(&["publish", "demo", &other]).await;
        assert_eq!(out, printed("published artifacts/other\n"));
        assert_eq!(host.names("artifacts").await, left);
        // Its process ends.
        drop(slow.take());
    }
    host.end().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_publish_that_is_told_to_end_leaves_nothing() {
    if !can_mount() {
        return;
    }
    let host = Host::mounted(None).await;
    let endless = host.file("endless", b"");
    let file = File::options().write(true).open(&endless).unwrap();
    file.set_len(1 << 40).unwrap();
    let mut command = host.command(&["publish", "demo", &endless, "--key", "key"]);
    let child = command.spawn().unwrap();
    let started = Instant::now();
    while host.names("artifacts").await.is_empty() {
        assert!(started.elapsed() < START_LIMIT, "it does not begin");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    signal(&child, Signal::TERM);
    let out = ended(child).await;
    assert_eq!((out.code, &*out.stdout), (Some(130), ""), "{out:?}");
    assert_eq!(host.names("artifacts").await, [""; 0]);
    host.end().await;
}

/// Abort the calls of the kernel's client at `mountpoint`, and unmount it unless it is in use.
fn force(mountpoint: &Path) {
    let mut command = if cfg!(target_os = "macos") {
        std::process::Command::new("/sbin/umount")
    } else {
        let mut command = std::process::Command::new("sudo");
        command.args(["-n", "umount"]);
        command
    };
    command.arg("-f").arg(mountpoint).stdin(Stdio::null());
    // It fails while a program has a file open there.
    let _ = command.output().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_publish_can_be_interrupted_after_the_daemon_is_gone() {
    if !can_mount() {
        return;
    }
    let mut host = Host::mounted(None).await;
    let endless = host.file("endless", b"");
    let file = File::options().write(true).open(&endless).unwrap();
    file.set_len(1 << 40).unwrap();
    let mut command = host.command(&["publish", "demo", &endless, "--key", "key"]);
    let child = command.spawn().unwrap();
    let started = Instant::now();
    while host.names("artifacts").await.is_empty() {
        assert!(started.elapsed() < START_LIMIT, "it does not begin");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    host.server.take().unwrap().shutdown().await;
    // It waits for the daemon by now.
    tokio::time::sleep(Duration::from_secs(2)).await;
    let mut child = child;
    let mut messages = BufReader::new(child.stderr.take().unwrap()).lines();
    signal(&child, Signal::INT);
    let told = async {
        while let Some(line) = messages.next_line().await.unwrap() {
            if line.contains("does not answer") {
                return;
            }
        }
        panic!("it does not say why it goes on");
    };
    tokio::time::timeout(START_LIMIT, told).await.unwrap();
    // Each attempt only aborts what the kernel's client asks the server at that moment, and a
    // process that ends asks once more to have its file stored.
    let started = Instant::now();
    while child.try_wait().unwrap().is_none() {
        assert!(started.elapsed() < START_LIMIT, "it does not end");
        let mountpoint = host.mountpoint.clone();
        blocking(move || force(&mountpoint)).await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(ended(child).await.code, Some(130));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_get_into_a_pipe_that_nobody_reads_can_be_interrupted() {
    if !can_mount() {
        return;
    }
    let host = Host::mounted(None).await;
    let file = host.file("a", b"content");
    assert_eq!(host.run(&["publish", "demo", &file]).await.code, Some(0));
    let pipe = host.home.path().join("pipe");
    let made = std::process::Command::new("mkfifo").arg(&pipe).status();
    assert!(made.unwrap().success());
    let mut command = host.command(&["get", "demo", "a", pipe.to_str().unwrap()]);
    let child = command.spawn().unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    signal(&child, Signal::INT);
    let out = tokio::time::timeout(Duration::from_secs(10), ended(child)).await;
    assert_eq!(out.expect("it goes on").code, Some(130));
    host.end().await;
}
