//! A daemon that is killed at each step of what it does, and another that goes on after it.
//!
//! Each case runs in a process of its own, which ends with `SIGKILL` between two changes to the
//! local store or to the bucket. The next daemon must find every edit that a program had made,
//! and what is in the bucket must be complete.

mod bucket;

use super::{
    build_custom_attach_request,
    collection::{files_of, Files},
    short_tmp, spawn_daemon_with_mounts, FakeMounts, SpaceAuthority, TestKleyad, T0,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use bucket::Bucket;
use kleya_net::HostIdentity;
use space_core::{
    authority::{open_record, LEASE_AAD, QUARANTINE_AAD},
    crypto::{s3_keys, sign_space_grant, AttachSubkeys, HybridSigningKeyPair},
    fakes::FakeClock,
    limits::{
        GC_GRANT_TTL_SECONDS, GC_RETENTION_SECONDS, IPC_VERSION_V1, LEASE_HEARTBEAT_SECONDS,
        RECLAIM_QUIET_SECONDS,
    },
    model::{
        worker::{WorkerLockAuthority, WorkerRequest, WorkerResponse},
        Blake3Digest, CommitVcs, GrantRole, IrohEndpointId, LeaseMode, QuarantineRecord,
        SpaceIpcErrorCode, SpaceIpcRequest, SpaceIpcResponse, WorkspaceDurability,
        WorkspaceFlushState, WorkspaceLease, WorkspaceName,
    },
    ports::{Clock, ObjectStore},
};
use space_daemon::{ipc::ipc_request, run::RunningDaemon, worker::execute_worker};
use space_nfs::{
    crash::{steps_taken, CRASH_AT_VAR},
    proto::{CreateHow3, FType3, NfsStat3, SAttr3},
};
use std::{
    collections::BTreeMap,
    fs,
    future::Future,
    os::unix::process::ExitStatusExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
};

const DAY: u64 = 86_400;
/// Children that run at the same time.
const CHILDREN: usize = 8;
/// A case with fewer steps would not reach what it is for.
const STEPS_MIN: u64 = 10;
const COMMIT: &[u8] = b"tree 0\n";

fn workspace() -> WorkspaceName {
    WorkspaceName::new("dev").unwrap()
}

/// The same owner in every process.
fn authority() -> SpaceAuthority {
    let mut auth = SpaceAuthority::new("alpha", 0x5C);
    auth.root = HybridSigningKeyPair::from_seeds([3; 32], [4; 32]).unwrap();
    auth.config.space_id = auth.root.space_id();
    auth
}

/// Bytes that make one chunk, and not an inline file.
fn chunk(seed: u8) -> Vec<u8> {
    (0..9_000_u32)
        .map(|n| n.to_le_bytes()[0] ^ seed.wrapping_mul(31))
        .collect()
}

fn files(all: &[(&str, &[u8])]) -> Files {
    let file = |(name, bytes): &(&str, &[u8])| ((*name).to_owned(), bytes.to_vec());
    all.iter().map(file).collect()
}

/// A host that runs the daemon. Its state is in `<root>/<name>`, and the bucket beside it.
struct Machine {
    auth: SpaceAuthority,
    clock: Arc<FakeClock>,
    bucket: Arc<Bucket>,
    mounts: Arc<FakeMounts>,
    kleyad: TestKleyad,
    daemon: RunningDaemon,
    mountpoint: String,
}

impl Machine {
    async fn start(root: &Path, name: &str) -> Self {
        let home = root.join(name);
        let (identity, run) = (home.join("identity"), home.join("run"));
        fs::create_dir_all(&identity).unwrap();
        let known = identity.join("identity").exists();
        let identity = HostIdentity::load_or_create(&identity, !known).unwrap();
        // Sockets of a process that was killed.
        let _ = fs::remove_dir_all(&run);
        let kleyad = TestKleyad::start_as(run, identity).await;
        let clock = Arc::new(FakeClock::new(clock_of(root)));
        let bucket = Bucket::open(&root.join("bucket"), Arc::clone(&clock) as Arc<dyn Clock>);
        let (bucket, mounts) = (Arc::new(bucket), Arc::new(FakeMounts::default()));
        let daemon = spawn_daemon_with_mounts(
            "alpha",
            (&kleyad.run_dir, &home.join("state")),
            Arc::clone(&bucket) as Arc<dyn ObjectStore>,
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::clone(&mounts) as _,
        );
        Self {
            auth: authority(),
            clock,
            bucket,
            mounts,
            kleyad,
            daemon,
            mountpoint: home.join("mnt").display().to_string(),
        }
    }

    async fn ask(&self, request: SpaceIpcRequest) -> SpaceIpcResponse {
        ipc_request(self.daemon.control_socket(), &request)
            .await
            .unwrap()
    }

    /// Mount the Space with a new grant.
    async fn mount(&self) -> SpaceIpcResponse {
        let ipc_version = IPC_VERSION_V1;
        let enroll = self.ask(SpaceIpcRequest::EnrollInfo { ipc_version }).await;
        let now = self.clock.now_unix();
        let (role, until) = (GrantRole::Writer, now + DAY);
        let mut request =
            build_custom_attach_request(&self.auth, &enroll, role, vec![], now, until);
        if let SpaceIpcRequest::AttachGrant { mountpoint, .. } = &mut request {
            *mountpoint = Some(self.mountpoint.clone());
        }
        self.ask(request).await
    }

    async fn attach(&self, takeover: bool) -> SpaceIpcResponse {
        self.ask(SpaceIpcRequest::WsAttach {
            ipc_version: IPC_VERSION_V1,
            workspace: workspace(),
            mode: Some(LeaseMode::Optimistic),
            takeover,
        })
        .await
    }

    async fn release(&self) -> SpaceIpcResponse {
        self.ask(SpaceIpcRequest::WsRelease {
            ipc_version: IPC_VERSION_V1,
            workspace: workspace(),
        })
        .await
    }

    async fn unmount(&self, offline: bool, discard: bool) -> SpaceIpcResponse {
        self.ask(SpaceIpcRequest::Unmount {
            ipc_version: IPC_VERSION_V1,
            force: false,
            offline,
            discard,
        })
        .await
    }

    async fn sign(&self) -> SpaceIpcResponse {
        self.ask(SpaceIpcRequest::SignCommit {
            ipc_version: IPC_VERSION_V1,
            workspace: workspace(),
            vcs: CommitVcs::Git,
            payload_b64: B64.encode(COMMIT),
        })
        .await
    }

    async fn flush(&self) -> space_core::Result<Blake3Digest> {
        Box::pin(self.daemon.daemon().flush_workspace(&workspace())).await
    }

    async fn status(&self) -> Option<WorkspaceDurability> {
        let ipc_version = IPC_VERSION_V1;
        let answer = self.ask(SpaceIpcRequest::Status { ipc_version }).await;
        let SpaceIpcResponse::Status { durability, .. } = answer else {
            panic!("expected a status, got {answer:?}");
        };
        let all = durability.unwrap().workspaces;
        all.into_iter()
            .find(|status| status.workspace == workspace())
    }

    async fn write(&self, path: &str, bytes: &[u8]) {
        let vfs = self.daemon.daemon().vfs().await.unwrap();
        let (dir, name) = path.rsplit_once('/').unwrap();
        let dir = vfs.lookup_rel_path(dir).unwrap().unwrap();
        let how = CreateHow3::Unchecked(SAttr3 {
            mode: Some(0o644),
            size: Some(0),
            ..SAttr3::default()
        });
        let file = vfs.create(dir, name, how).await.unwrap();
        vfs.write(file.ino, 0, bytes).await.unwrap();
        self.answer().await;
    }

    /// Do what the server does before a program learns that a change has been made.
    async fn answer(&self) {
        let vfs = self.daemon.daemon().vfs().await.unwrap();
        vfs.store().synced().await.unwrap();
    }

    /// Write an artifact, and publish it by renaming it.
    async fn publish(&self, name: &str, bytes: &[u8]) {
        self.write("artifacts/.part", bytes).await;
        let vfs = self.daemon.daemon().vfs().await.unwrap();
        let dir = vfs.lookup_rel_path("artifacts").unwrap().unwrap();
        vfs.rename(dir, ".part", dir, name).unwrap();
        self.answer().await;
    }

    /// Every file below `path`, or `None` if there is no such directory.
    async fn tree(&self, path: &str) -> Option<Files> {
        let vfs = self.daemon.daemon().vfs().await.unwrap();
        let mut open = vec![(vfs.lookup_rel_path(path).unwrap()?, String::new())];
        let mut found = Files::new();
        while let Some((dir, prefix)) = open.pop() {
            for (name, ino) in vfs.store().get_dirents(dir).unwrap() {
                let path = format!("{prefix}{name}");
                let inode = vfs.store().get_inode(ino).unwrap().unwrap();
                if inode.ftype == FType3::Dir {
                    open.push((ino, format!("{path}/")));
                } else {
                    let read = vfs.read(ino, 0, 1 << 20).await.unwrap();
                    found.insert(path, read.data);
                }
            }
        }
        Some(found)
    }

    async fn stored_lease(&self) -> Option<WorkspaceLease> {
        let key = s3_keys::workspace_lease(&self.auth.keys, &workspace());
        let object = self.bucket.get(&key).await.unwrap()?;
        Some(open_record(&self.auth.keys, &key, LEASE_AAD, &object.bytes).unwrap())
    }

    async fn committed(&self) -> Files {
        let lease = self.stored_lease().await.unwrap();
        let read = files_of(self.bucket.as_ref(), &self.auth.keys, &lease.root_snapshot);
        read.await.unwrap()
    }

    /// The files of each quarantined snapshot in the bucket.
    async fn stored_quarantines(&self) -> Vec<Files> {
        let mut trees = Vec::new();
        for object in self.bucket.list("quarantine/").await.unwrap() {
            let bytes = self.bucket.get(&object.key).await.unwrap().unwrap().bytes;
            let record: QuarantineRecord =
                open_record(&self.auth.keys, &object.key, QUARANTINE_AAD, &bytes).unwrap();
            let digest = record.orphaned_snapshot;
            let read = files_of(self.bucket.as_ref(), &self.auth.keys, &digest);
            trees.push(read.await.unwrap());
        }
        trees
    }

    /// Delete what no snapshot has needed for the retention time.
    async fn collect_garbage(&self) {
        let (ml_seed, ed_seed) = ([0x31; 32], [0x32; 32]);
        let key = HybridSigningKeyPair::from_seeds(ml_seed, ed_seed).unwrap();
        let (member, now) = (
            IrohEndpointId::from_bytes([0x33; 32]),
            self.clock.now_unix(),
        );
        let grant = sign_space_grant(
            &self.auth.root,
            &self.auth.access,
            member,
            key.public_key().clone(),
            GrantRole::Writer,
            Vec::new(),
            now,
            now + GC_GRANT_TTL_SECONDS,
        );
        let lock = WorkerLockAuthority {
            member,
            workspace: workspace(),
            mldsa65_seed_b64: B64.encode(ml_seed),
            ed25519_seed_b64: B64.encode(ed_seed),
            grant: grant.unwrap(),
        };
        let request = WorkerRequest::Gc {
            config: Box::new(self.auth.config.clone()),
            subkeys: Box::new(AttachSubkeys {
                domain_keys: self.auth.keys.clone(),
                root_public_key: self.auth.root.public_key().clone(),
                s3_credentials: None,
            }),
            dry_run: false,
            lock: Some(Box::new(lock)),
        };
        let bucket = Arc::clone(&self.bucket) as Arc<dyn ObjectStore>;
        let operator = short_tmp();
        let done = execute_worker(request, Some(bucket), operator.path()).await;
        assert!(matches!(done.unwrap(), WorkerResponse::GcReport { .. }));
    }

    /// End in order, as after a termination signal.
    async fn stop(self) {
        let _ = self.daemon.shutdown().await.unwrap();
        self.kleyad.stop().await;
    }
}

fn clock_of(root: &Path) -> u64 {
    fs::read_to_string(root.join("clock")).map_or(T0, |time| time.parse().unwrap())
}

/// Note that a child has been told of something, which must therefore last.
fn mark(root: &Path, what: &str) {
    fs::write(root.join(format!("done-{what}")), b"").unwrap();
}

fn is_marked(root: &Path, what: &str) -> bool {
    root.join(format!("done-{what}")).exists()
}

fn assert_ok(answer: &SpaceIpcResponse) {
    assert_eq!(*answer, SpaceIpcResponse::Ok);
}

/// The workspace as `edit` has flushed it.
fn flushed() -> Files {
    files(&[("a", b"first"), ("c", b"gone soon"), ("big", &chunk(1))])
}

/// The workspace as `edit` leaves it, with changes that are not flushed.
fn edited() -> Files {
    files(&[("a", b"second"), ("sub/big", &chunk(1)), ("new", &chunk(2))])
}

/// The workspace after another host has taken it.
fn taken() -> Files {
    files(&[("a", b"theirs"), ("c", b"gone soon"), ("big", &chunk(1))])
}

async fn write_late(host: &Machine, root: &Path) {
    host.write("ws/dev/late", b"late").await;
    mark(root, "late");
}

async fn edit(root: &Path) {
    let host = Machine::start(root, "a").await;
    assert_ok(&host.mount().await);
    assert_ok(&host.attach(false).await);
    for (name, bytes) in flushed() {
        host.write(&format!("ws/dev/{name}"), &bytes).await;
    }
    host.flush().await.unwrap();
    host.write("ws/dev/a", b"second").await;
    host.write("ws/dev/new", &chunk(2)).await;
    let vfs = host.daemon.daemon().vfs().await.unwrap();
    let dir = vfs.lookup_rel_path("ws/dev").unwrap().unwrap();
    vfs.remove(dir, "c").await.unwrap();
    let sub = vfs.mkdir(dir, "sub", SAttr3::default()).unwrap().ino;
    vfs.rename(dir, "big", sub, "big").unwrap();
    host.answer().await;
    assert_eq!(host.tree("ws/dev").await, Some(edited()));
}

async fn take_over(root: &Path) {
    let other = Machine::start(root, "b").await;
    assert_ok(&other.mount().await);
    assert_ok(&other.attach(true).await);
    other.write("ws/dev/a", b"theirs").await;
    other.flush().await.unwrap();
    assert_eq!(other.committed().await, taken());
}

/// Store a workspace and two artifacts from another host.
async fn contribute(root: &Path) {
    let other = Machine::start(root, "b").await;
    assert_ok(&other.mount().await);
    assert_ok(&other.attach(false).await);
    other.write("ws/dev/a", b"theirs").await;
    for (name, bytes) in contributed() {
        other.publish(&name, &bytes).await;
    }
    other.stop().await;
}

fn contributed() -> Files {
    files(&[("report", b"theirs"), ("big", &chunk(1))])
}

/// Whether an unmount that was completed has kept the local store.
fn is_retained(ended: &SpaceIpcResponse) -> bool {
    let SpaceIpcResponse::Unmounted { store_retained, .. } = ended else {
        panic!("not unmounted: {ended:?}");
    };
    *store_retained
}

/// Store the first content of the workspace from another host.
async fn seed(root: &Path) {
    let other = Machine::start(root, "b").await;
    assert_ok(&other.mount().await);
    assert_ok(&other.attach(false).await);
    for (name, bytes) in flushed() {
        other.write(&format!("ws/dev/{name}"), &bytes).await;
    }
    other.stop().await;
}

/// Let the grant of `host` end, and then the daemon.
async fn expire(host: &Machine, root: &Path) {
    host.clock.advance(DAY);
    host.daemon.daemon().evict_ended_grant_if_needed().await;
    mark(root, "late");
    let refused = host.unmount(false, false).await;
    assert!(matches!(
        refused,
        SpaceIpcResponse::Error {
            code: SpaceIpcErrorCode::Unauthorized,
            ..
        }
    ));
    assert!(is_retained(&host.unmount(true, false).await));
}

/// Give up the extents of every flushed file, and return how many had any.
async fn reclaim_all(host: &Machine) -> usize {
    let vfs = host.daemon.daemon().vfs().await.unwrap();
    let later = 2 * RECLAIM_QUIET_SECONDS * 1_000_000_000;
    let now_ns = vfs.store().next_monotonic_ns() + later;
    vfs.reclaim_quiet(now_ns, || false).unwrap().files
}

/// Move a file to where no snapshot contains it.
async fn hide(host: &Machine) {
    let vfs = host.daemon.daemon().vfs().await.unwrap();
    let dir = vfs.lookup_rel_path("ws/dev").unwrap().unwrap();
    let target = vfs.mkdir(dir, "target", SAttr3::default()).unwrap().ino;
    vfs.rename(dir, "big", target, "big").unwrap();
    host.flush().await.unwrap();
}

/// What a child does. It ends without cleaning up, unless it is killed before.
async fn act(what: &str, root: &Path) {
    match what {
        "edit" => return edit(root).await,
        "take over" => return take_over(root).await,
        "seed" => return seed(root).await,
        "contribute" => return contribute(root).await,
        _ => {}
    }
    let host = Machine::start(root, "a").await;
    assert_ok(&host.mount().await);
    match what {
        "resume and flush" => {
            assert_ok(&host.attach(false).await);
            write_late(&host, root).await;
            let signed = host.sign().await;
            assert!(matches!(signed, SpaceIpcResponse::CommitSigned { .. }));
            mark(root, "signed");
            host.flush().await.unwrap();
        }
        // The files are flushed, and no program uses them any more.
        "flush and reclaim" => {
            assert_ok(&host.attach(false).await);
            write_late(&host, root).await;
            host.flush().await.unwrap();
            assert_eq!(reclaim_all(&host).await, 4);
        }
        // Nothing is read, so all content is in the bucket only.
        "hold" => assert_ok(&host.attach(false).await),
        "hide" => hide(&host).await,
        "release" => {
            assert_ok(&host.release().await);
            mark(root, "released");
        }
        "unmount" => {
            host.mounts.leave_dirty("dev", "late", b"late");
            let ended = host.unmount(false, false).await;
            assert_eq!(ended, super::unmounted_clean());
            mark(root, "late");
            mark(root, "released");
        }
        "unmount offline" => {
            host.mounts.leave_dirty("dev", "late", b"late");
            assert!(is_retained(&host.unmount(true, false).await));
            mark(root, "late");
        }
        "expire" => {
            host.mounts.leave_dirty("dev", "late", b"late");
            expire(&host, root).await;
        }
        "discard" => {
            assert!(!is_retained(&host.unmount(true, true).await));
            mark(root, "discarded");
        }
        "find it taken" => {}
        "lose it" => {
            write_late(&host, root).await;
            take_over(root).await;
            host.mounts.leave_dirty("dev", "last", b"last");
            let fenced = host.flush().await.unwrap_err();
            assert!(fenced.to_string().contains("fenced"), "{fenced}");
            mark(root, "last");
        }
        "notice it" => {
            write_late(&host, root).await;
            take_over(root).await;
            host.mounts.leave_dirty("dev", "last", b"last");
            host.clock.advance(LEASE_HEARTBEAT_SECONDS);
            assert_eq!(host.daemon.daemon().heartbeat().await, 1);
            mark(root, "last");
            mark(root, "noticed");
        }
        "notice it idle" => {
            take_over(root).await;
            host.clock.advance(LEASE_HEARTBEAT_SECONDS);
            assert_eq!(host.daemon.daemon().heartbeat().await, 1);
            mark(root, "noticed");
        }
        "write a report" => host.publish("report", b"ours").await,
        "show" => {
            host.daemon.daemon().apply_contributions().await;
            host.answer().await;
            mark(root, "shown");
        }
        "attach and flush" => {
            assert_ok(&host.attach(false).await);
            host.flush().await.unwrap();
        }
        "attach" => {
            assert_ok(&host.attach(false).await);
            write_late(&host, root).await;
        }
        "claim" => claim_and_release(&host, root).await,
        other => panic!("nothing to do for '{other}'"),
    }
}

impl Machine {
    /// Claim `name` for a program with this verifier, as `open` with `O_CREAT | O_EXCL` does.
    async fn claim(&self, name: &str, verifier: [u8; 8]) -> Result<u64, NfsStat3> {
        let vfs = self.daemon.daemon().vfs().await.unwrap();
        let shared = vfs.lookup_rel_path("shared").unwrap().unwrap();
        let claims = vfs.lookup(shared, "claims").unwrap().0;
        let how = CreateHow3::Exclusive(verifier);
        let created = vfs.create(claims, name, how).await;
        created.map(|made| made.ino).map_err(|(status, _)| status)
    }
}

async fn claim_and_release(host: &Machine, root: &Path) {
    let file = host.claim("task", [1; 8]).await.unwrap();
    mark(root, "claimed");
    let vfs = host.daemon.daemon().vfs().await.unwrap();
    vfs.write(file, 0, b"mine").await.unwrap();
    mark(root, "releasing");
    let shared = vfs.lookup_rel_path("shared").unwrap().unwrap();
    let claims = vfs.lookup(shared, "claims").unwrap().0;
    vfs.remove(claims, "task").await.unwrap();
    mark(root, "released");
}

const CHILD_VAR: &str = "KLEYA_TEST_CRASH_CHILD";

/// Runs in a process of its own. Does nothing in an ordinary test run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn crash_child() {
    let Ok(work) = std::env::var(CHILD_VAR) else {
        return;
    };
    // Shown if the work fails.
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_ansi(false)
        .with_test_writer()
        .init();
    let (root, what) = work.split_once(':').unwrap();
    let root = Path::new(root);
    act(what, root).await;
    fs::write(root.join("steps"), steps_taken().to_string()).unwrap();
    std::process::exit(0);
}

/// Let a child do `what`, and kill it at a step. Returns whether it got to the end.
fn run_child(what: &str, root: &Path, crash_at: u64) -> bool {
    let ended = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crashes::crash_child", "--nocapture"])
        .env(CHILD_VAR, format!("{}:{what}", root.display()))
        .env(CRASH_AT_VAR, crash_at.to_string())
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let is_killed = ended.status.signal() == Some(9);
    let said = String::from_utf8_lossy(&ended.stdout);
    let warned = String::from_utf8_lossy(&ended.stderr);
    assert!(
        is_killed || ended.status.success(),
        "{what} at {crash_at}: {said}{warned}"
    );
    ended.status.success()
}

/// Kill a child at every step of `what`, on hosts as `before` leaves them, and `check` each.
fn at_every_step<F: Future<Output = ()>>(
    before: &[&str],
    what: &str,
    check: impl Fn(PathBuf) -> F + Sync,
) {
    let prepared = short_tmp();
    for work in before {
        assert!(run_child(work, prepared.path(), 0));
    }
    let copy = || {
        let root = short_tmp();
        let from = format!("{}/.", prepared.path().display());
        let mut copy = Command::new("cp");
        copy.arg("-a").arg(from).arg(root.path());
        assert!(copy.status().unwrap().success());
        root
    };
    let whole = copy();
    assert!(run_child(what, whole.path(), 0));
    let steps = fs::read_to_string(whole.path().join("steps")).unwrap();
    let steps: u64 = steps.parse().unwrap();
    assert!(steps >= STEPS_MIN, "{steps} steps");
    let next = AtomicU64::new(0);
    std::thread::scope(|scope| {
        for _ in 0..CHILDREN {
            scope.spawn(|| loop {
                let step = next.fetch_add(1, Ordering::SeqCst);
                if step > steps {
                    return;
                }
                let root = copy();
                let is_whole = run_child(what, root.path(), step);
                assert!(
                    !is_whole || step == 0 || step > steps / 2,
                    "no end at {step}"
                );
                let runtime = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build();
                let check = check(root.path().to_path_buf());
                let checked = std::panic::AssertUnwindSafe(|| runtime.unwrap().block_on(check));
                let checked = std::panic::catch_unwind(checked);
                // The cause has been printed already.
                assert!(
                    checked.is_ok(),
                    "after a crash of {what} at step {step} of {steps}"
                );
            });
        }
    });
}

/// The next daemon goes on with the workspace. It has all edits, also those that were made last,
/// and can store them.
async fn check_kept(root: PathBuf) {
    let host = Machine::start(&root, "a").await;
    assert_ok(&host.mount().await);
    assert_ok(&host.attach(false).await);
    let mut shown = host.tree("ws/dev").await.unwrap();
    let late = shown.remove("late");
    assert!(late.as_deref() == Some(b"late") || !is_marked(&root, "late"));
    assert_eq!(shown, edited());
    assert_eq!(host.tree("ws/.quarantine").await, Some(Files::new()));

    host.flush().await.unwrap();
    assert_eq!(
        host.status().await.unwrap().state,
        WorkspaceFlushState::Clean
    );
    shown.extend(late.map(|bytes| ("late".to_owned(), bytes)));
    assert_eq!(host.committed().await, shown);
    if is_marked(&root, "signed") {
        let key = s3_keys::commit_sig(&host.auth.keys, &Blake3Digest::hash(COMMIT));
        assert!(host.bucket.get(&key).await.unwrap().is_some());
    }
    let ended = host.unmount(false, false).await;
    assert_eq!(ended, super::unmounted_clean());
    assert!(!root.join("a/state/alpha/store").exists());
    host.stop().await;

    let other = Machine::start(&root, "b").await;
    assert_ok(&other.mount().await);
    assert_ok(&other.attach(false).await);
    assert_eq!(other.tree("ws/dev").await.unwrap(), shown);
    other.stop().await;
}

#[test]
fn a_crash_after_a_restart_and_during_a_flush_loses_nothing() {
    at_every_step(&["edit"], "resume and flush", check_kept);
}

#[test]
fn a_crash_while_local_extents_are_given_up_loses_nothing() {
    at_every_step(&["edit"], "flush and reclaim", check_kept);
}

/// A flush without a file that this host has not changed: it was moved to an ignored directory.
/// If the update of the lease had taken effect, nothing protects its content in the bucket any
/// longer, and the next daemon must not count on that when the file is moved back.
#[test]
fn a_crash_during_a_flush_leaves_no_chunk_that_is_wrongly_taken_for_stored() {
    let move_back = |root: PathBuf| async move {
        let later = T0 + 2 * GC_RETENTION_SECONDS;
        fs::write(root.join("clock"), later.to_string()).unwrap();
        let host = Machine::start(&root, "a").await;
        host.collect_garbage().await;
        assert_ok(&host.mount().await);
        let vfs = host.daemon.daemon().vfs().await.unwrap();
        let dir = vfs.lookup_rel_path("ws/dev").unwrap().unwrap();
        if let Some(target) = vfs.lookup_rel_path("ws/dev/target").unwrap() {
            if vfs.lookup_rel_path("ws/dev/target/big").unwrap().is_some() {
                vfs.rename(target, "big", dir, "big").unwrap();
            }
        }
        drop(vfs);
        host.flush().await.unwrap();
        assert_eq!(host.committed().await, flushed());
        assert_eq!(host.tree("ws/dev").await, Some(flushed()));
        host.stop().await;
    };
    at_every_step(&["seed", "hold"], "hide", move_back);
}

#[test]
fn a_crash_during_a_release_loses_nothing() {
    at_every_step(&["edit"], "release", check_kept);
}

#[test]
fn a_crash_during_an_unmount_loses_nothing() {
    at_every_step(&["edit"], "unmount", check_kept);
}

#[test]
fn a_crash_while_a_store_is_kept_loses_nothing() {
    at_every_step(&["edit"], "unmount offline", check_kept);
}

#[test]
fn a_crash_when_the_grant_expires_loses_nothing() {
    at_every_step(&["edit"], "expire", |root| async move {
        fs::write(root.join("clock"), (T0 + DAY).to_string()).unwrap();
        check_kept(root).await;
    });
}

/// Discarding is one step: the next daemon has all edits or the last flush.
#[test]
fn a_crash_while_edits_are_discarded_leaves_all_of_them_or_none() {
    at_every_step(&["edit"], "discard", |root| async move {
        let host = Machine::start(&root, "a").await;
        assert_ok(&host.mount().await);
        assert_ok(&host.attach(false).await);
        let shown = host.tree("ws/dev").await.unwrap();
        let is_whole = shown == edited() && !is_marked(&root, "discarded");
        assert!(is_whole || shown == flushed(), "{:?}", shown.keys());
        host.flush().await.unwrap();
        assert_eq!(host.committed().await, shown);
        host.stop().await;
    });
}

/// The edits are in quarantine, on this host and in the bucket, and the tree of the new holder
/// can be taken back.
async fn check_quarantined(root: PathBuf) {
    let host = Machine::start(&root, "a").await;
    let holder = host.stored_lease().await.unwrap().holder;
    if holder == Some(host.kleyad.endpoint_id) {
        host.stop().await;
        return check_kept(root).await;
    }
    assert_ok(&host.mount().await);
    let status = host.status().await.unwrap();
    assert_eq!(status.state, WorkspaceFlushState::Fenced);
    assert_eq!((status.unflushed_files, status.last_error), (0, None));
    let mut expected = edited();
    for name in ["late", "last"] {
        if is_marked(&root, name) {
            expected.insert(name.into(), name.into());
        }
    }
    let has_all = |tree: &Files| expected.iter().all(|(name, b)| tree.get(name) == Some(b));
    let stored = host.stored_quarantines().await;
    assert!(stored.iter().any(has_all), "{stored:?}");
    let here = host.tree("ws/.quarantine").await.unwrap();
    let mut trees: BTreeMap<String, Files> = BTreeMap::new();
    for (path, bytes) in here {
        let (tree, path) = path.split_once('/').unwrap();
        trees
            .entry(tree.to_owned())
            .or_default()
            .insert(path.to_owned(), bytes);
    }
    assert_eq!(trees.len(), 1, "{:?}", trees.keys());
    assert!(trees.values().all(has_all), "{trees:?}");
    assert_eq!(host.tree("ws/dev").await, Some(host.committed().await));

    assert_ok(&host.attach(true).await);
    assert_eq!(host.tree("ws/dev").await, Some(host.committed().await));
    host.write("ws/dev/after", b"after").await;
    host.flush().await.unwrap();
    assert_eq!(host.tree("ws/dev").await, Some(host.committed().await));
    host.stop().await;
}

#[test]
fn a_crash_after_a_takeover_leaves_every_edit_in_quarantine() {
    at_every_step(&["edit", "take over"], "find it taken", check_quarantined);
}

#[test]
fn a_crash_during_a_fence_leaves_every_edit_in_quarantine() {
    at_every_step(&["edit"], "lose it", check_quarantined);
}

#[test]
fn a_crash_after_a_heartbeat_found_a_takeover_leaves_every_edit_in_quarantine() {
    at_every_step(&["edit"], "notice it", check_quarantined);
}

/// Nothing is missing from the bucket, so there is no quarantine. Its next daemon either has the
/// workspace noted as fenced, or finds the takeover again.
#[test]
fn a_crash_while_an_idle_workspace_is_given_up_leaves_the_tree_of_the_new_holder() {
    at_every_step(&["seed", "hold"], "notice it idle", |root| async move {
        let host = Machine::start(&root, "a").await;
        let holder = host.stored_lease().await.unwrap().holder;
        assert_ok(&host.mount().await);
        if holder == Some(host.kleyad.endpoint_id) {
            assert_ok(&host.attach(false).await);
            assert_eq!(host.tree("ws/dev").await, Some(flushed()));
            return host.stop().await;
        }
        let status = host.status().await;
        let fenced = status.map(|status| (status.state, status.last_error));
        let expected = Some((WorkspaceFlushState::Fenced, None));
        assert!(fenced == expected || fenced.is_none() && !is_marked(&root, "noticed"));
        assert_eq!(host.stored_quarantines().await, Vec::<Files>::new());
        assert_eq!(host.tree("ws/.quarantine").await, Some(Files::new()));
        assert_ok(&host.attach(true).await);
        assert_eq!(host.tree("ws/dev").await, Some(host.committed().await));
        host.write("ws/dev/after", b"after").await;
        host.flush().await.unwrap();
        assert_eq!(host.tree("ws/dev").await, Some(host.committed().await));
        host.stop().await;
    });
}

/// A workspace that this host did not have before.
#[test]
fn a_crash_during_an_attach_leaves_a_workspace_that_can_be_attached() {
    at_every_step(&["seed"], "attach", |root| async move {
        let host = Machine::start(&root, "a").await;
        assert_ok(&host.mount().await);
        // Nobody else stores the edits of a workspace that is shown but not held.
        let is_shown = host.tree("ws/dev").await.is_some();
        assert_eq!(is_shown, host.status().await.is_some());
        assert_ok(&host.attach(false).await);
        let mut shown = host.tree("ws/dev").await.unwrap();
        let late = shown.remove("late");
        assert!(late.as_deref() == Some(b"late") || !is_marked(&root, "late"));
        assert_eq!(shown, flushed());
        host.flush().await.unwrap();
        assert_eq!(host.tree("ws/dev").await, Some(host.committed().await));
        host.stop().await;
    });
}

/// A claim lasts from the moment at which a program has it until the program gives it up. One
/// that no program was told of is released by the next daemon.
#[test]
fn a_crash_neither_loses_a_claim_nor_leaves_one_that_nobody_has() {
    let untold = AtomicU64::new(0);
    let untold = &untold;
    // The edits keep the local store, in which open creations are noted.
    at_every_step(&["edit"], "claim", |root| async move {
        let host = Machine::start(&root, "a").await;
        assert_ok(&host.mount().await);
        let other = Machine::start(&root, "b").await;
        assert_ok(&other.mount().await);
        let taken = other.claim("task", [2; 8]).await;
        if is_marked(&root, "released") {
            assert!(taken.is_ok(), "{taken:?}");
        } else if !is_marked(&root, "claimed") {
            // The daemon was about to answer: it cannot know that nobody hears it.
            untold.fetch_add(u64::from(taken.is_err()), Ordering::SeqCst);
        } else if !is_marked(&root, "releasing") {
            assert_eq!(taken, Err(NfsStat3::Exist));
        }
        host.stop().await;
        other.stop().await;
    });
    assert!(untold.load(Ordering::SeqCst) <= 1);
}

/// What another host contributes is shown as a whole or not at all, and the next daemon shows it.
#[test]
fn a_crash_while_a_contribution_is_shown_leaves_no_part_of_it() {
    at_every_step(&["contribute"], "show", |root| async move {
        let host = Machine::start(&root, "a").await;
        assert_ok(&host.mount().await);
        let shown = host.tree("artifacts/.ws/dev").await;
        assert!(shown.is_some() || !is_marked(&root, "shown"));
        assert!(shown.is_none_or(|shown| shown == contributed()));
        host.daemon.daemon().apply_contributions().await;
        assert_eq!(host.tree("artifacts/.ws/dev").await, Some(contributed()));
        host.stop().await;
    });
}

/// The next holder of a workspace has all that the last one contributed, beside its own, however
/// often it has to begin again, and hands both on.
#[test]
fn a_crash_while_a_contribution_is_taken_over_loses_and_repeats_nothing() {
    let before = ["contribute", "write a report"];
    at_every_step(&before, "attach and flush", |root| async move {
        let host = Machine::start(&root, "a").await;
        assert_ok(&host.mount().await);
        assert_ok(&host.attach(false).await);
        host.daemon.daemon().apply_contributions().await;
        let shown = host.tree("artifacts").await.unwrap();
        assert_eq!(shown.get("report").unwrap(), b"ours");
        assert_eq!(shown.get("big"), Some(&chunk(1)));
        let copies = shown
            .iter()
            .filter(|(name, _)| name.starts_with("report.conflict-"));
        let copies: Vec<_> = copies.map(|(_, bytes)| bytes.as_slice()).collect();
        assert_eq!((copies, shown.len()), (vec![b"theirs".as_slice()], 3));
        assert_ok(&host.release().await);
        host.stop().await;

        let next = Machine::start(&root, "c").await;
        assert_ok(&next.mount().await);
        assert_ok(&next.attach(false).await);
        assert_eq!(next.tree("artifacts").await, Some(shown));
        next.stop().await;
    });
}
