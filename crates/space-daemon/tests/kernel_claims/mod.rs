//! Programs that claim files in `shared/claims/`, or names elsewhere in `shared/`, through mounts
//! of several daemons, each with the operating system's own client and all with one store.
//!
//! `space-nfs/tests/support/kernel.rs` says what they need, and `python3` beside it.
#![cfg(any(target_os = "linux", target_os = "macos"))]
#![allow(clippy::print_stdout)] // The measurement prints its results.

use super::{
    build_custom_attach_request, daemon_options,
    nfs_client::kernel::{blocking, can_mount, MountGuard, STEP_LIMIT},
    Node, SpaceAuthority,
};
use space_core::{
    fakes::InMemoryObjectStore,
    limits::{CLAIM_BYTES_MAX, IPC_VERSION_V1},
    model::{GrantRole, SpaceIpcRequest, SpaceIpcResponse},
    ports::{Clock, ObjectStore, SystemClock},
};
use space_daemon::{
    ipc::ipc_request,
    os_mount::SystemMounts,
    run::{self, RunningDaemon},
};
use space_s3::{S3ObjectStore, S3StoreConfig};
use std::{
    collections::BTreeMap,
    env,
    fs::{self, File},
    io::{BufRead as _, BufReader, ErrorKind, Write as _},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

/// Claims each path that it reads, in the way of shell scripts, and says how that ended. With
/// `look`, it lists the directory first, so that the kernel has just seen that there is no file.
const SHELL_CLAIMANT: &str = r#"
set -o noclobber
while read -r path; do
    if [ "$2" = look ]; then ls "${path%/*}" > /dev/null; fi
    if { echo "$1" > "$path"; } 2> /dev/null; then echo won; else echo lost; fi
done"#;

/// The same with Python's mode `x`. An error that is not `EEXIST` is told by its number.
const PYTHON_CLAIMANT: &str = r#"
import os, sys
for line in sys.stdin:
    path = line.rstrip("\n")
    if sys.argv[2] == "look":
        os.listdir(os.path.dirname(path))
    try:
        with open(path, "x") as file:
            file.write(sys.argv[1] + "\n")
        print("won", flush=True)
    except FileExistsError:
        print("lost", flush=True)
    except OSError as error:
        print(f"errno {error.errno}", flush=True)
"#;

/// Outcome of one claim.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Said {
    Won,
    Lost,
    Failed(String),
}

/// A process that claims whatever path it is told.
struct Program {
    child: Child,
    paths: ChildStdin,
    answers: BufReader<ChildStdout>,
}

impl Program {
    fn start(program: &str, script: &str, name: &str, looks: bool) -> Self {
        let mut child = Command::new(program)
            .args(["-c", script])
            .args((program == "bash").then_some("claimant"))
            .args([name, if looks { "look" } else { "blind" }])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (paths, answers) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
        Self {
            child,
            paths,
            answers: BufReader::new(answers),
        }
    }

    fn claim(&mut self, path: &Path) -> Said {
        writeln!(self.paths, "{}", path.display()).unwrap();
        let mut answer = String::new();
        self.answers.read_line(&mut answer).unwrap();
        match answer.trim() {
            "won" => Said::Won,
            "lost" => Said::Lost,
            other => Said::Failed(other.to_owned()),
        }
    }
}

impl Drop for Program {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// `open` with `O_CREAT | O_EXCL` in this process.
fn claim_by_open(path: &Path, name: &str) -> Said {
    match File::create_new(path) {
        Ok(mut file) => match writeln!(file, "{name}").and_then(|()| file.sync_all()) {
            Ok(()) => Said::Won,
            Err(err) => Said::Failed(format!("written: {err}")),
        },
        Err(err) if err.kind() == ErrorKind::AlreadyExists => Said::Lost,
        Err(err) => Said::Failed(err.to_string()),
    }
}

/// Make a name in this process that nobody else can have made. On macOS another error says that
/// somebody has, because its client takes the usual one for success.
fn claim_by(made: std::io::Result<()>) -> Said {
    let lost = if cfg!(target_os = "macos") {
        ErrorKind::PermissionDenied
    } else {
        ErrorKind::AlreadyExists
    };
    match made {
        Ok(()) => Said::Won,
        // The client itself has found the name.
        Err(err) if err.kind() == lost || err.kind() == ErrorKind::AlreadyExists => Said::Lost,
        Err(err) => Said::Failed(err.to_string()),
    }
}

enum Way {
    Program(Program),
    Open,
    MakeDir,
    /// `link` of a file of its own.
    Link(PathBuf),
}

/// What the programs ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Contest {
    /// Files in `shared/claims`.
    Claims,
    /// Files, links and directories in `shared`.
    Names,
}

impl Contest {
    const fn dir(self) -> &'static str {
        match self {
            Self::Claims => "shared/claims",
            Self::Names => "shared",
        }
    }
}

struct Claimant {
    name: String,
    /// The directory of the names, in the mount that it uses.
    dir: PathBuf,
    way: Way,
}

impl Claimant {
    fn new(contest: Contest, number: usize, dir: PathBuf) -> Self {
        let name = format!("claimant-{number}");
        let looks = number.is_multiple_of(2);
        let ways = match contest {
            Contest::Claims => 3,
            Contest::Names => 5,
        };
        let way = match number % ways {
            0 => Way::Program(Program::start("bash", SHELL_CLAIMANT, &name, looks)),
            1 => Way::Program(Program::start("python3", PYTHON_CLAIMANT, &name, looks)),
            2 => Way::Open,
            3 => Way::MakeDir,
            _ => {
                let own = dir.join(format!("own-{name}"));
                fs::write(&own, &name).unwrap();
                Way::Link(own)
            }
        };
        Self { name, dir, way }
    }

    fn claim(&mut self, task: &str) -> Said {
        let path = self.dir.join(task);
        match &mut self.way {
            Way::Program(program) => program.claim(&path),
            Way::Open => claim_by_open(&path, &self.name),
            Way::MakeDir => claim_by(fs::create_dir(&path)),
            Way::Link(own) => claim_by(fs::hard_link(own, &path)),
        }
    }

    /// Check that it has `task`, and give it up.
    fn release(&self, task: &str) {
        let path = self.dir.join(task);
        if matches!(self.way, Way::MakeDir) {
            fs::remove_dir(&path).unwrap();
            return;
        }
        let content = fs::read_to_string(&path).unwrap();
        assert_eq!(content.trim(), self.name);
        fs::remove_file(&path).unwrap();
    }
}

struct Mounted {
    node: Node,
    daemon: RunningDaemon,
    guard: MountGuard,
    mountpoint: PathBuf,
}

async fn mount(store: &Arc<dyn ObjectStore>, auth: &SpaceAuthority, limit: Duration) -> Mounted {
    let node = Node::new().await;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let paths = (node.kleyad.run_dir.as_path(), &*node.state_dir());
    let mounts = Arc::new(SystemMounts);
    let mut options = daemon_options("alpha", paths, Arc::clone(store), clock, mounts);
    options.heartbeats_on_request = false;
    let daemon = run::start(options, CancellationToken::new()).unwrap();
    let mountpoint = node.tmp.path().join("mnt");
    let guard = MountGuard::with_limit(&mountpoint, limit);
    let enroll = SpaceIpcRequest::EnrollInfo {
        ipc_version: IPC_VERSION_V1,
    };
    let enroll = ipc_request(daemon.control_socket(), &enroll).await.unwrap();
    let now = SystemClock.now_unix();
    let (role, until) = (GrantRole::Writer, now + 86_400);
    let mut request = build_custom_attach_request(auth, &enroll, role, vec![], now, until);
    if let SpaceIpcRequest::AttachGrant {
        mountpoint: to,
        headless,
        ..
    } = &mut request
    {
        *to = Some(mountpoint.display().to_string());
        *headless = to.is_none();
    }
    let attached = ipc_request(daemon.control_socket(), &request).await;
    assert_eq!(attached.unwrap(), SpaceIpcResponse::Ok);
    Mounted {
        node,
        daemon,
        guard,
        mountpoint,
    }
}

/// What the rounds of one run came to.
#[derive(Debug, Default)]
struct Tally {
    rounds: usize,
    without_winner: Vec<String>,
    with_more_winners: Vec<String>,
    failures: BTreeMap<String, usize>,
    /// How long the claims took that won and that lost.
    won: Vec<Duration>,
    lost: Vec<Duration>,
}

impl Tally {
    /// Let everyone claim `task` at once, and let the winner release it again.
    fn round(&mut self, claimants: &mut [Claimant], task: &str) {
        let outcomes: Vec<(Said, Duration)> = std::thread::scope(|scope| {
            let claims: Vec<_> = claimants
                .iter_mut()
                .map(|claimant| {
                    scope.spawn(move || {
                        let begun = Instant::now();
                        (claimant.claim(task), begun.elapsed())
                    })
                })
                .collect();
            claims.into_iter().map(|it| it.join().unwrap()).collect()
        });
        self.rounds += 1;
        let mut winners = Vec::new();
        for (claimant, (said, took)) in claimants.iter().zip(outcomes) {
            match said {
                Said::Won => {
                    self.won.push(took);
                    winners.push(claimant);
                }
                Said::Lost => self.lost.push(took),
                Said::Failed(why) => *self.failures.entry(why).or_default() += 1,
            }
        }
        match winners.as_slice() {
            [] => self.without_winner.push(task.to_owned()),
            [winner] => winner.release(task),
            _ => self.with_more_winners.push(task.to_owned()),
        }
    }

    fn check(&self) {
        assert_eq!(self.with_more_winners, Vec::<String>::new(), "{self:?}");
        assert_eq!(self.without_winner, Vec::<String>::new(), "{self:?}");
        assert_eq!(self.failures, BTreeMap::new());
    }
}

/// The `share` quantile of `times` in milliseconds.
fn quantile(times: &mut [Duration], share: f64) -> f64 {
    times.sort_unstable();
    #[allow(clippy::cast_precision_loss, clippy::cast_sign_loss)]
    #[allow(clippy::cast_possible_truncation)] // An index below the number of times.
    let index = ((times.len() - 1) as f64 * share).round() as usize;
    times[index].as_secs_f64() * 1_000.0
}

/// Let `programs` claim names on `mounts` for `rounds`. Every name is used for two rounds, so
/// that every second one asks for a name that was released a moment ago.
async fn contend(
    store: Arc<dyn ObjectStore>,
    contest: Contest,
    (mounts, programs, rounds): (usize, usize, usize),
    limit: Duration,
) -> Tally {
    let auth = SpaceAuthority::new("alpha", 0x7C);
    auth.init_in(store.as_ref()).await;
    let mut mounted = Vec::new();
    for _ in 0..mounts {
        mounted.push(Box::pin(mount(&store, &auth, limit)).await);
    }
    let dirs: Vec<PathBuf> = mounted
        .iter()
        .map(|mounted| mounted.mountpoint.join(contest.dir()))
        .collect();
    let contending = tokio::task::spawn_blocking(move || {
        let mut claimants: Vec<Claimant> = (0..programs)
            .map(|number| Claimant::new(contest, number, dirs[number % dirs.len()].clone()))
            .collect();
        let mut tally = Tally::default();
        for round in 0..rounds {
            tally.round(&mut claimants, &format!("task-{}", round / 2));
        }
        tally
    });
    let tally = contending.await.unwrap();
    show_calls(&mounted);
    for Mounted {
        node,
        daemon,
        guard,
        ..
    } in mounted
    {
        let ended = tokio::time::timeout(STEP_LIMIT, daemon.shutdown()).await;
        ended.unwrap().unwrap();
        drop(guard);
        node.kleyad.stop().await;
    }
    tally
}

/// Print how many calls of each kind the kernel has sent to each mount.
fn show_calls(mounted: &[Mounted]) {
    let Ok(all) = fs::read_to_string("/proc/self/mountstats") else {
        return;
    };
    for mounted in mounted {
        let device = format!(" mounted on {} ", mounted.mountpoint.display());
        let own = all.split("\ndevice ").find(|part| part.contains(&device));
        let calls = own.unwrap_or_default().lines().filter_map(|line| {
            let (call, counts) = line.trim().split_once(": ")?;
            let is_call = call.bytes().all(|byte| byte.is_ascii_uppercase());
            let count = counts.split(' ').next()?;
            (is_call && count != "0").then(|| format!("{call} {count}"))
        });
        println!("{}", calls.collect::<Vec<_>>().join(", "));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_of_several_programs_on_several_mounts_wins_each_time() {
    if !can_mount() {
        return;
    }
    let store = InMemoryObjectStore::new(Arc::new(SystemClock));
    let limit = Duration::from_secs(240);
    let store = Arc::new(store);
    let contest = Contest::Claims;
    contend(store, contest, (3, 6, 20), limit).await.check();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_of_several_programs_gets_a_name_in_shared_each_time() {
    if !can_mount() {
        return;
    }
    let store = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
    let limit = Duration::from_secs(240);
    let contest = Contest::Names;
    contend(store, contest, (3, 6, 20), limit).await.check();
}

/// Of the programs that move one file away, or remove it, each through its own mount, one succeeds
/// and the others hear that they did not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_of_several_programs_takes_a_file_in_shared_each_time() {
    if !can_mount() {
        return;
    }
    let store: Arc<dyn ObjectStore> = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
    let auth = SpaceAuthority::new("alpha", 0x7E);
    auth.init(store.as_ref());
    let mut mounted = Vec::new();
    for _ in 0..3 {
        let limit = Duration::from_secs(240);
        mounted.push(Box::pin(mount(&store, &auth, limit)).await);
    }
    let dirs = mounted.iter().map(|it| it.mountpoint.join("shared"));
    let dirs: Vec<PathBuf> = dirs.collect();
    blocking(move || {
        for round in 0..12 {
            take_round(&dirs, round);
        }
    })
    .await;
    for mounted in mounted {
        let ended = tokio::time::timeout(STEP_LIMIT, mounted.daemon.shutdown()).await;
        ended.unwrap().unwrap();
        drop(mounted.guard);
        mounted.node.kleyad.stop().await;
    }
}

/// Offer one file or directory in `dirs`, the mounts of `shared`, and let everyone take it.
fn take_round(dirs: &[PathBuf], round: usize) {
    let job = format!("job-{round}");
    let is_dir = round % 3 == 2;
    if is_dir {
        fs::create_dir(dirs[0].join(&job)).unwrap();
    } else {
        File::create_new(dirs[0].join(&job)).unwrap();
    }
    for (host, dir) in dirs.iter().enumerate() {
        // A change by the store shows a host what the others have changed.
        fs::create_dir(dir.join(format!("seen-{round}-{host}"))).unwrap();
        let begun = Instant::now();
        while !dir.join(&job).exists() {
            assert!(begun.elapsed() < STEP_LIMIT, "{host} does not see {job}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    let take = |host: usize, dir: &PathBuf| match round % 3 {
        0 => fs::rename(dir.join(&job), dir.join(format!("taken-{round}-{host}"))),
        1 => fs::remove_file(dir.join(&job)),
        _ => fs::remove_dir(dir.join(&job)),
    };
    let taken: Vec<std::io::Result<()>> = std::thread::scope(|scope| {
        let programs = dirs.iter().enumerate();
        let programs: Vec<_> = programs
            .map(|(host, dir)| scope.spawn(move || take(host, dir)))
            .collect();
        programs.into_iter().map(|it| it.join().unwrap()).collect()
    });
    let winners = taken.iter().filter(|it| it.is_ok()).count();
    assert_eq!(winners, 1, "round {round}: {taken:?}");
    for lost in taken.iter().filter_map(|it| it.as_ref().err()) {
        let kinds = [ErrorKind::NotFound, ErrorKind::PermissionDenied];
        assert!(kinds.contains(&lost.kind()), "round {round}: {lost}");
    }
}

/// A program that looks for the file sees that it is there or gone, and what it cannot do.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn programs_read_release_and_cannot_misuse_claims() {
    if !can_mount() {
        return;
    }
    let store: Arc<dyn ObjectStore> = Arc::new(InMemoryObjectStore::new(Arc::new(SystemClock)));
    let auth = SpaceAuthority::new("alpha", 0x7D);
    auth.init(store.as_ref());
    let limit = Duration::from_secs(240);
    let mounted = Box::pin(mount(&store, &auth, limit)).await;
    let dir = mounted.mountpoint.join("shared/claims");
    blocking(move || {
        let task = dir.join("task");
        fs::write(&task, "first\n").unwrap();
        fs::write(&task, "second, and longer\n").unwrap();
        let mut file = File::options().append(true).open(&task).unwrap();
        file.write_all(b"third\n").unwrap();
        drop(file);
        assert_eq!(
            fs::read_to_string(&task).unwrap(),
            "second, and longer\nthird\n"
        );
        let names = fs::read_dir(&dir).unwrap();
        let names: Vec<_> = names.map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(names, ["task"]);

        let denied = |result: std::io::Result<()>| result.unwrap_err().kind();
        let perm = ErrorKind::PermissionDenied;
        assert_eq!(denied(fs::create_dir(dir.join("sub"))), perm);
        assert_eq!(denied(fs::rename(&task, dir.join("other"))), perm);
        assert_eq!(denied(fs::hard_link(&task, dir.join("other"))), perm);
        assert_eq!(denied(fs::write(dir.join(".hidden"), "x")), perm);
        // The kernel writes in the background, so programs learn of it when they sync or close.
        let mut large = File::create_new(dir.join("large")).unwrap();
        let written = large.write_all(&[b'x'; CLAIM_BYTES_MAX + 1]);
        let written = written.and_then(|()| large.sync_all());
        assert_eq!(denied(written), ErrorKind::FileTooLarge);
        drop(large);
        fs::remove_file(dir.join("large")).unwrap();
        assert!(fs::remove_dir(&dir).is_err());

        fs::remove_file(&task).unwrap();
        assert!(!task.exists());
        assert_eq!(denied(fs::remove_file(&task)), ErrorKind::NotFound);
        assert_eq!(
            File::create_new(&task).map(drop).map_err(|e| e.kind()),
            Ok(())
        );
        let taken = File::create_new(&task).map(drop).map_err(|e| e.kind());
        assert_eq!(taken, Err(ErrorKind::AlreadyExists));
    })
    .await;
    let ended = tokio::time::timeout(STEP_LIMIT, mounted.daemon.shutdown()).await;
    ended.unwrap().unwrap();
    drop(mounted.guard);
    mounted.node.kleyad.stop().await;
}

/// Exclusive creation over a real store, in `shared/claims` or, with `KLEYA_CLAIM_NAMES`, in
/// `shared`, as many rounds as `KLEYA_CLAIM_ROUNDS` says or 1,000:
///
/// ```text
/// KLEYA_S3_CONTRACT_BUCKET=<bucket> KLEYA_S3_CONTRACT_REGION=<region> \
/// KLEYA_S3_CONTRACT_ENDPOINT=<https://...> KLEYA_S3_CONTRACT_PREFIX=<prefix of its own> \
/// cargo test -p space-daemon --release --test daemon_e2e -- --ignored --nocapture \
///   kernel_claims
/// ```
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs an S3-compatible store; set KLEYA_S3_CONTRACT_BUCKET"]
async fn one_of_ten_programs_on_five_mounts_wins_over_a_real_store() {
    assert!(can_mount());
    let read = |name: &str| env::var(format!("KLEYA_S3_CONTRACT_{name}")).ok();
    let config = S3StoreConfig {
        bucket: read("BUCKET").unwrap(),
        prefix: read("PREFIX").unwrap(),
        endpoint_url: read("ENDPOINT"),
        region: read("REGION"),
        force_path_style: None,
        static_credentials: None,
    };
    let store = Arc::new(S3ObjectStore::from_config(&config).await.unwrap());
    let rounds = env::var("KLEYA_CLAIM_ROUNDS").map_or(1_000, |rounds| rounds.parse().unwrap());
    let limit = Duration::from_secs(3_600);
    let begun = Instant::now();
    let names = env::var_os("KLEYA_CLAIM_NAMES").is_some();
    let contest = if names {
        Contest::Names
    } else {
        Contest::Claims
    };
    let mut tally = contend(store, contest, (5, 10, rounds), limit).await;
    println!(
        "{} rounds in {:?}: {} without a winner, {} with more than one, failures {:?}",
        tally.rounds,
        begun.elapsed(),
        tally.without_winner.len(),
        tally.with_more_winners.len(),
        tally.failures
    );
    for (what, times) in [("won", &mut tally.won), ("lost", &mut tally.lost)] {
        let [half, most, all] = [0.5, 0.99, 1.0].map(|share| quantile(times, share));
        let count = times.len();
        println!("{what} {count}: p50 {half:.1} ms, p99 {most:.1} ms, longest {all:.1} ms");
    }
    tally.check();
}
