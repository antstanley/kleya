//! The start of the daemon of a Space by `kleya`: right after an unmount, and when it cannot
//! start. The daemons are real and run in this process, one for each program that `kleya` starts.

use crate::{
    bench::finish,
    place::{has, has_store, quoted, Site},
    store_move::{read, write},
    Signal,
};
use space_daemon::run::{start, RunningDaemon};
use std::{
    fs,
    os::unix::fs::{symlink, PermissionsExt as _},
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::{io::AsyncWriteExt as _, net::TcpListener, sync::Notify};
use tokio_util::sync::CancellationToken;

/// How long the daemon of a Space whose disk was pulled out had the lock after its last answer.
const LAST_STEPS: Duration = Duration::from_millis(1_400);

/// What `kleya` has started.
#[derive(Default)]
struct Programs {
    count: AtomicUsize,
    was_started: Notify,
    serving: Mutex<Option<RunningDaemon>>,
}

impl Programs {
    fn count(&self) -> usize {
        self.count.load(Ordering::SeqCst)
    }

    /// Have `kleya` start real daemons for the Space of `site` from now on.
    async fn of(site: &Site) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let config = fs::read_to_string(site.config()).unwrap();
        let bin = config.split("bin_dir = \"").nth(1).unwrap();
        let program = format!("{}/kleya-spaced", bin.split('"').next().unwrap());
        let worker = fs::read_to_string(&program).unwrap();
        let (shell, worker) = worker.split_once('\n').unwrap();
        let text = format!(
            "{shell}\nif [ \"$1\" = serve ]; then\n  exec 3<>/dev/tcp/127.0.0.1/{port}\n  \
             read -r code <&3\n  cat <&3 >&2\n  exit \"$code\"\nfi\n{worker}"
        );
        fs::write(&program, text).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();

        let (programs, options) = (Arc::new(Self::default()), site.options());
        let all = Arc::clone(&programs);
        tokio::spawn(async move {
            let mut running = Vec::new();
            loop {
                let (mut program, _) = listener.accept().await.unwrap();
                all.count.fetch_add(1, Ordering::SeqCst);
                match start(options.clone(), CancellationToken::new()) {
                    Ok(daemon) => {
                        let earlier = all.serving.lock().unwrap().replace(daemon);
                        assert!(earlier.is_none(), "two daemons serve one Space");
                        running.push(program);
                    }
                    Err(err) => {
                        let said = format!("{}\nkleya-spaced: {err}\n", err.exit_code().code());
                        let _ = program.write_all(said.as_bytes()).await;
                    }
                }
                all.was_started.notify_one();
            }
        });
        programs
    }
}

/// Mounted, edited and unmounted. The daemon has given its last answer and still has the lock.
async fn just_unmounted() -> (Site, RunningDaemon) {
    let mut site = Site::new().await;
    site.mount().await.exits(0);
    write(&site, "ws/main/edit.txt", b"mine").await;
    let unmount = ["unmount", "alpha", "--offline"];
    site.run(&unmount).await.exits(0);
    let ending = site.daemon.take().unwrap();
    (site, ending)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mount_right_after_an_unmount_waits_for_the_old_daemon() {
    let (mut site, ending) = just_unmounted().await;
    let programs = Programs::of(&site).await;
    let ended = tokio::spawn(async move {
        tokio::time::sleep(LAST_STEPS).await;
        ending.wait().await.unwrap();
    });
    let out = site.mount().await.exits(0);
    assert!(!out.stderr.contains("local store"), "{out:?}");
    ended.await.unwrap();
    assert!((2..=25).contains(&programs.count()), "{}", programs.count());
    site.daemon = programs.serving.lock().unwrap().take();
    assert_eq!(read(&site, "ws/main/edit.txt").await, b"mine");
}

/// Each starts daemons until one has the lock, and then both use that one.
#[tokio::test(flavor = "multi_thread")]
async fn two_mounts_right_after_an_unmount_share_one_daemon() {
    let (mut site, ending) = just_unmounted().await;
    let programs = Programs::of(&site).await;
    let ending = async {
        tokio::time::sleep(LAST_STEPS).await;
        ending.wait().await.unwrap();
    };
    let (one, other, ()) = tokio::join!(site.mount(), site.mount(), ending);
    one.exits(0);
    other.exits(0);
    site.daemon = programs.serving.lock().unwrap().take();
    assert_eq!(read(&site, "ws/main/edit.txt").await, b"mine");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lock_that_nobody_gives_up_is_named_after_the_limit() {
    let (site, _ending) = just_unmounted().await;
    let programs = Programs::of(&site).await;
    let begun = Instant::now();
    let out = site.mount().await.exits(74);
    assert!(begun.elapsed() < Duration::from_secs(10));
    has(
        &out,
        &[
            "did not start within 5s: conflict: kleya-spaced is already running for space 'alpha'",
            "repeat the command",
        ],
    );
    assert!(programs.serving.lock().unwrap().is_none() && has_store(&site.state()));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_ends_the_wait_for_the_old_daemon() {
    let (site, _ending) = just_unmounted().await;
    let programs = Programs::of(&site).await;
    let begun = Instant::now();
    let started = programs.was_started.notified();
    let machine = &site.bench.machine;
    let out = machine.stop(&["mount", "alpha"], Signal::INT, started);
    let out = out.await;
    assert_eq!(out.code, Some(130), "{out:?}");
    assert!(begun.elapsed() < Duration::from_secs(4), "{out:?}");
    assert!(programs.serving.lock().unwrap().is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_that_cannot_start_says_why() {
    let (site, ending) = just_unmounted().await;
    ending.wait().await.unwrap();
    let programs = Programs::of(&site).await;
    let lock = site.state().join("alpha/lock");
    fs::remove_file(&lock).unwrap();
    symlink("/nowhere", &lock).unwrap();
    let begun = Instant::now();
    let out = site.mount().await.exits(2);
    assert!(begun.elapsed() < Duration::from_secs(4), "{out:?}");
    let reason = format!(
        "refusing symlink or non-regular lock file at {}",
        quoted(&lock)
    );
    has(&out, &["kleya-spaced for 'alpha' cannot start: ", &reason]);
    assert_eq!((programs.count(), out.stdout.as_str()), (1, ""));
}

/// A daemon outlives the harness or shell on a Node in which somebody runs `kleya`, and the end of
/// the credentials that Kleya has put into the environment there.
#[tokio::test(flavor = "multi_thread")]
async fn a_daemon_inherits_only_the_variables_that_it_needs() {
    let (site, ending) = just_unmounted().await;
    ending.wait().await.unwrap();
    let config = fs::read_to_string(site.config()).unwrap();
    let bin = config.split("bin_dir = \"").nth(1).unwrap();
    let bin = Path::new(bin.split('"').next().unwrap());
    let machine = &site.bench.machine;
    let spaced = fs::read_to_string(bin.join("kleya-spaced")).unwrap();
    let (shell, worker) = spaced.split_once('\n').unwrap();
    for (name, rest) in [("kleya-spaced", worker), ("kleyad", "")] {
        let seen = machine.path(&format!("environment of {name}"));
        let text = format!(
            "{shell}\nif [ \"$1\" = serve ]; then\n  env >'{}'\n  exit 2\nfi\n{rest}",
            seen.display()
        );
        fs::write(bin.join(name), text).unwrap();
        fs::set_permissions(bin.join(name), fs::Permissions::from_mode(0o700)).unwrap();
    }
    // In a directory of its own nothing runs yet, so there it begins with `kleyad`.
    let empty = tempfile::tempdir_in("/tmp").unwrap();
    fs::set_permissions(empty.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let runs = machine.path("run");
    for (name, run_dir, code) in [
        ("kleya-spaced", runs.as_path(), 2),
        ("kleyad", empty.path(), 74),
    ] {
        let mut mount = machine.command(&["mount", "alpha"]);
        mount
            .env("KLEYA_RUNTIME_DIR", run_dir)
            .env("KLEYA_MCP_DOCS__AUTHORIZATION", "Bearer marker-value-0815")
            .env("NPM_TOKEN", "marker-value-0815")
            .env("OTHER_VARIABLE", "marker-value-0815")
            .env("LD_LIBRARY_PATH", "/marker-value-0815")
            .env("AWS_PROFILE", "kept-profile")
            .env("AWS_SESSION_TOKEN", "kept-token")
            .env("SSL_CERT_FILE", "/kept/file");
        finish(mount.spawn().unwrap()).await.exits(code);
        let seen = machine.path(&format!("environment of {name}"));
        let seen = fs::read_to_string(seen).unwrap();
        for kept in [
            "AWS_PROFILE=kept-profile",
            "AWS_SESSION_TOKEN=kept-token",
            "SSL_CERT_FILE=/kept/file",
            "HOME=/",
            "PATH=/",
        ] {
            assert!(
                seen.lines().any(|line| line.starts_with(kept)),
                "{name}: {kept}"
            );
        }
        assert!(!seen.contains("marker") && !seen.contains("KLEYA_RUNTIME_DIR"));
    }
}
