//! A daemon that is killed at each step of what it does, and another that goes on after it.
//!
//! Each case runs in a process of its own, which ends with `SIGKILL` between two changes to the
//! local store or to the bucket. The next daemon must find every edit that a program had made,
//! and what is in the bucket must be complete.

pub(super) mod bucket;
#[cfg(target_os = "linux")]
mod copies;
mod quarantines;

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
    NameAt, NameCall,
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
pub(super) fn authority() -> SpaceAuthority {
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
    /// Workspaces that its grants name. If there are none, they are for everything.
    limited_to: Vec<WorkspaceName>,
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
        let auth = authority();
        if bucket.get(s3_keys::manifest()).await.unwrap().is_none() {
            auth.init(bucket.as_ref());
        }
        let daemon = spawn_daemon_with_mounts(
            "alpha",
            (&kleyad.run_dir, &home.join("state")),
            Arc::clone(&bucket) as Arc<dyn ObjectStore>,
            Arc::clone(&clock) as Arc<dyn Clock>,
            Arc::clone(&mounts) as _,
        );
        Self {
            auth,
            clock,
            bucket,
            mounts,
            kleyad,
            daemon,
            mountpoint: home.join("mnt").display().to_string(),
            limited_to: Vec::from_iter(is_marked(root, "limited").then(workspace)),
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
        let named = self.limited_to.clone();
        let mut request = build_custom_attach_request(&self.auth, &enroll, role, named, now, until);
        if let SpaceIpcRequest::AttachGrant {
            mountpoint,
            headless,
            ..
        } = &mut request
        {
            *mountpoint = Some(self.mountpoint.clone());
            *headless = mountpoint.is_none();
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

    /// Write a file. An artifact is renamed into place, which publishes it.
    async fn write(&self, path: &str, bytes: &[u8]) {
        let vfs = self.daemon.daemon().vfs().await.unwrap();
        let (dir, last) = path.rsplit_once('/').unwrap();
        let staged = format!("{last}.new");
        let is_artifact = path.starts_with("artifacts/");
        let name = if is_artifact { &staged } else { last };
        let dir = vfs.lookup_rel_path(dir).unwrap().unwrap();
        let how = CreateHow3::Unchecked(SAttr3 {
            mode: Some(0o644),
            size: Some(0),
            ..SAttr3::default()
        });
        let file = vfs.create(dir, name, how).await.unwrap();
        vfs.write(file.ino, 0, bytes).await.unwrap();
        if is_artifact {
            vfs.rename(dir, name, dir, last).unwrap();
        }
        self.answer().await;
    }

    /// Do what the server does before a program learns that a change has been made.
    async fn answer(&self) {
        let vfs = self.daemon.daemon().vfs().await.unwrap();
        vfs.store().synced().await.unwrap();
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

    /// A tree without the names of hosts in the names of copies.
    async fn shared_tree(&self, path: &str) -> Files {
        let tree = self.tree(path).await.unwrap().into_iter();
        let named = tree.map(|(name, bytes)| {
            let short = name.split_once(".conflict-");
            let plain = short.map(|(name, _)| format!("{name}.conflict"));
            (plain.unwrap_or(name), bytes)
        });
        let all: Vec<_> = named.collect();
        let files: Files = all.iter().cloned().collect();
        assert_eq!(files.len(), all.len(), "a file is there twice");
        files
    }

    async fn remove(&self, path: &str) {
        let vfs = self.daemon.daemon().vfs().await.unwrap();
        let (dir, name) = path.rsplit_once('/').unwrap();
        let dir = vfs.lookup_rel_path(dir).unwrap().unwrap();
        vfs.remove(dir, name).await.unwrap();
    }

    /// Publish what this host has changed in the shared areas, and apply what others have.
    async fn exchange(&self) {
        Box::pin(self.daemon.daemon().publish_shared())
            .await
            .unwrap();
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

/// Store a workspace and two artifacts from another host. All grants name the workspace from now
/// on.
async fn contribute(root: &Path) {
    mark(root, "limited");
    let other = Machine::start(root, "b").await;
    assert_ok(&other.mount().await);
    assert_ok(&other.attach(false).await);
    other.write("ws/dev/a", b"theirs").await;
    for (name, bytes) in contributed() {
        other.write(&format!("artifacts/{name}"), &bytes).await;
    }
    other.stop().await;
}

/// Two hosts have the same files in the shared areas, and both have changed them. The one that is
/// killed has published nothing of that yet, the other one has.
async fn share(root: &Path) {
    let other = Machine::start(root, "b").await;
    assert_ok(&other.mount().await);
    for name in ["plan", "gone", "deleted here", "deleted there"] {
        other.write(&format!("shared/{name}"), b"base").await;
    }
    other.write("artifacts/base", &chunk(3)).await;
    other.exchange().await;
    let host = Machine::start(root, "a").await;
    assert_ok(&host.mount().await);
    host.exchange().await;
    assert_eq!(host.tree("shared").await.unwrap().len(), 4);

    other.write("shared/plan", b"theirs").await;
    other.write("shared/deleted here", b"theirs").await;
    other.remove("shared/deleted there").await;
    other.write("artifacts/report", b"theirs").await;
    other.exchange().await;
    other.stop().await;

    host.write("shared/plan", b"ours").await;
    host.write("shared/deleted there", b"ours").await;
    host.write("shared/new", &chunk(4)).await;
    host.remove("shared/gone").await;
    host.remove("shared/deleted here").await;
    host.write("artifacts/report", b"ours").await;
    host.write("artifacts/big", &chunk(5)).await;
}

/// What all hosts have in the end, if nothing is lost and nothing is there twice.
fn shared_by_all() -> (Files, Files) {
    (
        files(&[
            ("deleted here", b"theirs"),
            ("deleted there", b"ours"),
            ("new", &chunk(4)),
            ("plan", b"theirs"),
            ("plan.conflict", b"ours"),
        ]),
        files(&[
            ("base", &chunk(3)),
            ("big", &chunk(5)),
            ("report", b"theirs"),
            ("report.conflict", b"ours"),
        ]),
    )
}

/// Small files that are contributed, so many that they are a part of their own.
const SMALL_FILES: usize = 30;

fn contributed() -> Files {
    let mut all = files(&[("report", b"theirs"), ("big", &chunk(1))]);
    let small = (0..SMALL_FILES).map(|n| (format!("small-{n:02}"), vec![b'a'; 1_000 - n]));
    all.extend(small);
    all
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

/// The directory of the workspace outside the mount.
async fn host_files_of(host: &Machine) -> PathBuf {
    let request = SpaceIpcRequest::ExecEnv {
        ipc_version: IPC_VERSION_V1,
        workspace: workspace(),
        sign_program: "/opt/kleya/kleya".into(),
        host_files: true,
    };
    let answer = host.ask(request).await;
    let SpaceIpcResponse::ExecEnv {
        host_files: Some(place),
        ..
    } = answer
    else {
        panic!("no host files: {answer:?}");
    };
    place.path.unwrap().into()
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
        "share" => return share(root).await,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        "release a workspace of jj" => return super::shared_work::killed::release(root).await,
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        "take a workspace of jj" => return super::shared_work::killed::take(root).await,
        #[cfg(target_os = "linux")]
        "work in a copy" => return copies::work(root).await,
        #[cfg(target_os = "linux")]
        "commit in a copy" => return copies::commit(root).await,
        #[cfg(target_os = "linux")]
        "go on with commits" => return copies::go_on_with_commits(root).await,
        #[cfg(target_os = "linux")]
        "lose a copy" => return copies::lose(root).await,
        #[cfg(target_os = "linux")]
        "outlive the grant of a copy" => return copies::outlive_the_grant(root).await,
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
        "delete host files" => {
            let path = host_files_of(&host).await;
            fs::create_dir_all(path.join("pnpm/v11")).unwrap();
            fs::write(path.join("pnpm/v11/file"), "x").unwrap();
            assert!(is_retained(&host.unmount(true, false).await));
            assert!(!path.exists());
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
        "write a report" => host.write("artifacts/report", b"ours").await,
        "show" => {
            host.daemon.daemon().apply_contributions().await;
            host.answer().await;
            mark(root, "shown");
        }
        "publish" => {
            host.exchange().await;
            mark(root, "published");
        }
        "attach and flush" => {
            assert_ok(&host.attach(false).await);
            host.flush().await.unwrap();
        }
        "attach" => {
            assert_ok(&host.attach(false).await);
            write_late(&host, root).await;
        }
        "restore a quarantine" => quarantines::restore(&host, root).await,
        "delete a quarantine" => quarantines::delete(&host, root).await,
        "claim" => claim_and_release(&host, root).await,
        "change names" => change_names(&host, root).await,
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

impl Machine {
    /// Where `path` is or would be.
    async fn place(&self, path: &str) -> NameAt {
        let vfs = self.daemon.daemon().vfs().await.unwrap();
        let (dir, name) = path.rsplit_once('/').unwrap();
        NameAt {
            dir: vfs.lookup_rel_path(dir).unwrap().unwrap(),
            name: name.into(),
        }
    }

    /// Ask for a change of names in `shared/`, as a program does.
    async fn ask_for(&self, call: NameCall) -> Result<(), NfsStat3> {
        let vfs = self.daemon.daemon().vfs().await.unwrap();
        let reply = vfs.change_names(call).await;
        self.answer().await;
        reply.refusal().map_or(Ok(()), Err)
    }

    async fn make_dir(&self, path: &str) -> Result<(), NfsStat3> {
        let (at, sattr) = (self.place(path).await, SAttr3::default());
        self.ask_for(NameCall::MakeDir { at, sattr }).await
    }
}

/// Take a name that others want, and move and remove files whose changes nobody else has.
async fn change_names(host: &Machine, root: &Path) {
    host.write("shared/new", &chunk(6)).await;
    mark(root, "edited");
    host.make_dir("shared/lock").await.unwrap();
    mark(root, "locked");
    let from = host.place("shared/new").await;
    let to = host.place("shared/lock/moved").await;
    host.ask_for(NameCall::Rename { from, to }).await.unwrap();
    mark(root, "moved");
    let gone = host.place("shared/plan").await;
    host.ask_for(NameCall::Remove(gone)).await.unwrap();
    mark(root, "removed");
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
    let (work, has_git) = match what.strip_suffix(" without git") {
        Some(work) => (work, false),
        None => (what, true),
    };
    let mut child = Command::new(std::env::current_exe().unwrap());
    if !has_git {
        child.env("PATH", root);
    }
    let ended = child
        .args(["--exact", "crashes::crash_child", "--nocapture"])
        .env(CHILD_VAR, format!("{}:{work}", root.display()))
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
    at_steps(before, what, (0, 1), check);
}

/// The same for the steps of one part of several, which can run beside each other. All together
/// have every step.
pub(super) fn at_steps<F: Future<Output = ()>>(
    before: &[&str],
    what: &str,
    (part, parts): (u64, u64),
    check: impl Fn(PathBuf) -> F + Sync,
) {
    assert!(part < parts);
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
    let number_in = |name: &str| fs::read_to_string(whole.path().join(name)).ok();
    let steps: u64 = number_in("steps").unwrap().parse().unwrap();
    let first: u64 = number_in("first").map_or(0, |first| first.parse().unwrap());
    assert!(steps >= first + STEPS_MIN, "{steps} steps from {first}");
    let next = AtomicU64::new(first + part);
    std::thread::scope(|scope| {
        for _ in 0..CHILDREN {
            scope.spawn(|| loop {
                let step = next.fetch_add(parts, Ordering::SeqCst);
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
    let ended = super::without_times(host.unmount(false, false).await);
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

/// Whatever the step, the next daemon gives a program a directory with nothing but the settings of
/// tools, and nothing is left after it.
#[test]
fn a_crash_while_host_files_are_made_or_deleted_leaves_none_of_them() {
    at_every_step(&["edit"], "delete host files", |root| async move {
        let host = Machine::start(&root, "a").await;
        assert_ok(&host.mount().await);
        assert_ok(&host.attach(false).await);
        let path = host_files_of(&host).await;
        for (dir, only) in [("", "config"), ("config", "uv"), ("config/uv", "uv.toml")] {
            let names = fs::read_dir(path.join(dir)).unwrap();
            let names: Vec<_> = names.map(|entry| entry.unwrap().file_name()).collect();
            assert_eq!(names, [only]);
        }
        assert!(is_retained(&host.unmount(true, false).await));
        host.stop().await;
        let spaces = fs::read_dir(root.join("a/cache/kleya/workspaces"));
        assert_eq!(spaces.unwrap().count(), 0);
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
        let expected = (vec![b"theirs".as_slice()], 3 + SMALL_FILES);
        assert_eq!((copies, shown.len()), expected);
        assert_ok(&host.release().await);
        host.stop().await;

        let next = Machine::start(&root, "c").await;
        assert_ok(&next.mount().await);
        assert_ok(&next.attach(false).await);
        assert_eq!(next.tree("artifacts").await, Some(shown));
        next.stop().await;
    });
}

/// Both hosts keep what they have changed, however often one of them has to begin again, and all
/// of it reaches a third one.
#[test]
fn a_crash_while_shared_files_are_published_loses_and_repeats_nothing() {
    at_every_step(&["share"], "publish", |root| async move {
        let host = Machine::start(&root, "a").await;
        assert_ok(&host.mount().await);
        host.exchange().await;
        let next = Machine::start(&root, "c").await;
        assert_ok(&next.mount().await);
        next.exchange().await;
        for host in [&host, &next] {
            let trees = (
                host.shared_tree("shared").await,
                host.shared_tree("artifacts").await,
            );
            assert_eq!(trees, shared_by_all());
        }
        let ended = host.unmount(false, false).await;
        assert!(!is_retained(&ended), "{ended:?}");
        let SpaceIpcResponse::Unmounted { durability, .. } = ended else {
            unreachable!("it was looked at");
        };
        let shared = durability.unwrap().shared;
        assert_eq!(shared.conflict_paths.len(), 2, "{shared:?}");
        host.stop().await;
        next.stop().await;
    });
}

/// A change of names is made on all hosts or on none, and an edit goes with its file. What a
/// program was told is there. A file with an edit that no host has seen is never removed by a
/// change of which nobody was told, so it can have both names then.
#[test]
fn a_crash_while_names_are_changed_leaves_all_hosts_with_the_same() {
    at_every_step(&["share", "publish"], "change names", |root| async move {
        let host = Machine::start(&root, "a").await;
        assert_ok(&host.mount().await);
        let other = Machine::start(&root, "b").await;
        assert_ok(&other.mount().await);
        let taken = other.make_dir("shared/lock").await;
        let is_locked = is_marked(&root, "locked");
        assert!(taken == Err(NfsStat3::Exist) || (taken.is_ok() && !is_locked));
        for host in [&host, &other, &host] {
            host.exchange().await;
        }
        let tree = host.shared_tree("shared").await;
        assert_eq!(tree, other.shared_tree("shared").await);
        let has = |name: &str| tree.contains_key(name);
        let names = ["new", "lock/moved"].map(|name| tree.get(name));
        assert_ne!(names, [None, None], "{:?}", tree.keys());
        if is_marked(&root, "edited") {
            assert!(names.iter().flatten().all(|content| **content == chunk(6)));
        }
        if is_marked(&root, "moved") {
            assert!(names[0].is_none() && names[1].is_some());
        }
        assert!(has("lock/moved") || has("plan"), "{:?}", tree.keys());
        assert!(!has("plan") || !is_marked(&root, "removed"));
        host.stop().await;
        other.stop().await;
    });
}

/// Files are shared by hosts on which no Git is installed.
#[test]
fn a_host_without_git_shares_its_files() {
    let root = short_tmp();
    assert!(run_child("share", root.path(), 0));
    assert!(run_child("publish without git", root.path(), 0));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let next = Machine::start(root.path(), "c").await;
        assert_ok(&next.mount().await);
        next.exchange().await;
        assert_eq!(next.shared_tree("shared").await, shared_by_all().0);
        next.stop().await;
    });
}
